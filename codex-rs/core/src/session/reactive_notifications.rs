//! Unified reactive notification delivery for background commands, subagents,
//! and scheduled timers/crons.
//!
//! Notifications are delivered as internal `role: "developer"` `ResponseItem`s
//! (which `parse_turn_item` maps to `None`), so they wake and inform the agent
//! without rendering raw notification envelopes as human chat bubbles in the UI.

use std::sync::Arc;
use std::time::Duration;

use codex_context_fragments::AnnotatedContent;
use codex_context_fragments::message_from_parts;
use codex_protocol::models::ContentItemKind;
use codex_protocol::models::ContentItemMetadata;
use codex_protocol::models::ResponseItem;
use codex_protocol::turn_input::NotSubmittedReason;
use codex_protocol::turn_input::TurnInput as ProtocolTurnInput;
use codex_protocol::turn_input::TurnInputMode;
use codex_protocol::turn_input::TurnInputRequest;
use codex_protocol::turn_input::TurnInputSubmission;
use codex_protocol::turn_input::TurnStartOptions;
use tracing::debug;

use crate::WithTurnExtensionData;
use crate::scheduler::ReactiveEvent;
use crate::scheduler::ReactiveEventKind;
use crate::session::session::Session;
use crate::session::turn_input;

const AUTOMATION_HEARTBEAT_TRIGGER: &str = "automation_heartbeat_scheduled";
const MAX_NOTIFICATION_OUTPUT_CHARS: usize = 4_000;

#[derive(Clone, Debug)]
pub(crate) struct ReactiveNotification {
    pub(crate) event: ReactiveEvent,
    pub(crate) text: String,
    pub(crate) is_heartbeat: bool,
}

impl ReactiveNotification {
    pub(crate) fn command_exited(
        process_id: i32,
        command: &str,
        exit_code: Option<i32>,
        duration: Duration,
        output_tail: &str,
    ) -> Self {
        let task_id = format!("cmd:{process_id}");
        let status = exit_code
            .map(|code| format!("exited with code {code}"))
            .unwrap_or_else(|| "exited".to_string());
        let output_block = format_output_tail(output_tail);
        let text = format!(
            "<background_task_notification>\n\
             task_id: {task_id}\n\
             kind: command\n\
             status: {status}\n\
             wall_time_seconds: {:.2}\n\
             command: {command}\n\
             {output_block}\
             </background_task_notification>",
            duration.as_secs_f64()
        );
        Self {
            event: ReactiveEvent {
                sender_id: task_id,
                aliases: vec![process_id.to_string()],
                kind: ReactiveEventKind::CommandExited {
                    process_id,
                    exit_code,
                },
            },
            text,
            is_heartbeat: false,
        }
    }

    pub(crate) fn command_still_running(
        process_id: i32,
        command: &str,
        elapsed: Duration,
        output_tail: &str,
    ) -> Self {
        let task_id = format!("cmd:{process_id}");
        let output_block = format_output_tail(output_tail);
        let text = format!(
            "<background_task_notification>\n\
             task_id: {task_id}\n\
             kind: command\n\
             status: still_running (notification timeout reached)\n\
             elapsed_seconds: {:.2}\n\
             command: {command}\n\
             hint: Use manage_task(action=\"status\"|\"send_input\"|\"kill\", task_id=\"{task_id}\") to inspect, interact with, or stop this task.\n\
             {output_block}\
             </background_task_notification>",
            elapsed.as_secs_f64()
        );
        Self {
            event: ReactiveEvent {
                sender_id: task_id,
                aliases: vec![process_id.to_string()],
                kind: ReactiveEventKind::CommandStillRunning { process_id },
            },
            text,
            is_heartbeat: false,
        }
    }

    pub(crate) fn subagent_completed(
        thread_id: String,
        agent_label: Option<&str>,
        status_label: &str,
        message: Option<&str>,
    ) -> Self {
        let task_id = format!("agent:{thread_id}");
        let mut aliases = vec![thread_id.clone()];
        if let Some(label) = agent_label
            && !label.is_empty()
        {
            aliases.push(label.to_string());
        }
        let label_line = agent_label
            .map(|label| format!("agent: {label}\n"))
            .unwrap_or_default();
        let output_block = message.map(format_output_tail).unwrap_or_default();
        let text = format!(
            "<background_task_notification>\n\
             task_id: {task_id}\n\
             kind: subagent\n\
             {label_line}\
             status: {status_label}\n\
             {output_block}\
             </background_task_notification>"
        );
        Self {
            event: ReactiveEvent {
                sender_id: task_id,
                aliases,
                kind: ReactiveEventKind::SubagentCompleted { thread_id },
            },
            text,
            is_heartbeat: false,
        }
    }

