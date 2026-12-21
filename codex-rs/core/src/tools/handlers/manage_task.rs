//! Unified `manage_task` tool for listing, inspecting, interacting with, and
//! stopping asynchronous tasks regardless of whether they are external
//! background commands (`cmd:<id>`), scheduled timers/crons (`sched:<id>`),
//! or live subagents (`agent:<id>`).

use std::collections::BTreeMap;

use codex_protocol::ThreadId;
use codex_tools::JsonSchema;
use codex_tools::ResponsesApiTool;
use codex_tools::ToolName;
use codex_tools::ToolSearchInfo;
use codex_tools::ToolSearchSourceInfo;
use codex_tools::ToolSpec;
use codex_user_input::ResolvedUserInput;
use serde::Deserialize;
use serde::Serialize;

use crate::TurnStartOptions;
use crate::agent::api::AgentInput;
use crate::agent::api::AgentTarget;
use crate::agent::api::SendRequest;
use crate::function_tool::FunctionCallError;
use crate::tools::context::FunctionToolOutput;
use crate::tools::context::ToolInvocation;
use crate::tools::context::ToolPayload;
use crate::tools::context::boxed_tool_output;
use crate::tools::handlers::parse_arguments;
use crate::tools::registry::CoreToolRuntime;
use crate::tools::registry::ToolExecutor;
use crate::unified_exec::UnifiedExecContext;
use crate::unified_exec::WriteStdinInteractionEvent;
use crate::unified_exec::WriteStdinRequest;

pub(crate) const MANAGE_TASK_TOOL_NAME: &str = "manage_task";
const DEFAULT_STATUS_TAIL_BYTES: usize = 8 * 1024;
const SEND_INPUT_YIELD_MS: u64 = 250;

pub struct ManageTaskHandler;

#[derive(Debug, Deserialize)]
#[serde(rename_all = "snake_case")]
enum ManageTaskAction {
    List,
    Status,
    SendInput,
    Kill,
}

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
struct ManageTaskArgs {
    action: ManageTaskAction,
    #[serde(default)]
    task_id: Option<String>,
    #[serde(default)]
    input: Option<String>,
}

#[derive(Debug, Serialize)]
struct UnifiedTaskSummary {
    task_id: String,
    kind: &'static str,
    status: String,
    is_daemon: bool,
    summary: String,
}

#[derive(Debug, Serialize)]
struct ListTasksResponse {
    tasks: Vec<UnifiedTaskSummary>,
}

enum ParsedTaskId {
    Command(i32),
    Schedule(String),
    Subagent(String),
}

fn parse_task_id(raw: &str) -> Result<ParsedTaskId, FunctionCallError> {
    let trimmed = raw.trim();
    if trimmed.is_empty() {
        return Err(FunctionCallError::RespondToModel(
            "task_id must not be empty".to_string(),
        ));
    }
    if let Some(rest) = trimmed.strip_prefix("cmd:") {
        let pid: i32 = rest.parse().map_err(|_| {
            FunctionCallError::RespondToModel(format!("invalid command task_id {trimmed:?}"))
        })?;
        return Ok(ParsedTaskId::Command(pid));
    }
    if trimmed.starts_with("sched:") {
        return Ok(ParsedTaskId::Schedule(trimmed.to_string()));
    }
    if let Some(rest) = trimmed.strip_prefix("agent:") {
        if rest.trim().is_empty() {
            return Err(FunctionCallError::RespondToModel(format!(
                "invalid subagent task_id {trimmed:?}"
            )));
        }
        return Ok(ParsedTaskId::Subagent(rest.trim().to_string()));
    }
    if let Ok(pid) = trimmed.parse::<i32>() {
        return Ok(ParsedTaskId::Command(pid));
    }
    Ok(ParsedTaskId::Subagent(trimmed.to_string()))
}

