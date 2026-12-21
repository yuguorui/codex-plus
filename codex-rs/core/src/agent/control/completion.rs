//! Delivers completion activity and errors. V2 also forwards successful results.
//!
//! Sessions capture terminal state; the controller owns routing and queue-only delivery.
//! Unconsumed results remain available to the source writer through graceful suspension.

use super::LocalAgentControl;
use crate::TurnStartOptions;
use crate::agent::api::AgentTurnOutcome;
use crate::agent_communication::AgentCommunicationContext;
use crate::agent_communication::AgentCommunicationKind;
use crate::agent_communication::SamplingPredecessor;
use crate::session_prefix::format_guardian_interruption_message;
use crate::session_prefix::format_inter_agent_completion_message;
use codex_features::Feature;
use codex_protocol::AgentPath;
use codex_protocol::ResponseItemId;
use codex_protocol::items::SubAgentActivityItem;
use codex_protocol::protocol::AgentStatus;
use codex_protocol::protocol::CodexErrorInfo;
use codex_protocol::protocol::InterAgentCommunication;
use codex_protocol::protocol::MultiAgentVersion;
use codex_protocol::protocol::SessionSource;
use codex_protocol::protocol::SubAgentActivityKind;
use codex_protocol::protocol::SubAgentSource;
use codex_rollout_trace::AgentResultTracePayload;
use codex_rollout_trace::ThreadTraceContext;
use tracing::debug;