    pub(crate) fn schedule_one_shot(schedule_id: String, prompt: String) -> Self {
        let text = format!(
            "<scheduled_notification>\n\
             task_id: {schedule_id}\n\
             kind: timer\n\
             {prompt}\n\
             </scheduled_notification>"
        );
        Self {
            event: ReactiveEvent {
                sender_id: schedule_id.clone(),
                aliases: Vec::new(),
                kind: ReactiveEventKind::ScheduleFired { schedule_id },
            },
            text,
            is_heartbeat: false,
        }
    }

    pub(crate) fn schedule_cron(
        schedule_id: String,
        current_time_iso: String,
        prompt: String,
        iteration: u64,
        max_iterations: Option<u64>,
    ) -> Self {
        let automation_id = schedule_id.replace(':', "_");
        let iter_note = match max_iterations {
            Some(max) => format!("[schedule {schedule_id} | tick {iteration}/{max}]\n"),
            None => format!("[schedule {schedule_id} | tick {iteration}]\n"),
        };
        let text = format!(
            "<heartbeat>\n  <automation_id>{automation_id}</automation_id>\n  <current_time_iso>{current_time_iso}</current_time_iso>\n  <instructions>\n{iter_note}{prompt}\n  </instructions>\n</heartbeat>\n"
        );
        Self {
            event: ReactiveEvent {
                sender_id: schedule_id.clone(),
                aliases: vec![automation_id],
                kind: ReactiveEventKind::ScheduleFired { schedule_id },
            },
            text,
            is_heartbeat: true,
        }
    }

    /// Builds an agent-only `ResponseItem` (`role: "developer"`) so the TUI does
    /// not display internal task/timer envelopes as human user messages.
    pub(crate) fn into_agent_only_response_item(self) -> ResponseItem {
        let kind = if self.is_heartbeat {
            ContentItemKind(codex_history::HEARTBEAT_CONTENT_KIND.to_owned())
        } else {
            ContentItemKind("reactive.notification".to_owned())
        };
        message_from_parts(
            "developer",
            vec![AnnotatedContent::text(
                self.text,
                kind,
                ContentItemMetadata::harness(),
            )],
        )
    }
}

fn format_output_tail(raw: &str) -> String {
    let trimmed = raw.trim();
    if trimmed.is_empty() {
        return String::new();
    }
    let tail = if trimmed.chars().count() > MAX_NOTIFICATION_OUTPUT_CHARS {
        let skip = trimmed.chars().count() - MAX_NOTIFICATION_OUTPUT_CHARS;
        let byte_idx = trimmed
            .char_indices()
            .nth(skip)
            .map(|(idx, _)| idx)
            .unwrap_or(0);
        format!("...[truncated]\n{}", &trimmed[byte_idx..])
    } else {
        trimmed.to_string()
    };
    format!("output_tail:\n{tail}\n")
}

impl Session {
    /// Returns whether this session has active non-daemon background tasks,
    /// schedules, running child subagents, or in-flight reactive wakeups that
    /// are expected to trigger a follow-up turn.
    pub(crate) async fn has_pending_reactive_tasks(&self) -> bool {
        if !self
            .features()
            .enabled(codex_features::Feature::ReactiveTasks)
        {
            return false;
        }
        if self.active_turn.lock().await.is_some()
            || self.input_queue.has_trigger_turn_mailbox_items()
            || self.services.task_scheduler.has_in_flight_deliveries()
            || self.services.task_scheduler.has_non_daemon_schedules()
            || self
                .services
                .unified_exec_manager
                .has_pending_reactive_processes()
                .await
        {
            return true;
        }
        let session_source = {
            let state = self.state.lock().await;
            state.session_configuration.session_source.clone()
        };
        let parent_thread_id = match &session_source {
            codex_protocol::protocol::SessionSource::SubAgent(
                codex_protocol::protocol::SubAgentSource::ThreadSpawn {
                    parent_thread_id, ..
                },
            ) => Some(*parent_thread_id),
            _ => None,
        };
        if let Ok(agents) = self
            .services
            .agent_control
            .list(
                self.thread_id,
                parent_thread_id,
                &session_source,
                /*path_prefix*/ None,
            )
            .await
            && agents.into_iter().any(|agent| {
                agent.thread_id != self.thread_id
                    && matches!(
                        agent.status,
                        codex_protocol::protocol::AgentStatus::PendingInit
                            | codex_protocol::protocol::AgentStatus::Running
                    )
            })
        {
            return true;
        }
        false
    }