pub(crate) fn create_manage_task_tool() -> ToolSpec {
    let properties = BTreeMap::from([
        (
            "action".to_string(),
            JsonSchema::string_enum(
                vec![
                    serde_json::json!("list"),
                    serde_json::json!("status"),
                    serde_json::json!("send_input"),
                    serde_json::json!("kill"),
                ],
                Some(
                    "'list' reports all running background tasks (commands, schedules, and subagents); 'status' returns an instant non-blocking snapshot and recent output tail; 'send_input' delivers stdin to a command or a message to a subagent; 'kill' stops a command, cancels a schedule, or interrupts a subagent."
                        .to_string(),
                ),
            ),
        ),
        (
            "task_id".to_string(),
            JsonSchema::string(Some(
                "Task identifier reported by 'list' or task creation (e.g. 'cmd:12345', 'sched:1', or 'agent:<id>'). Required for 'status', 'send_input', and 'kill'."
                    .to_string(),
            )),
        ),
        (
            "input".to_string(),
            JsonSchema::string(Some(
                "Text to send to a running command's stdin or to a subagent. Required for 'send_input'."
                    .to_string(),
            )),
        ),
    ]);

    ToolSpec::Function(ResponsesApiTool {
        name: MANAGE_TASK_TOOL_NAME.to_string(),
        description: "Manage all asynchronous tasks in this session uniformly—background shell commands (`cmd:<id>`), scheduled timers/crons (`sched:<id>`), and live subagents (`agent:<id>`): list them, inspect instant status and recent output without blocking, send input, or stop/cancel them."
            .to_string(),
        strict: false,
        defer_loading: None,
        parameters: JsonSchema::object(
            properties,
            Some(vec!["action".to_string()]),
            Some(false.into()),
        ),
        output_schema: None,
    })
}

impl ToolExecutor<ToolInvocation> for ManageTaskHandler {
    fn tool_name(&self) -> ToolName {
        ToolName::plain(MANAGE_TASK_TOOL_NAME)
    }

    fn spec(&self) -> ToolSpec {
        create_manage_task_tool()
    }

    fn search_info(&self) -> Option<ToolSearchInfo> {
        ToolSearchInfo::from_spec(
            "manage_task list status send_input kill stop cancel background command terminal schedule subagent process"
                .to_string(),
            self.spec(),
            Some(ToolSearchSourceInfo {
                name: "reactive_tasks".to_string(),
                description: Some(
                    "Session-scoped timers, cron schedules, and unified background task management."
                        .to_string(),
                ),
            }),
        )
    }

    fn supports_parallel_tool_calls(&self) -> bool {
        true
    }

