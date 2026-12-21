//! Built-in `schedule` tool: schedules one-shot timers (with optional event-driven
//! early cancellation) or recurring 5-field cron jobs (with optional zero-token
//! local `watch_cmd` prechecks).

use std::collections::BTreeMap;

use codex_tools::JsonSchema;
use codex_tools::ResponsesApiTool;
use codex_tools::ToolName;
use codex_tools::ToolSearchInfo;
use codex_tools::ToolSearchSourceInfo;
use codex_tools::ToolSpec;
use serde::Deserialize;
use serde::Serialize;

use crate::function_tool::FunctionCallError;
use crate::scheduler::CronScheduleRequest;
use crate::scheduler::MAX_ONE_SHOT_DURATION_SECONDS;
use crate::scheduler::OneShotScheduleRequest;
use crate::scheduler::TimerCondition;
use crate::scheduler::WatchMode;
use crate::scheduler::WatchSpec;
use crate::tools::context::FunctionToolOutput;
use crate::tools::context::ToolInvocation;
use crate::tools::context::ToolPayload;
use crate::tools::context::boxed_tool_output;
use crate::tools::handlers::parse_arguments;
use crate::tools::registry::CoreToolRuntime;
use crate::tools::registry::ToolExecutor;

pub(crate) const SCHEDULE_TOOL_NAME: &str = "schedule";

pub struct ScheduleHandler;

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
struct ScheduleArgs {
    prompt: String,
    #[serde(default)]
    duration_seconds: Option<u64>,
    #[serde(default)]
    cron_expression: Option<String>,
    #[serde(default)]
    timer_condition: Option<String>,
    #[serde(default)]
    max_iterations: Option<u64>,
    #[serde(default)]
    exact_timing: bool,
    #[serde(default)]
    is_daemon: bool,
    #[serde(default)]
    watch_cmd: Option<String>,
    #[serde(default)]
    watch_mode: Option<String>,
}

#[derive(Debug, Serialize)]
struct ScheduleResponse {
    task_id: String,
    kind: String,
    schedule: String,
    next_fire: Option<String>,
    is_daemon: bool,
    #[serde(skip_serializing_if = "Option::is_none")]
    max_iterations: Option<u64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    watch_cmd: Option<String>,
}

pub(crate) fn create_schedule_tool() -> ToolSpec {
    let properties = BTreeMap::from([
        (
            "prompt".to_string(),
            JsonSchema::string(Some(
                "Notification message delivered to you when the timer fires or the cron triggers."
                    .to_string(),
            )),
        ),
        (
            "duration_seconds".to_string(),
            JsonSchema::number(Some(format!(
                "Seconds to wait for a one-shot timer (1..={MAX_ONE_SHOT_DURATION_SECONDS}). Mutually exclusive with cron_expression."
            ))),
        ),
        (
            "cron_expression".to_string(),
            JsonSchema::string(Some(
                "Standard 5-field cron expression for a recurring schedule (e.g. '*/5 * * * *' or '@hourly'). Mutually exclusive with duration_seconds."
                    .to_string(),
            )),
        ),
        (
            "timer_condition".to_string(),
            JsonSchema::string(Some(
                "Timer only. Cancels the timer early when a matching event arrives: 'never' (default), 'any' (any background command/subagent notification), or a specific task ID (e.g. 'cmd:12345' or 'agent:<id>')."
                    .to_string(),
            )),
        ),
        (
            "max_iterations".to_string(),
            JsonSchema::number(Some(
                "Cron only. Maximum number of notifications delivered before stopping; defaults to unlimited."
                    .to_string(),
            )),
        ),
        (
            "exact_timing".to_string(),
            JsonSchema::boolean(Some(
                "Cron only. Set true only when firing at exact wall-clock minute boundaries without jitter is required. Defaults to false (jittered)."
                    .to_string(),
            )),
        ),
        (
            "is_daemon".to_string(),
            JsonSchema::boolean(Some(
                "Cron only. Mark true for a standing background monitor meant to keep running across tasks in this session."
                    .to_string(),
            )),
        ),
        (
            "watch_cmd".to_string(),
            JsonSchema::string(Some(
                "Optional zero-token shell precheck command run locally on each tick before waking you. Only wakes you when watch_mode matches, and attaches the command output to the notification."
                    .to_string(),
            )),
        ),
        (
            "watch_mode".to_string(),
            JsonSchema::string_enum(
                vec![
                    serde_json::json!("on_change"),
                    serde_json::json!("on_success"),
                    serde_json::json!("on_failure"),
                ],
                Some(
                    "Condition for watch_cmd: 'on_change' (default, wakes on first tick and whenever exit code or output changes), 'on_success' (exit code 0), or 'on_failure' (non-zero exit code)."
                        .to_string(),
                ),
            ),
        ),
    ]);

    ToolSpec::Function(ResponsesApiTool {
        name: SCHEDULE_TOOL_NAME.to_string(),
        description: "Schedule a one-shot timer (duration_seconds) or a recurring cron check (cron_expression) that notifies you reactively with `prompt`. Runs in the background and returns immediately; end your turn or continue other work instead of sleeping or polling in a loop. Use `watch_cmd` for zero-token external-state checks that only wake you when state changes. Cancel or inspect schedules via `manage_task`."
            .to_string(),
        strict: false,
        defer_loading: None,
        parameters: JsonSchema::object(
            properties,
            Some(vec!["prompt".to_string()]),
            Some(false.into()),
        ),
        output_schema: None,
    })
}