    /// Publishes an internal reactive event and delivers an agent-only
    /// notification (injecting into an active turn or starting an automatic
    /// turn when idle, without emitting a user-facing chat bubble).
    pub(crate) async fn deliver_reactive_notification(
        self: &Arc<Self>,
        notification: ReactiveNotification,
    ) {
        let _delivery_guard = self.services.task_scheduler.begin_reactive_delivery();
        let event = notification.event.clone();
        let is_heartbeat = notification.is_heartbeat;
        // Always broadcast on the event bus first so matching `schedule` timers
        // with `timer_condition` cancel immediately.
        self.services.task_scheduler.publish_event(event.clone());

        if self.is_closing() {
            return;
        }

        let item = notification.into_agent_only_response_item();

        // Fast path: if a turn is already active, inject the agent-only developer
        // message directly into its pending input queue (waking any waiting tools
        // without aborting an in-flight stream or rendering a user bubble).
        let item = match self.inject_if_running(vec![item]).await {
            Ok(()) => return,
            Err(mut items) => items.remove(0),
        };

        // Otherwise, start an automatic turn if the session is idle.
        let mut start_options = TurnStartOptions::default();
        if is_heartbeat {
            start_options.turn_trigger = Some(AUTOMATION_HEARTBEAT_TRIGGER.to_string());
        }
        let request = TurnInputRequest::new(ProtocolTurnInput::ResponseItem(item.clone()))
            .on_start(start_options);
        let submission_id = uuid::Uuid::new_v4().to_string();

        match turn_input::admit(
            self,
            &tracing::Span::current(),
            WithTurnExtensionData::from(request),
            TurnInputMode::StartIfIdle,
            submission_id,
            /*realtime_admission*/ None,
        )
        .await
        {
            Ok(
                TurnInputSubmission::Started { .. }
                | TurnInputSubmission::Steered { .. }
                | TurnInputSubmission::Accepted,
            ) => {}
            Ok(TurnInputSubmission::NotSubmitted {
                reason: NotSubmittedReason::NotIdle,
            }) => {
                // Another turn started concurrently; inject into it or record for next turn.
                self.inject_no_new_turn(vec![item], None).await;
            }
            Ok(TurnInputSubmission::NotSubmitted {
                reason:
                    NotSubmittedReason::PlanMode | NotSubmittedReason::ActiveTurnNotSteerable { .. },
            }) => {
                // Do not auto-leave Plan mode or disrupt compaction/review; still preserve
                // the agent-only notification in history so the next turn sees it.
                self.inject_no_new_turn(vec![item], None).await;
            }
            Ok(TurnInputSubmission::NotSubmitted { reason }) => {
                debug!(
                    thread_id = %self.thread_id,
                    sender = %event.sender_id,
                    ?reason,
                    "reactive notification not submitted"
                );
            }
            Err(err) => {
                debug!(
                    thread_id = %self.thread_id,
                    sender = %event.sender_id,
                    %err,
                    "failed to deliver reactive notification"
                );
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::event_mapping::parse_turn_item;

    #[test]
    fn reactive_notifications_are_hidden_from_human_ui() {
        let cmd = ReactiveNotification::command_exited(
            1001,
            "cargo test",
            Some(0),
            Duration::from_secs(12),
            "test result: ok",
        )
        .into_agent_only_response_item();
        assert!(
            parse_turn_item(&cmd).is_none(),
            "command exit notification must not render as a human UserMessage"
        );

        let subagent = ReactiveNotification::subagent_completed(
            "tid-1".to_string(),
            Some("worker-1"),
            "completed",
            Some("done"),
        )
        .into_agent_only_response_item();
        assert!(
            parse_turn_item(&subagent).is_none(),
            "subagent completion notification must not render as a human UserMessage"
        );

        let cron = ReactiveNotification::schedule_cron(
            "sched:1".to_string(),
            "2026-12-22T07:00:00Z".to_string(),
            "check CI".to_string(),
            1,
            Some(5),
        )
        .into_agent_only_response_item();
        assert!(
            parse_turn_item(&cron).is_none(),
            "scheduled cron notification must not render as a human UserMessage"
        );
    }
}