impl LocalAgentControl {
    /// Routes a captured terminal outcome without retaining the child's live turn context.
    pub(crate) async fn notify_parent_of_terminal_turn(
        &self,
        outcome: AgentTurnOutcome,
        version: MultiAgentVersion,
        completed_response_id: Option<String>,
        trace: &ThreadTraceContext,
    ) {
        let SessionSource::SubAgent(SubAgentSource::ThreadSpawn {
            parent_thread_id,
            agent_path,
            agent_nickname,
            ..
        }) = &outcome.source
        else {
            return;
        };
        let parent_thread_id = *parent_thread_id;
        let status = outcome.status;

        // Publish unified reactive completion event to the parent thread regardless
        // of multi-agent protocol version (V1 without agent_path or V2 with agent_path).
        if let Ok(manager) = self.runtime.upgrade()
            && let Ok(parent_thread) = manager.get_thread(parent_thread_id).await
            && parent_thread
                .session
                .features()
                .enabled(Feature::ReactiveTasks)
        {
            let child_tid = outcome.thread_id.to_string();
            let agent_label = agent_path
                .as_ref()
                .map(ToString::to_string)
                .or_else(|| agent_nickname.clone());
            let (status_label, message) = match &status {
                AgentStatus::Completed(msg) => ("completed", msg.as_deref()),
                AgentStatus::Errored(err) => ("errored", Some(err.as_str())),
                AgentStatus::Shutdown => ("shutdown", None),
                AgentStatus::Interrupted => ("interrupted", None),
                AgentStatus::PendingInit | AgentStatus::Running | AgentStatus::NotFound => {
                    ("finished", None)
                }
            };
            if agent_path.is_none() {
                // Multi-agent V1 children have no V2 mailbox delivery path; deliver
                // their terminal outcome reactively through the unified notification bus.
                let notification =
                    crate::session::reactive_notifications::ReactiveNotification::subagent_completed(
                        child_tid,
                        agent_label.as_deref(),
                        status_label,
                        message,
                    );
                parent_thread
                    .session
                    .deliver_reactive_notification(notification)
                    .await;
            } else {
                // V2 children deliver via the native mailbox below; still publish
                // on the reactive event bus so `schedule(timer_condition=...)` wakes
                // uniformly for both subagents and background commands.
                let mut aliases = vec![child_tid.clone()];
                if let Some(label) = agent_label {
                    aliases.push(label);
                }
                parent_thread.session.services.task_scheduler.publish_event(
                    crate::scheduler::ReactiveEvent {
                        sender_id: format!("agent:{child_tid}"),
                        aliases,
                        kind: crate::scheduler::ReactiveEventKind::SubagentCompleted {
                            thread_id: child_tid,
                        },
                    },
                );
            }
        }

        let Some(child_agent_path) = agent_path.as_ref() else {
            return;
        };
        let Some(parent_agent_path) = child_agent_path
            .as_str()
            .rsplit_once('/')
            .and_then(|(parent, _)| AgentPath::try_from(parent).ok())
        else {
            return;
        };

        if matches!(status, AgentStatus::Completed(_))
            && let Some(parent_turn_id) = outcome.parent_turn_id
        {
            let initiating_thread_id = match outcome.initiating_agent_path.as_ref() {
                Some(initiating_agent_path) if initiating_agent_path != &parent_agent_path => {
                    self.runtime.resolve_agent_reference(
                        outcome.thread_id,
                        &outcome.source,
                        initiating_agent_path.as_str(),
                    )
                    .await
                    .inspect_err(|err| {
                        debug!(
                            "failed to resolve completed activity initiator {initiating_agent_path}: {err}"
                        );
                    })
                    .ok()
                }
                _ => Some(parent_thread_id),
            };
            if let Some(initiating_thread_id) = initiating_thread_id
                && let Err(err) = self
                    .emit_sub_agent_activity(
                        initiating_thread_id,
                        parent_turn_id,
                        SubAgentActivityItem {
                            model: None,
                            reasoning_effort: None,
                            id: format!("subagent-completed-{}", outcome.turn_id),
                            kind: SubAgentActivityKind::Completed,
                            agent_thread_id: outcome.thread_id,
                            agent_path: child_agent_path.clone(),
                        },
                    )
                    .await
            {
                debug!(
                    "failed to emit completed activity to initiating thread {initiating_thread_id}: {err}"
                );
            }
        }

        let message = match (&status, outcome.error_info) {
            // V3 workers report successful results themselves.
            (AgentStatus::Completed(_), _) if version == MultiAgentVersion::V3 => return,
            (AgentStatus::Errored(error), Some(CodexErrorInfo::TooManyDenials)) => {
                Some(format_guardian_interruption_message(
                    parent_agent_path.clone(),
                    child_agent_path.clone(),
                    error,
                ))
            }
            _ => format_inter_agent_completion_message(
                parent_agent_path.clone(),
                child_agent_path.clone(),
                &status,
            ),
        };
        let Some(message) = message else {
            return;
        };
        let trace_message = trace.is_enabled().then(|| message.clone());
        let mut communication = InterAgentCommunication::new(
            child_agent_path.clone(),
            parent_agent_path,
            Vec::new(),
            message,
            /*trigger_turn*/ false,
        );
        communication.id = Some(ResponseItemId::with_suffix("amsg", uuid::Uuid::now_v7()));
        let mut context =
            AgentCommunicationContext::new(AgentCommunicationKind::Result, outcome.thread_id);
        context.predecessor = Some(SamplingPredecessor(completed_response_id));
        let delivery = self
            .send_inter_agent_communication(
                parent_thread_id,
                communication,
                context,
                TurnStartOptions::default(),
            )
            .await;
        if let Some(metrics) = codex_otel::global() {
            let _ = metrics.counter(
                "codex.multi_agent.result_delivery",
                /*inc*/ 1,
                &[(
                    "outcome",
                    if delivery.is_ok() { "queued" } else { "failed" },
                )],
            );
        }
        if let Err(err) = delivery {
            debug!("failed to notify parent thread {parent_thread_id}: {err}");
            return;
        }
        if let Some(message) = trace_message {
            trace.record_agent_result_interaction(
                outcome.turn_id.as_str(),
                parent_thread_id,
                &AgentResultTracePayload {
                    child_agent_path: child_agent_path.as_str(),
                    message: &message,
                    status: &status,
                },
            );
        }
    }
}