impl ToolExecutor<ToolInvocation> for ScheduleHandler {
    fn tool_name(&self) -> ToolName {
        ToolName::plain(SCHEDULE_TOOL_NAME)
    }

    fn spec(&self) -> ToolSpec {
        create_schedule_tool()
    }

    fn search_info(&self) -> Option<ToolSearchInfo> {
        ToolSearchInfo::from_spec(
            "schedule timer cron crontab periodic poll watch external state delay reminder alarm wait"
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
                payload,
                ..
            } = invocation;
            let ToolPayload::Function { arguments } = payload else {
                return Err(FunctionCallError::RespondToModel(format!(
                    "{SCHEDULE_TOOL_NAME} handler received unsupported payload"
                )));
            };
            let args: ScheduleArgs = parse_arguments(&arguments)?;

            if args.duration_seconds.is_some() == args.cron_expression.is_some() {
                return Err(FunctionCallError::RespondToModel(
                    "specify exactly one of `duration_seconds` (one-shot timer) or `cron_expression` (recurring schedule)".to_string(),
                ));
            }

            let watch = match args
                .watch_cmd
                .as_deref()
                .map(str::trim)
                .filter(|s| !s.is_empty())
            {
                Some(command) => {
                    let mode = WatchMode::parse(args.watch_mode.as_deref())
                        .map_err(FunctionCallError::RespondToModel)?;
                    #[allow(deprecated)]
                    let cwd = Some(step_context.turn.cwd.to_path_buf());
                    Some(WatchSpec {
                        command: command.to_string(),
                        mode,
                        cwd,
                    })
                }
                None => None,
            };

            let snapshot = if let Some(duration_seconds) = args.duration_seconds {
                if args.max_iterations.is_some() || args.exact_timing || args.is_daemon {
                    return Err(FunctionCallError::RespondToModel(
                        "`max_iterations`, `exact_timing`, and `is_daemon` are only valid with `cron_expression`".to_string(),
                    ));
                }
                session
                    .services
                    .task_scheduler
                    .schedule_one_shot(
                        session.clone(),
                        OneShotScheduleRequest {
                            duration_seconds,
                            prompt: args.prompt,
                            timer_condition: TimerCondition::parse(args.timer_condition.as_deref()),
                            watch,
                        },
                    )
                    .map_err(FunctionCallError::RespondToModel)?
            } else {
                if args.timer_condition.is_some() {
                    return Err(FunctionCallError::RespondToModel(
                        "`timer_condition` is only valid with `duration_seconds`".to_string(),
                    ));
                }
                let cron_expression = args.cron_expression.unwrap_or_default();
                session
                    .services
                    .task_scheduler
                    .schedule_cron(
                        session.clone(),
                        CronScheduleRequest {
                            cron_expression,
                            prompt: args.prompt,
                            max_iterations: args.max_iterations,
                            exact_timing: args.exact_timing,
                            is_daemon: args.is_daemon,
                            watch,
                        },
                    )
                    .map_err(FunctionCallError::RespondToModel)?
            };

            let response = ScheduleResponse {
                task_id: snapshot.task_id,
                kind: snapshot.kind,
                schedule: snapshot.schedule_spec,
                next_fire: snapshot.next_fire_iso,
                is_daemon: snapshot.is_daemon,
                max_iterations: snapshot.max_iterations,
                watch_cmd: snapshot.watch_cmd,
            };
            let text = serde_json::to_string_pretty(&response).map_err(|err| {
                FunctionCallError::Fatal(format!("failed to serialize schedule response: {err}"))
            })?;
            Ok(boxed_tool_output(FunctionToolOutput::from_text(
                text,
                /*success*/ Some(true),
            )))
        })
    }
}

impl CoreToolRuntime for ScheduleHandler {
    fn matches_kind(&self, payload: &ToolPayload) -> bool {
        matches!(payload, ToolPayload::Function { .. })
    }
}