    fn handle(&self, invocation: ToolInvocation) -> codex_tools::ToolExecutorFuture<'_> {
        Box::pin(async move {
            let ToolInvocation {
                session,
                step_context,
                cancellation_token,
                call_id,
                payload,
                ..
            } = invocation;
            let turn = step_context.turn.clone();
            let ToolPayload::Function { arguments } = payload else {
                return Err(FunctionCallError::RespondToModel(format!(
                    "{MANAGE_TASK_TOOL_NAME} handler received unsupported payload"
                )));
            };
            let args: ManageTaskArgs = parse_arguments(&arguments)?;

            match args.action {
                ManageTaskAction::List => {
                    let mut tasks = Vec::new();
                    for cmd in session
                        .services
                        .unified_exec_manager
                        .list_task_snapshots()
                        .await
                    {
                        let status = if cmd.has_exited {
                            cmd.exit_code
                                .map(|c| format!("exited ({c})"))
                                .unwrap_or_else(|| "exited".to_string())
                        } else {
                            format!("running ({:.1}s)", cmd.elapsed.as_secs_f64())
                        };
                        tasks.push(UnifiedTaskSummary {
                            task_id: format!("cmd:{}", cmd.process_id),
                            kind: "command",
                            status,
                            is_daemon: cmd.is_daemon,
                            summary: cmd.command,
                        });
                    }
                    for sched in session.services.task_scheduler.list() {
                        let summary = match &sched.watch_cmd {
                            Some(watch) => format!(
                                "{} [watch: {}] -> {}",
                                sched.schedule_spec, watch, sched.prompt
                            ),
                            None => format!("{} -> {}", sched.schedule_spec, sched.prompt),
                        };
                        tasks.push(UnifiedTaskSummary {
                            task_id: sched.task_id,
                            kind: "schedule",
                            status: format!(
                                "{} (fired={}, next={})",
                                sched.last_status,
                                sched.iterations_fired,
                                sched.next_fire_iso.as_deref().unwrap_or("none")
                            ),
                            is_daemon: sched.is_daemon,
                            summary,
                        });
                    }
                    if let Ok(agents) = session
                        .services
                        .agent_control
                        .list(
                            session.thread_id,
                            turn.parent_thread_id,
                            &turn.session_source,
                            /*path_prefix*/ None,
                        )
                        .await
                    {
                        for agent in agents {
                            if agent.thread_id == session.thread_id {
                                continue;
                            }
                            let label = agent
                                .metadata
                                .agent_path
                                .as_ref()
                                .map(ToString::to_string)
                                .or_else(|| agent.metadata.agent_nickname.clone())
                                .unwrap_or_else(|| agent.thread_id.to_string());
                            tasks.push(UnifiedTaskSummary {
                                task_id: format!("agent:{}", agent.thread_id),
                                kind: "subagent",
                                status: format!("{:?}", agent.status),
                                is_daemon: false,
                                summary: label,
                            });
                        }
                    }
                    let text = serde_json::to_string_pretty(&ListTasksResponse { tasks }).map_err(
                        |err| {
                            FunctionCallError::Fatal(format!(
                                "failed to serialize task list: {err}"
                            ))
                        },
                    )?;
                    Ok(boxed_tool_output(FunctionToolOutput::from_text(
                        text,
                        Some(true),
                    )))
                }
                ManageTaskAction::Status => {
                    let raw_id = args.task_id.as_deref().ok_or_else(|| {
                        FunctionCallError::RespondToModel(
                            "`task_id` is required for action=\"status\"".to_string(),
                        )
                    })?;
                    match parse_task_id(raw_id)? {
                        ParsedTaskId::Command(pid) => {
                            let status = session
                                .services
                                .unified_exec_manager
                                .task_status(pid, DEFAULT_STATUS_TAIL_BYTES)
                                .await
                                .ok_or_else(|| {
                                    FunctionCallError::RespondToModel(format!(
                                        "unknown command task cmd:{pid}"
                                    ))
                                })?;
                            let state = if status.snapshot.has_exited {
                                status
                                    .snapshot
                                    .exit_code
                                    .map(|c| format!("exited with code {c}"))
                                    .unwrap_or_else(|| "exited".to_string())
                            } else {
                                "running".to_string()
                            };
                            let text = format!(
                                "task_id: cmd:{}\nkind: command\nstatus: {state}\nis_daemon: {}\ncwd: {}\nelapsed_seconds: {:.2}\noutput_bytes: {}\ncommand: {}\noutput_tail:\n{}",
                                status.snapshot.process_id,
                                status.snapshot.is_daemon,
                                status.snapshot.cwd,
                                status.snapshot.elapsed.as_secs_f64(),
                                status.snapshot.output_bytes,
                                status.snapshot.command,
                                status.output_tail
                            );
                            Ok(boxed_tool_output(FunctionToolOutput::from_text(
                                text,
                                Some(true),
                            )))
                        }
                        ParsedTaskId::Schedule(sched_id) => {
                            let sched = session
                                .services
                                .task_scheduler
                                .status(&sched_id)
                                .ok_or_else(|| {
                                    FunctionCallError::RespondToModel(format!(
                                        "unknown schedule task {sched_id}"
                                    ))
                                })?;
                            let text = format!(
                                "task_id: {}\nkind: {}\nschedule: {}\nis_daemon: {}\nstatus: {}\niterations_fired: {}\nmax_iterations: {:?}\nnext_fire: {}\nwatch_cmd: {}\nprompt: {}",
                                sched.task_id,
                                sched.kind,
                                sched.schedule_spec,
                                sched.is_daemon,
                                sched.last_status,
                                sched.iterations_fired,
                                sched.max_iterations,
                                sched.next_fire_iso.as_deref().unwrap_or("none"),
                                sched.watch_cmd.as_deref().unwrap_or("none"),
                                sched.prompt
                            );
                            Ok(boxed_tool_output(FunctionToolOutput::from_text(
                                text,
                                Some(true),
                            )))
                        }
                        ParsedTaskId::Subagent(target) => {
                            let target_id = resolve_subagent_id(&session, &turn, &target).await?;
                            let agents = session
                                .services
                                .agent_control
                                .list(
                                    session.thread_id,
                                    turn.parent_thread_id,
                                    &turn.session_source,
                                    None,
                                )
                                .await
                                .map_err(|err| {
                                    FunctionCallError::RespondToModel(err.to_string())
                                })?;
                            let agent = agents
                                .into_iter()
                                .find(|a| a.thread_id == target_id)
                                .ok_or_else(|| {
                                    FunctionCallError::RespondToModel(format!(
                                        "subagent {target} is not live"
                                    ))
                                })?;
                            let label = agent
                                .metadata
                                .agent_path
                                .as_ref()
                                .map(ToString::to_string)
                                .or_else(|| agent.metadata.agent_nickname.clone())
                                .unwrap_or_else(|| agent.thread_id.to_string());
                            let text = format!(
                                "task_id: agent:{}\nkind: subagent\nname: {label}\nstatus: {:?}",
                                agent.thread_id, agent.status
                            );
                            Ok(boxed_tool_output(FunctionToolOutput::from_text(
                                text,
                                Some(true),
                            )))
                        }
                    }
                }
                ManageTaskAction::SendInput => {
                    let raw_id = args.task_id.as_deref().ok_or_else(|| {
                        FunctionCallError::RespondToModel(
                            "`task_id` is required for action=\"send_input\"".to_string(),
                        )
                    })?;
                    let input = args.input.ok_or_else(|| {
                        FunctionCallError::RespondToModel(
                            "`input` is required for action=\"send_input\"".to_string(),
                        )
                    })?;
                    if input.is_empty() {
                        return Err(FunctionCallError::RespondToModel(
                            "`input` must not be empty for action=\"send_input\"".to_string(),
                        ));
                    }
                    match parse_task_id(raw_id)? {
                        ParsedTaskId::Command(pid) => {
                            let terminal = session
                                .services
                                .unified_exec_manager
                                .resolve_terminal(pid)
                                .await
                                .map_err(|err| {
                                    FunctionCallError::RespondToModel(format!(
                                        "manage_task send_input failed: {err}"
                                    ))
                                })?;
                            let context = UnifiedExecContext::new(
                                session.clone(),
                                step_context,
                                cancellation_token,
                                call_id.into(),
                            );
                            let response = session
                                .services
                                .unified_exec_manager
                                .write_stdin(
                                    &context,
                                    WriteStdinRequest {
                                        terminal: &terminal,
                                        input: &input,
                                        yield_time_ms: SEND_INPUT_YIELD_MS,
                                        max_output_tokens: None,
                                        truncation_policy: context
                                            .step_context
                                            .settings
                                            .model_info
                                            .truncation_policy
                                            .into(),
                                        interaction_event: Some(WriteStdinInteractionEvent {
                                            session: &session,
                                            turn: &turn,
                                        }),
                                    },
                                )
                                .await
                                .map_err(|err| {
                                    FunctionCallError::RespondToModel(format!(
                                        "manage_task send_input failed: {err}"
                                    ))
                                })?;
                            Ok(boxed_tool_output(response))
                        }
                        ParsedTaskId::Schedule(sched_id) => Err(FunctionCallError::RespondToModel(
                            format!("cannot send_input to schedule {sched_id}; use kill to cancel"),
                        )),
                        ParsedTaskId::Subagent(target) => {
                            let target_id = resolve_subagent_id(&session, &turn, &target).await?;
                            let receipt = session
                                .services
                                .agent_control
                                .send(SendRequest {
                                    caller: session.thread_id,
                                    target: AgentTarget::Id(target_id),
                                    resume_config: (*turn.config).clone(),
                                    input: AgentInput::UserInput(vec![ResolvedUserInput::Text {
                                        text: input,
                                        text_elements: Vec::new(),
                                    }]),
                                    start_options: TurnStartOptions::default(),
                                })
                                .await
                                .map_err(|err| {
                                    FunctionCallError::RespondToModel(err.to_string())
                                })?;
                            Ok(boxed_tool_output(FunctionToolOutput::from_text(
                                format!(
                                    "delivered input to agent:{} (submission_id={})",
                                    receipt.thread_id, receipt.submission_id
                                ),
                                Some(true),
                            )))
                        }
                    }
                }
                ManageTaskAction::Kill => {
                    let raw_id = args.task_id.as_deref().ok_or_else(|| {
                        FunctionCallError::RespondToModel(
                            "`task_id` is required for action=\"kill\"".to_string(),
                        )
                    })?;
                    match parse_task_id(raw_id)? {
                        ParsedTaskId::Command(pid) => {
                            let stopped = session
                                .services
                                .unified_exec_manager
                                .terminate_process(pid)
                                .await;
                            if stopped {
                                Ok(boxed_tool_output(FunctionToolOutput::from_text(
                                    format!("terminated command task cmd:{pid}"),
                                    Some(true),
                                )))
                            } else {
                                Err(FunctionCallError::RespondToModel(format!(
                                    "unknown command task cmd:{pid}"
                                )))
                            }
                        }
                        ParsedTaskId::Schedule(sched_id) => {
                            if session.services.task_scheduler.cancel(&sched_id) {
                                Ok(boxed_tool_output(FunctionToolOutput::from_text(
                                    format!("cancelled schedule {sched_id}"),
                                    Some(true),
                                )))
                            } else {
                                Err(FunctionCallError::RespondToModel(format!(
                                    "unknown schedule task {sched_id}"
                                )))
                            }
                        }
                        ParsedTaskId::Subagent(target) => {
                            let target_id = resolve_subagent_id(&session, &turn, &target).await?;
                            let info = session
                                .services
                                .agent_control
                                .interrupt(
                                    session.thread_id,
                                    AgentTarget::Id(target_id),
                                    turn.multi_agent_version,
                                )
                                .await
                                .map_err(|err| {
                                    FunctionCallError::RespondToModel(err.to_string())
                                })?;
                            Ok(boxed_tool_output(FunctionToolOutput::from_text(
                                format!(
                                    "interrupted subagent agent:{target_id} (previous_status={:?})",
                                    info.status()
                                ),
                                Some(true),
                            )))
                        }
                    }
                }
            }
        })
    }
}

async fn resolve_subagent_id(
    session: &crate::session::session::Session,
    turn: &crate::session::turn_context::TurnContext,
    target: &str,
) -> Result<ThreadId, FunctionCallError> {
    session
        .services
        .agent_control
        .resolve(
            session.thread_id,
            turn.parent_thread_id,
            &turn.session_source,
            target,
        )
        .await
        .map_err(|err| FunctionCallError::RespondToModel(err.to_string()))
}

impl CoreToolRuntime for ManageTaskHandler {
    fn matches_kind(&self, payload: &ToolPayload) -> bool {
        matches!(payload, ToolPayload::Function { .. })
    }
}
