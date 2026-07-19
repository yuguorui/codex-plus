use codex_apply_patch::AppliedPatchDelta;
use codex_exec_server::FileSystemSandboxContext;
use codex_exec_server::GetMetadataOptions;
use codex_exec_server::ReadFileOptions;
use codex_protocol::exec_output::ExecToolCallOutput;
use codex_protocol::exec_output::StreamOutput;
use codex_protocol::protocol::ExecCommandSource;
use codex_sandboxing::policy_transforms::effective_file_system_sandbox_policy;
use codex_utils_path_uri::PathUri;
use serde::Deserialize;
use std::collections::HashMap;
use std::io;
use std::sync::Arc;
use std::time::Duration;

use crate::function_tool::FunctionCallError;
use crate::safety::PatchSandboxRoute;
use crate::safety::assess_file_write_safety;
use crate::sandboxing::SandboxPermissions;
use crate::session::turn_context::TurnEnvironment;
use crate::tools::context::FunctionToolOutput;
use crate::tools::context::ToolEnvironments;
use crate::tools::context::ToolInvocation;
use crate::tools::context::ToolPayload;
use crate::tools::context::boxed_tool_output;
use crate::tools::events::ToolEmitter;
use crate::tools::events::ToolEventCtx;
use crate::tools::handlers::ToolEnvironmentArgs;
use crate::tools::handlers::apply_granted_turn_permissions;
use crate::tools::handlers::apply_patch::write_permissions_for_paths;
use crate::tools::handlers::file_change_event::FileChangeEvent;
use crate::tools::handlers::file_change_event::file_change_event;
use crate::tools::handlers::file_change_event::path_event_key;
use crate::tools::handlers::file_edit::edit_approval_patch_text;
use crate::tools::handlers::file_edit::edit_approval_requirement;
use crate::tools::handlers::file_edit::ensure_turn_diff_display_roots;
use crate::tools::handlers::file_path::resolve_tool_path;
use crate::tools::handlers::file_system_sandbox_policy_context_for_cwd;
use crate::tools::handlers::function_tool_environment;
use crate::tools::handlers::hashline_spec::HashlineToolOptions;
use crate::tools::handlers::hashline_spec::create_hashline_tool;
use crate::tools::handlers::parse_arguments;
use crate::tools::handlers::verified_file_write::FileWriteCommitState;
use crate::tools::hook_names::HookToolName;
use crate::tools::orchestrator::ToolOrchestrator;
use crate::tools::registry::CoreToolRuntime;
use crate::tools::registry::PreToolUsePayload;
use crate::tools::runtimes::file_edit::FileEditRequest;
use crate::tools::runtimes::file_edit::FileEditRuntime;
use crate::tools::sandboxing::ExecApprovalRequirement;
use crate::tools::sandboxing::ToolCtx;
use crate::windows_sandbox::windows_sandbox_level_for_legacy_checks;
use codex_tools::ToolExecutor;
use codex_tools::ToolName;
use codex_tools::ToolSpec;

const DEFAULT_CONTEXT_LINES: usize = 2;
const FUZZY_RELOCATE_RADIUS: usize = 3;
const MAX_READ_LINES: usize = 500;
const MAX_FORMATTED_LINE_CHARS: usize = 4000;
const MAX_HASHLINE_FILE_SIZE: u64 = 16 * 1024 * 1024;

pub(crate) struct HashlineHandler {
    options: HashlineToolOptions,
}

impl HashlineHandler {
    pub(crate) fn new(options: HashlineToolOptions) -> Self {
        Self { options }
    }
}

impl Default for HashlineHandler {
    fn default() -> Self {
        Self {
            options: HashlineToolOptions {
                include_environment_id: false,
            },
        }
    }
}

#[derive(Debug, Deserialize)]
#[serde(rename_all = "snake_case")]
struct HashlineArgs {
    action: HashlineAction,
    path: String,
    #[serde(default)]
    environment_id: Option<String>,
    #[serde(default)]
    anchor: Option<String>,
    #[serde(default)]
    content: Option<String>,
    #[serde(default)]
    before: bool,
    #[serde(default)]
    context: Option<usize>,
}

#[derive(Clone, Copy, Debug, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "snake_case")]
enum HashlineAction {
    Read,
    Edit,
    Insert,
    Delete,
}

#[derive(Clone, Debug, PartialEq, Eq)]
struct Document {
    lines: Vec<String>,
    newline: &'static str,
    trailing_newline: bool,
}

struct LoadedDocument {
    document: Document,
    original: String,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Anchor {
    Hash(LineHash),
    LineHash { line: usize, hash: LineHash },
    Line(usize),
}

#[derive(Clone, Debug, PartialEq, Eq)]
struct ResolvedAnchor {
    index: usize,
    hash: LineHash,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum ResolveMode {
    Strict,
    Fuzzy,
}

#[derive(Clone, Copy, Debug, Hash, PartialEq, Eq)]
enum LineHash {
    Short(u8),
    Full(u16),
}

impl ToolExecutor<ToolInvocation> for HashlineHandler {
    fn tool_name(&self) -> ToolName {
        ToolName::plain("fuzz_view_edit")
    }

    fn spec(&self) -> ToolSpec {
        create_hashline_tool(self.options)
    }

    fn handle(&self, invocation: ToolInvocation) -> codex_tools::ToolExecutorFuture<'_> {
        Box::pin(self.handle_call(invocation))
    }
}

impl HashlineHandler {
    async fn handle_call(
        &self,
        invocation: ToolInvocation,
    ) -> Result<Box<dyn crate::tools::context::ToolOutput>, FunctionCallError> {
        let ToolInvocation {
            environments,
            session,
            step_context,
            cancellation_token,
            tracker,
            call_id,
            tool_name: invocation_tool_name,
            payload,
            ..
        } = invocation;
        let turn = step_context.turn.clone();
        let ToolPayload::Function { arguments } = payload else {
            return Err(FunctionCallError::RespondToModel(
                "fuzz_view_edit handler received unsupported payload".to_string(),
            ));
        };
        let args: HashlineArgs = parse_arguments(&arguments)?;
        let turn_environment = match &environments {
            ToolEnvironments::Arguments(envs) if let [(_, env)] = envs.as_slice() => env.as_ref(),
            ToolEnvironments::All => step_context
                .environments
                .resolve_env(args.environment_id.as_deref())?,
            _ => {
                return Err(FunctionCallError::Fatal(
                    "expected one executor for this call".to_string(),
                ));
            }
        };
        let cwd = turn_environment.cwd();
        let path = resolve_tool_path("fuzz_view_edit", "path", cwd, &args.path)?;
        let read_permissions = apply_granted_turn_permissions(
            step_context.as_ref(),
            turn_environment,
            cwd,
            SandboxPermissions::UseDefault,
            /*additional_permissions*/ None,
        );
        let sandbox = turn_environment.sandbox_context(read_permissions.additional_permissions);

        let output = match args.action {
            HashlineAction::Read => {
                let emitter = hashline_read_emitter(args.action, &path, cwd);
                let event_ctx = ToolEventCtx::new(
                    session.as_ref(),
                    turn.as_ref(),
                    &step_context.settings.model_info,
                    &call_id,
                    None,
                );
                emitter.begin(event_ctx).await;
                let result = match read_document(turn_environment, &path, Some(&sandbox)).await {
                    Ok(loaded) => read_output(
                        &loaded.document,
                        args.anchor.as_deref(),
                        context_lines(args.context),
                    ),
                    Err(error) => Err(error),
                };
                match result {
                    Ok(output) => {
                        let event_ctx = ToolEventCtx::new(
                            session.as_ref(),
                            turn.as_ref(),
                            &step_context.settings.model_info,
                            &call_id,
                            None,
                        );
                        emitter
                            .finish(
                                event_ctx,
                                Ok(hashline_output(0, output.clone(), String::new())),
                                None,
                            )
                            .await?;
                        output
                    }
                    Err(error) => {
                        let event_ctx = ToolEventCtx::new(
                            session.as_ref(),
                            turn.as_ref(),
                            &step_context.settings.model_info,
                            &call_id,
                            None,
                        );
                        let _ = emitter
                            .finish(
                                event_ctx,
                                Ok(hashline_output(1, String::new(), error.to_string())),
                                None,
                            )
                            .await;
                        return Err(error);
                    }
                }
            }
            HashlineAction::Edit | HashlineAction::Insert | HashlineAction::Delete => {
                let LoadedDocument {
                    document: mut doc,
                    original,
                } = read_document(turn_environment, &path, Some(&sandbox)).await?;
                let content = args.content.as_deref();
                let changed = apply_mutation(&mut doc, &args, content)?;
                let after = doc.render();
                if original == after {
                    mutation_output(changed, &doc, context_lines(args.context), None)
                } else {
                    let FileChangeEvent { changes, delta } = file_change_event(
                        &path,
                        Some(&original),
                        &after,
                        /*context_radius*/ 1,
                    );
                    let cwd = turn_environment.cwd().clone();
                    let approval_sandbox =
                        turn_environment.sandbox_context(/*additional_permissions*/ None);
                    let policy_context =
                        file_system_sandbox_policy_context_for_cwd(&approval_sandbox, &cwd);
                    let sandbox_route = if turn_environment.environment().is_remote() {
                        PatchSandboxRoute::ExecutorManaged
                    } else {
                        PatchSandboxRoute::Platform(windows_sandbox_level_for_legacy_checks(
                            turn_environment.config().windows_sandbox_type,
                            turn_environment.config().windows_sandbox_level,
                        ))
                    };
                    let environment_id = turn_environment.selection.environment_id.clone();
                    let granted_permissions =
                        step_context.turn.granted_permissions(&environment_id);
                    let base_file_system_sandbox_policy = turn_environment
                        .permission_profile()
                        .file_system_sandbox_policy();
                    let file_system_sandbox_policy = effective_file_system_sandbox_policy(
                        &base_file_system_sandbox_policy,
                        granted_permissions.as_ref(),
                    );
                    let matching = sandbox_route
                        .prepare_matching(&file_system_sandbox_policy, &policy_context)
                        .map_err(|error| {
                            FunctionCallError::RespondToModel(format!(
                                "failed to prepare fuzz_view_edit permissions: {error}"
                            ))
                        })?;
                    let safety = assess_file_write_safety(
                        &path,
                        step_context.settings.approval_policy(),
                        turn_environment.permission_profile(),
                        &matching,
                    )
                    .map_err(|error| {
                        FunctionCallError::RespondToModel(format!(
                            "failed to check fuzz_view_edit permissions: {error}"
                        ))
                    })?;
                    let exec_approval_requirement =
                        edit_approval_requirement(safety, "fuzz_view_edit")?;
                    let additional_permissions =
                        write_permissions_for_paths(std::slice::from_ref(&path), &matching)
                            .map_err(|error| {
                                FunctionCallError::RespondToModel(format!(
                                    "failed to check fuzz_view_edit permissions: {error}"
                                ))
                            })?;
                    let effective_permissions = apply_granted_turn_permissions(
                        step_context.as_ref(),
                        turn_environment,
                        &cwd,
                        SandboxPermissions::UseDefault,
                        additional_permissions,
                    );
                    let approval_patch = edit_approval_patch_text(&path, &changes);
                    ensure_turn_diff_display_roots(
                        step_context.as_ref(),
                        &tracker,
                        &environment_id,
                        &cancellation_token,
                    )
                    .await?;
                    let emitter = ToolEmitter::file_change_for_environment(
                        changes.clone(),
                        matches!(
                            exec_approval_requirement,
                            ExecApprovalRequirement::Skip { .. }
                        ),
                        environment_id,
                        cwd.clone(),
                    );
                    let changes = Arc::new(
                        changes
                            .into_iter()
                            .map(|(path, change)| (path.to_string_lossy().into_owned(), change))
                            .collect(),
                    );
                    let event_ctx = ToolEventCtx::new(
                        session.as_ref(),
                        turn.as_ref(),
                        &step_context.settings.model_info,
                        &call_id,
                        Some(&tracker),
                    );
                    emitter.begin(event_ctx).await;

                    let request = FileEditRequest {
                        turn_environment: turn_environment.clone(),
                        tool_name: "fuzz_view_edit",
                        path: path.clone(),
                        path_summary: path_display(&path),
                        cwd,
                        expected: Some(original.into_bytes()),
                        updated: after.into_bytes(),
                        changes,
                        approval_patch,
                        exec_approval_requirement,
                        additional_permissions: effective_permissions.additional_permissions,
                        permissions_preapproved: effective_permissions.permissions_preapproved,
                    };
                    let tool_ctx = ToolCtx {
                        session: session.clone(),
                        step_context: step_context.clone(),
                        cancellation_token,
                        call_id: call_id.to_string(),
                        tool_name: invocation_tool_name,
                    };
                    let mut orchestrator = ToolOrchestrator::new();
                    let mut runtime = FileEditRuntime::new();
                    let result = orchestrator.run(&mut runtime, &request, &tool_ctx).await;
                    let event_ctx = ToolEventCtx::new(
                        session.as_ref(),
                        turn.as_ref(),
                        &step_context.settings.model_info,
                        &call_id,
                        Some(&tracker),
                    );
                    match result {
                        Ok(_) => {
                            emitter
                                .finish(
                                    event_ctx,
                                    Ok(hashline_output(0, String::new(), String::new())),
                                    delta.as_ref(),
                                )
                                .await?;
                        }
                        Err(error) => {
                            if let Some(failure) = runtime.take_failure_for_error(&error) {
                                let empty_delta = AppliedPatchDelta::default();
                                let applied_delta = match failure.commit_state {
                                    FileWriteCommitState::NotCommitted => Some(&empty_delta),
                                    FileWriteCommitState::Committed => delta.as_ref(),
                                    FileWriteCommitState::Unknown => None,
                                };
                                let _ = emitter
                                    .finish(
                                        event_ctx,
                                        Ok(hashline_output(
                                            1,
                                            String::new(),
                                            failure.message.clone(),
                                        )),
                                        applied_delta,
                                    )
                                    .await;
                                return Err(FunctionCallError::RespondToModel(failure.message));
                            }
                            return match emitter.finish(event_ctx, Err(error), None).await {
                                Err(model_error) => Err(model_error),
                                Ok(_) => Err(FunctionCallError::RespondToModel(
                                    "fuzz_view_edit approval did not produce a result".to_string(),
                                )),
                            };
                        }
                    }
                    mutation_output(changed, &doc, context_lines(args.context), Some(&path))
                }
            }
        };

        Ok(boxed_tool_output(FunctionToolOutput::from_text(
            output,
            Some(true),
        )))
    }
}

impl CoreToolRuntime for HashlineHandler {
    fn environments_for_input(
        &self,
        invocation: &ToolInvocation,
    ) -> Result<ToolEnvironments, FunctionCallError> {
        function_tool_environment(invocation, |args: ToolEnvironmentArgs| args.environment_id)
    }

    fn pre_tool_use_payload(&self, invocation: &ToolInvocation) -> Option<PreToolUsePayload> {
        let ToolPayload::Function { arguments } = &invocation.payload else {
            return None;
        };
        let input = serde_json::from_str(arguments).ok()?;
        Some(PreToolUsePayload {
            tool_name: HookToolName::new("fuzz_view_edit"),
            tool_input: input,
        })
    }
}

fn hashline_output(exit_code: i32, stdout: String, stderr: String) -> ExecToolCallOutput {
    ExecToolCallOutput {
        exit_code,
        stdout: StreamOutput::new(stdout.clone()),
        stderr: StreamOutput::new(stderr.clone()),
        aggregated_output: StreamOutput::new(if exit_code != 0 { stderr } else { stdout }),
        duration: Duration::ZERO,
        timed_out: false,
    }
}
fn hashline_read_emitter(action: HashlineAction, path: &PathUri, cwd: &PathUri) -> ToolEmitter {
    let action_name_str = action_name(action);
    let path_display = path_display(path);
    let file_name = path.basename().unwrap_or_else(|| path_display.clone());
    ToolEmitter::read(
        vec![
            "fuzz_view_edit".to_string(),
            action_name_str.to_string(),
            path_display,
        ],
        cwd.clone(),
        ExecCommandSource::Agent,
        file_name,
        path_event_key(path),
    )
}

async fn read_document(
    turn_environment: &TurnEnvironment,
    path: &PathUri,
    sandbox: Option<&FileSystemSandboxContext>,
) -> Result<LoadedDocument, FunctionCallError> {
    let fs = turn_environment.environment().get_filesystem();
    match fs
        .get_metadata(path, GetMetadataOptions::default(), sandbox)
        .await
    {
        Ok(metadata) => {
            if metadata.size > MAX_HASHLINE_FILE_SIZE {
                return Err(FunctionCallError::RespondToModel(format!(
                    "fuzz_view_edit file `{}` is too large ({} bytes); maximum supported size is {MAX_HASHLINE_FILE_SIZE} bytes",
                    path_display(path),
                    metadata.size
                )));
            }
        }
        Err(error) if error.kind() == io::ErrorKind::Unsupported => {}
        Err(error) => {
            return Err(FunctionCallError::RespondToModel(format!(
                "fuzz_view_edit failed to read `{}`: {error}",
                path_display(path)
            )));
        }
    }
    let bytes = fs
        .read_file(path, ReadFileOptions::default(), sandbox)
        .await
        .map_err(|error| {
            FunctionCallError::RespondToModel(format!(
                "fuzz_view_edit failed to read `{}`: {error}",
                path_display(path)
            ))
        })?;
    if u64::try_from(bytes.len()).unwrap_or(u64::MAX) > MAX_HASHLINE_FILE_SIZE {
        return Err(FunctionCallError::RespondToModel(format!(
            "fuzz_view_edit file `{}` is too large ({} bytes); maximum supported size is {MAX_HASHLINE_FILE_SIZE} bytes",
            path_display(path),
            bytes.len()
        )));
    }
    let text = String::from_utf8(bytes).map_err(|error| {
        FunctionCallError::RespondToModel(format!(
            "fuzz_view_edit only supports UTF-8 text files; `{}` is not valid UTF-8: {error}",
            path_display(path)
        ))
    })?;
    let document = Document::parse(&text);
    Ok(LoadedDocument {
        document,
        original: text,
    })
}

fn path_display(path: &PathUri) -> String {
    path.inferred_native_path_string()
}

fn require_anchor(args: &HashlineArgs) -> Result<&str, FunctionCallError> {
    args.anchor.as_deref().ok_or_else(|| {
        FunctionCallError::RespondToModel(format!(
            "fuzz_view_edit action `{}` requires `anchor`",
            action_name(args.action)
        ))
    })
}

fn require_content(args: &HashlineArgs) -> Result<&str, FunctionCallError> {
    args.content.as_deref().ok_or_else(|| {
        FunctionCallError::RespondToModel(format!(
            "fuzz_view_edit action `{}` requires `content`",
            action_name(args.action)
        ))
    })
}

fn context_lines(context: Option<usize>) -> usize {
    context.unwrap_or(DEFAULT_CONTEXT_LINES).min(20)
}

fn action_name(action: HashlineAction) -> &'static str {
    match action {
        HashlineAction::Read => "read",
        HashlineAction::Edit => "edit",
        HashlineAction::Insert => "insert",
        HashlineAction::Delete => "delete",
    }
}

impl Document {
    fn parse(text: &str) -> Self {
        let mut crlf_count = 0usize;
        let mut lf_count = 0usize;
        let bytes = text.as_bytes();
        for (idx, &byte) in bytes.iter().enumerate() {
            if byte == b'\n' {
                if idx > 0 && bytes[idx - 1] == b'\r' {
                    crlf_count += 1;
                } else {
                    lf_count += 1;
                }
            }
        }
        let newline = if crlf_count > lf_count { "\r\n" } else { "\n" };
        let trailing_newline = text.ends_with('\n');
        let body = text.strip_suffix('\n').unwrap_or(text);
        let body = body.strip_suffix('\r').unwrap_or(body);
        let lines = if text.is_empty() {
            Vec::new()
        } else {
            body.split('\n')
                .map(|line| line.strip_suffix('\r').unwrap_or(line).to_string())
                .collect()
        };
        Self {
            lines,
            newline,
            trailing_newline,
        }
    }

    fn render(&self) -> String {
        if self.lines.is_empty() {
            return String::new();
        }
        let mut rendered = self.lines.join(self.newline);
        if self.trailing_newline {
            rendered.push_str(self.newline);
        }
        rendered
    }

    fn hash_at(&self, index: usize) -> LineHash {
        full_hash(&self.lines[index])
    }

    fn hash_index(&self) -> HashMap<LineHash, Vec<usize>> {
        let mut index = HashMap::new();
        for (line_index, line) in self.lines.iter().enumerate() {
            let full = full_hash(line);
            index.entry(full).or_insert_with(Vec::new).push(line_index);
            index
                .entry(full.short())
                .or_insert_with(Vec::new)
                .push(line_index);
        }
        index
    }
}

fn read_output(
    doc: &Document,
    anchor: Option<&str>,
    context: usize,
) -> Result<String, FunctionCallError> {
    let mut notes = Vec::new();
    let (start, end) = if let Some(anchor) = anchor {
        if let Some((left, right)) = anchor.split_once("..") {
            if right.contains("..") {
                return Err(invalid_anchor(anchor));
            }
            let start_index = if left.is_empty() {
                0
            } else {
                read_anchor_index_unclamped(doc, left)?
            };
            let end_inclusive = if right.is_empty() {
                None
            } else {
                Some(read_anchor_index_unclamped(doc, right)?)
            };
            if let Some(end_inclusive) = end_inclusive
                && start_index > end_inclusive
            {
                return Err(FunctionCallError::RespondToModel(format!(
                    "fuzz_view_edit range `{anchor}` resolves backwards"
                )));
            }
            if start_index >= doc.lines.len() {
                return Ok(format!(
                    "(no lines: requested range starts past end of file; file has {} lines)",
                    doc.lines.len()
                ));
            }
            let end_index = match end_inclusive {
                Some(end_inclusive) => end_inclusive.saturating_add(1),
                None => start_index
                    .saturating_add(MAX_READ_LINES)
                    .min(doc.lines.len()),
            };
            let requested_end_line = read_requested_end_line(right, end_index);
            let clamped_end_index = end_index.min(doc.lines.len());
            let capped_end_index =
                clamped_end_index.min(start_index.saturating_add(MAX_READ_LINES));
            if clamped_end_index > capped_end_index {
                notes.push(format!(
                    "(showing {MAX_READ_LINES} lines starting at line {}; requested range capped at {MAX_READ_LINES} lines per read)",
                    start_index + 1,
                ));
            } else if end_inclusive.is_none() && doc.lines.len() > capped_end_index {
                notes.push(format!(
                    "(showing {MAX_READ_LINES} lines starting at line {} of {} lines; use a later anchor range to read more)",
                    start_index + 1,
                    doc.lines.len(),
                ));
            } else if end_index > clamped_end_index {
                notes.push(format!(
                    "(showing through end of file; requested range extends past line {} but file has {} lines)",
                    requested_end_line,
                    doc.lines.len()
                ));
            }
            (start_index, capped_end_index)
        } else {
            let parsed = parse_anchor(anchor, /*allow_bare_line*/ true)?;
            if let Anchor::Line(line) = parsed
                && line > doc.lines.len()
            {
                return Ok(format!(
                    "(no lines: requested line {line} is past end of file; file has {} lines)",
                    doc.lines.len()
                ));
            }
            let resolved = resolve_anchor(doc, parsed, ResolveMode::Fuzzy)?;
            context_window(doc.lines.len(), resolved.index, resolved.index, context)
        }
    } else {
        let end = doc.lines.len().min(MAX_READ_LINES);
        (0, end)
    };
    let mut output = format_lines(doc, start, end, None);
    if anchor.is_none() && doc.lines.len() > MAX_READ_LINES {
        output.push_str(&format!(
            "\n(showing first {MAX_READ_LINES} of {} lines; use anchor with line range to read more)",
            doc.lines.len()
        ));
    }
    for note in notes {
        if !output.is_empty() {
            output.push('\n');
        }
        output.push_str(&note);
    }
    Ok(output)
}

fn read_anchor_index_unclamped(doc: &Document, anchor: &str) -> Result<usize, FunctionCallError> {
    match parse_anchor(anchor, /*allow_bare_line*/ true)? {
        Anchor::Line(line) => Ok(line - 1),
        anchor => Ok(resolve_anchor(doc, anchor, ResolveMode::Fuzzy)?.index),
    }
}

fn read_requested_end_line(right_anchor: &str, end_index: usize) -> usize {
    right_anchor
        .trim()
        .parse::<usize>()
        .ok()
        .filter(|line| *line > 0)
        .unwrap_or(end_index)
}

fn apply_mutation(
    doc: &mut Document,
    args: &HashlineArgs,
    content: Option<&str>,
) -> Result<(usize, usize, String), FunctionCallError> {
    match args.action {
        HashlineAction::Edit => {
            let anchor = require_anchor(args)?;
            let content = require_content(args)?;
            let replacement = split_content(content);
            let (start, end) = resolve_anchor_or_range(doc, anchor)?;
            if start == end && replacement.len() > 1 {
                return Err(FunctionCallError::RespondToModel(format!(
                    "fuzz_view_edit action `edit` with multi-line `content` requires an anchor range such as `12:abcd..15:ef01`; a single-line anchor would only replace line {} and can leave stale trailing lines. Use a range to replace an existing block, or delete the old range before inserting new content.",
                    start + 1
                )));
            }
            if replacement.is_empty() {
                doc.lines.drain(start..=end);
            } else {
                doc.lines.splice(start..=end, replacement.iter().cloned());
            }
            let changed_end = if replacement.is_empty() {
                start.min(doc.lines.len().saturating_sub(1))
            } else {
                start + replacement.len().saturating_sub(1)
            };
            Ok((start, changed_end, "Edited".to_string()))
        }
        HashlineAction::Insert => {
            let anchor = require_anchor(args)?;
            let content = content.ok_or_else(|| {
                FunctionCallError::RespondToModel(
                    "fuzz_view_edit action `insert` requires `content`".to_string(),
                )
            })?;
            let resolved = resolve_write_anchor(doc, anchor, anchor)?;
            let inserted = split_content(content);
            let insert_at = if args.before {
                resolved.index
            } else {
                resolved.index + 1
            };
            doc.lines
                .splice(insert_at..insert_at, inserted.iter().cloned());
            let changed_end = insert_at + inserted.len().saturating_sub(1);
            Ok((insert_at, changed_end, "Inserted".to_string()))
        }
        HashlineAction::Delete => {
            let anchor = require_anchor(args)?;
            let (start, end) = resolve_anchor_or_range(doc, anchor)?;
            doc.lines.drain(start..=end);
            let snippet_index = start.min(doc.lines.len().saturating_sub(1));
            Ok((snippet_index, snippet_index, "Deleted".to_string()))
        }
        HashlineAction::Read => Err(FunctionCallError::RespondToModel(
            "internal fuzz_view_edit mutation dispatch error".to_string(),
        )),
    }
}

fn mutation_output(
    changed: (usize, usize, String),
    doc: &Document,
    context: usize,
    path: Option<&PathUri>,
) -> String {
    let (start, end, verb) = changed;
    let (snippet_start, snippet_end) = context_window(doc.lines.len(), start, end, context);
    let path_suffix = path
        .map(|path| format!(" in `{}`", path_display(path)))
        .unwrap_or_default();
    format!(
        "{verb}{path_suffix}.\n{}",
        format_lines(doc, snippet_start, snippet_end, None)
    )
}

fn split_content(content: &str) -> Vec<String> {
    if content.is_empty() {
        return Vec::new();
    }
    let normalized = content.strip_suffix('\n').unwrap_or(content);
    let normalized = normalized.strip_suffix('\r').unwrap_or(normalized);
    normalized
        .split('\n')
        .map(|line| line.strip_suffix('\r').unwrap_or(line).to_string())
        .collect()
}

fn resolve_anchor_or_range(
    doc: &Document,
    anchor_or_range: &str,
) -> Result<(usize, usize), FunctionCallError> {
    if let Some((left, right)) = anchor_or_range.split_once("..") {
        if right.contains("..") {
            return Err(invalid_anchor(anchor_or_range));
        }
        let start = resolve_write_anchor(doc, left, anchor_or_range)?;
        let end = resolve_write_anchor(doc, right, anchor_or_range)?;
        if start.index > end.index {
            return Err(FunctionCallError::RespondToModel(format!(
                "fuzz_view_edit range `{anchor_or_range}` resolves backwards"
            )));
        }
        return Ok((start.index, end.index));
    }
    let resolved = resolve_write_anchor(doc, anchor_or_range, anchor_or_range)?;
    Ok((resolved.index, resolved.index))
}

fn resolve_write_anchor(
    doc: &Document,
    anchor: &str,
    anchor_or_range: &str,
) -> Result<ResolvedAnchor, FunctionCallError> {
    let trimmed = anchor.trim();
    if !trimmed.contains(':')
        && trimmed.bytes().all(|byte| byte.is_ascii_digit())
        && trimmed.parse::<usize>().ok().is_some_and(|line| line > 0)
    {
        if trimmed.len() == 4
            && let Ok(raw) = u16::from_str_radix(trimmed, 16)
        {
            let hash = LineHash::Full(raw);
            if doc.hash_index().contains_key(&hash) || trimmed.starts_with('0') {
                return resolve_anchor(doc, Anchor::Hash(hash), ResolveMode::Strict);
            }
        }
        return Err(FunctionCallError::RespondToModel(format!(
            "invalid fuzz_view_edit write anchor `{anchor_or_range}`; edit/insert/delete require `LINE:HASH` anchors or unique bare hashes, not bare line numbers"
        )));
    }
    resolve_anchor(
        doc,
        parse_anchor(anchor, /*allow_bare_line*/ false)?,
        ResolveMode::Strict,
    )
}

fn parse_anchor(anchor: &str, allow_bare_line: bool) -> Result<Anchor, FunctionCallError> {
    let anchor = anchor.trim();
    if anchor.is_empty() || anchor.contains("..") {
        return Err(invalid_anchor(anchor));
    }
    if let Some((line, hash)) = anchor.split_once(':') {
        let line = line
            .parse::<usize>()
            .ok()
            .filter(|line| *line > 0)
            .ok_or_else(|| invalid_anchor(anchor))?;
        return Ok(Anchor::LineHash {
            line,
            hash: parse_hash(hash, anchor)?,
        });
    }
    if allow_bare_line && let Some(line) = anchor.parse::<usize>().ok().filter(|line| *line > 0) {
        return Ok(Anchor::Line(line));
    }
    Ok(Anchor::Hash(parse_hash(anchor, anchor)?))
}

fn parse_hash(hash: &str, anchor: &str) -> Result<LineHash, FunctionCallError> {
    if !matches!(hash.len(), 2 | 4) || !hash.bytes().all(|byte| byte.is_ascii_hexdigit()) {
        return Err(invalid_anchor(anchor));
    }
    if hash.len() == 2 {
        return u8::from_str_radix(hash, 16)
            .map(LineHash::Short)
            .map_err(|_| invalid_anchor(anchor));
    }
    u16::from_str_radix(hash, 16)
        .map(LineHash::Full)
        .map_err(|_| invalid_anchor(anchor))
}

fn invalid_anchor(anchor: &str) -> FunctionCallError {
    FunctionCallError::RespondToModel(format!(
        "invalid fuzz_view_edit anchor `{anchor}`; expected `12:abcd`, `abcd`, `12` for read only, or `12:abcd..15:ef01`"
    ))
}

fn resolve_anchor(
    doc: &Document,
    anchor: Anchor,
    mode: ResolveMode,
) -> Result<ResolvedAnchor, FunctionCallError> {
    let index = doc.hash_index();
    match anchor {
        Anchor::Hash(hash) => match index.get(&hash).map(Vec::as_slice).unwrap_or(&[]) {
            [] => Err(FunctionCallError::RespondToModel(format!(
                "fuzz_view_edit hash `{}` was not found",
                format_short_hash(hash)
            ))),
            [line] => Ok(ResolvedAnchor { index: *line, hash }),
            matches => Err(FunctionCallError::RespondToModel(format!(
                "fuzz_view_edit hash `{}` is ambiguous; it appears on lines {}",
                format_short_hash(hash),
                join_line_numbers(matches)
            ))),
        },
        Anchor::LineHash { line, hash } => {
            let requested_index = line - 1;
            if doc
                .lines
                .get(requested_index)
                .is_some_and(|_| hash.matches(doc.hash_at(requested_index)))
            {
                return Ok(ResolvedAnchor {
                    index: requested_index,
                    hash,
                });
            }
            if mode == ResolveMode::Strict {
                return Err(stale_anchor(doc, line, hash));
            }

            match relocate_anchor(
                requested_index,
                index.get(&hash).map(Vec::as_slice).unwrap_or(&[]),
            ) {
                Some(index) => Ok(ResolvedAnchor { index, hash }),
                None => Err(stale_anchor(doc, line, hash)),
            }
        }
        Anchor::Line(line) => {
            let index = line - 1;
            if doc.lines.get(index).is_none() {
                return Err(FunctionCallError::RespondToModel(format!(
                    "fuzz_view_edit line {line} is out of range (file has {} lines)",
                    doc.lines.len()
                )));
            }
            Ok(ResolvedAnchor {
                index,
                hash: doc.hash_at(index),
            })
        }
    }
}

fn relocate_anchor(requested_index: usize, candidates: &[usize]) -> Option<usize> {
    match candidates {
        [] => None,
        [single] => (single.abs_diff(requested_index) <= FUZZY_RELOCATE_RADIUS).then_some(*single),
        many => {
            let closest = many
                .iter()
                .min_by_key(|candidate| candidate.abs_diff(requested_index))
                .copied()?;
            (closest.abs_diff(requested_index) <= FUZZY_RELOCATE_RADIUS).then_some(closest)
        }
    }
}

fn stale_anchor(doc: &Document, line: usize, expected_hash: LineHash) -> FunctionCallError {
    let requested_index = line.saturating_sub(1);
    let actual = doc
        .lines
        .get(requested_index)
        .map(|_| format_short_hash(doc.hash_at(requested_index)))
        .unwrap_or_else(|| "missing".to_string());
    let (start, end) = context_window(doc.lines.len(), requested_index, requested_index, 2);
    FunctionCallError::RespondToModel(format!(
        "line {line} content changed since last read (expected hash {}, got {actual})\n{}",
        format_short_hash(expected_hash),
        format_lines(doc, start, end, Some(requested_index))
    ))
}

fn context_window(
    line_count: usize,
    start_index: usize,
    end_index: usize,
    context: usize,
) -> (usize, usize) {
    if line_count == 0 {
        return (0, 0);
    }
    let start = start_index.saturating_sub(context);
    let end = (end_index + context + 1).min(line_count);
    (start, end)
}

fn format_lines(doc: &Document, start: usize, end: usize, marker_index: Option<usize>) -> String {
    if doc.lines.is_empty() {
        return "<empty file>".to_string();
    }
    let mut output = String::new();
    for index in start..end {
        if marker_index == Some(index) {
            output.push_str(">>> ");
        }
        output.push_str(&format!(
            "{}:{}|{}\n",
            index + 1,
            format_short_hash(doc.hash_at(index)),
            format_line_content(&doc.lines[index])
        ));
    }
    output
}

fn format_line_content(line: &str) -> String {
    let mut chars = line.chars();
    let truncated: String = chars.by_ref().take(MAX_FORMATTED_LINE_CHARS).collect();
    if chars.next().is_some() {
        let total_chars = MAX_FORMATTED_LINE_CHARS + 1 + chars.count();
        format!(
            "{truncated}... [truncated to first {MAX_FORMATTED_LINE_CHARS} of {total_chars} chars]"
        )
    } else {
        truncated
    }
}

fn join_line_numbers(indices: &[usize]) -> String {
    indices
        .iter()
        .map(|index| (index + 1).to_string())
        .collect::<Vec<_>>()
        .join(", ")
}

fn full_hash(line: &str) -> LineHash {
    LineHash::Full((xxh32(line.trim_end().as_bytes(), 0) & 0xffff) as u16)
}

#[cfg(test)]
fn short_hash(line: &str) -> LineHash {
    full_hash(line).short()
}

fn format_short_hash(hash: LineHash) -> String {
    match hash {
        LineHash::Short(hash) => format!("{hash:02x}"),
        LineHash::Full(hash) => format!("{hash:04x}"),
    }
}

impl LineHash {
    fn short(self) -> Self {
        match self {
            LineHash::Short(hash) => LineHash::Short(hash),
            LineHash::Full(hash) => LineHash::Short((hash & 0xff) as u8),
        }
    }

    fn matches(self, actual: Self) -> bool {
        match self {
            LineHash::Short(_) => self == actual.short(),
            LineHash::Full(_) => self == actual,
        }
    }
}

fn xxh32(input: &[u8], seed: u32) -> u32 {
    const PRIME32_1: u32 = 0x9e37_79b1;
    const PRIME32_2: u32 = 0x85eb_ca77;
    const PRIME32_3: u32 = 0xc2b2_ae3d;
    const PRIME32_4: u32 = 0x27d4_eb2f;
    const PRIME32_5: u32 = 0x1656_67b1;

    let mut offset = 0;
    let len = input.len() as u32;
    let mut hash;
    if input.len() >= 16 {
        let mut v1 = seed.wrapping_add(PRIME32_1).wrapping_add(PRIME32_2);
        let mut v2 = seed.wrapping_add(PRIME32_2);
        let mut v3 = seed;
        let mut v4 = seed.wrapping_sub(PRIME32_1);
        while offset <= input.len() - 16 {
            v1 = round(v1, read_u32(input, offset));
            v2 = round(v2, read_u32(input, offset + 4));
            v3 = round(v3, read_u32(input, offset + 8));
            v4 = round(v4, read_u32(input, offset + 12));
            offset += 16;
        }
        hash = v1
            .rotate_left(1)
            .wrapping_add(v2.rotate_left(7))
            .wrapping_add(v3.rotate_left(12))
            .wrapping_add(v4.rotate_left(18));
    } else {
        hash = seed.wrapping_add(PRIME32_5);
    }

    hash = hash.wrapping_add(len);
    while offset + 4 <= input.len() {
        hash = hash
            .wrapping_add(read_u32(input, offset).wrapping_mul(PRIME32_3))
            .rotate_left(17)
            .wrapping_mul(PRIME32_4);
        offset += 4;
    }
    while offset < input.len() {
        hash = hash
            .wrapping_add(u32::from(input[offset]).wrapping_mul(PRIME32_5))
            .rotate_left(11)
            .wrapping_mul(PRIME32_1);
        offset += 1;
    }
    avalanche(hash)
}

fn round(acc: u32, input: u32) -> u32 {
    const PRIME32_1: u32 = 0x9e37_79b1;
    const PRIME32_2: u32 = 0x85eb_ca77;

    acc.wrapping_add(input.wrapping_mul(PRIME32_2))
        .rotate_left(13)
        .wrapping_mul(PRIME32_1)
}

fn avalanche(mut hash: u32) -> u32 {
    const PRIME32_2: u32 = 0x85eb_ca77;
    const PRIME32_3: u32 = 0xc2b2_ae3d;

    hash ^= hash >> 15;
    hash = hash.wrapping_mul(PRIME32_2);
    hash ^= hash >> 13;
    hash = hash.wrapping_mul(PRIME32_3);
    hash ^= hash >> 16;
    hash
}

fn read_u32(input: &[u8], offset: usize) -> u32 {
    u32::from_le_bytes([
        input[offset],
        input[offset + 1],
        input[offset + 2],
        input[offset + 3],
    ])
}

#[cfg(test)]
#[path = "hashline_tests.rs"]
mod tests;

#[cfg(test)]
mod regression_tests {
    use super::*;

    fn make_args(action: HashlineAction, anchor: String, content: Option<&str>) -> HashlineArgs {
        HashlineArgs {
            action,
            path: "demo.txt".to_string(),
            environment_id: None,
            anchor: Some(anchor),
            content: content.map(ToString::to_string),
            before: false,
            context: None,
        }
    }

    #[test]
    fn mixed_crlf_and_lf_file_splits_all_lines_cleanly() {
        let doc = Document::parse("alpha\nbeta\r\ngamma\ndelta\n");

        assert_eq!(doc.lines, vec!["alpha", "beta", "gamma", "delta"]);
        assert_eq!(doc.newline, "\n");
        assert_eq!(doc.render(), "alpha\nbeta\ngamma\ndelta\n");
    }

    #[test]
    fn single_blank_line_content_inserts_and_edits_blank_line() {
        let mut doc = Document::parse("alpha\nbeta\n");
        let insert_args = make_args(
            HashlineAction::Insert,
            format!("1:{}", format_short_hash(full_hash("alpha"))),
            Some("\n"),
        );
        apply_mutation(&mut doc, &insert_args, insert_args.content.as_deref())
            .expect("insert single blank line");
        assert_eq!(doc.render(), "alpha\n\nbeta\n");

        let edit_args = make_args(
            HashlineAction::Edit,
            format!("3:{}", format_short_hash(full_hash("beta"))),
            Some("\r\n"),
        );
        apply_mutation(&mut doc, &edit_args, edit_args.content.as_deref())
            .expect("edit line into blank line");
        assert_eq!(doc.render(), "alpha\n\n\n");
    }

    #[test]
    fn backwards_range_ten_to_nine_returns_error() {
        let content = (1..=20)
            .map(|index| format!("line-{index}"))
            .collect::<Vec<_>>()
            .join("\n");
        let doc = Document::parse(&format!("{content}\n"));

        let error = read_output(&doc, Some("10..9"), DEFAULT_CONTEXT_LINES)
            .expect_err("10..9 must resolve backwards");
        match error {
            FunctionCallError::RespondToModel(message) => {
                assert!(message.contains("resolves backwards"), "{message}");
            }
            other => panic!("unexpected error: {other:?}"),
        }
    }

    #[test]
    fn explicit_read_range_is_capped_to_max_read_lines() {
        let content = (1..=MAX_READ_LINES + 50)
            .map(|index| format!("line-{index}"))
            .collect::<Vec<_>>()
            .join("\n");
        let doc = Document::parse(&format!("{content}\n"));

        let output = read_output(
            &doc,
            Some(&format!("1..{}", MAX_READ_LINES + 50)),
            DEFAULT_CONTEXT_LINES,
        )
        .expect("read capped range");

        assert!(output.contains(&format!("capped at {MAX_READ_LINES} lines per read")));
        assert!(!output.contains(&format!("|line-{}", MAX_READ_LINES + 1)));
    }

    #[test]
    fn all_digit_four_char_hex_hash_works_as_bare_write_anchor() {
        let target_line = (0..10_000)
            .map(|i| format!("candidate-line-{i}"))
            .find(|line| {
                let formatted = format_short_hash(full_hash(line));
                formatted.len() == 4
                    && formatted.bytes().all(|byte| byte.is_ascii_digit())
                    && !formatted.starts_with('0')
            })
            .expect("find a line with a non-zero-prefixed all-digit 4-char hash");
        let bare_hash = format_short_hash(full_hash(&target_line));

        let mut doc = Document::parse(&format!("alpha\n{target_line}\ngamma\n"));
        let edit_args = make_args(HashlineAction::Edit, bare_hash, Some("REPLACED"));
        apply_mutation(&mut doc, &edit_args, edit_args.content.as_deref())
            .expect("edit via all-digit 4-char bare hash");
        assert_eq!(doc.render(), "alpha\nREPLACED\ngamma\n");
    }

    #[test]
    fn insert_rejects_bare_line_numbers() {
        // Construct a line whose 2-char short hash is "12" to verify bare "12" is still rejected.
        let matching_short_hash_line = (0..10_000)
            .map(|i| format!("short-hash-line-{i}"))
            .find(|line| format_short_hash(short_hash(line)) == "12")
            .expect("find line with short hash 12");
        let mut doc = Document::parse(&format!("alpha\n{matching_short_hash_line}\n"));

        for bare_line in ["1", "12"] {
            let args = make_args(HashlineAction::Insert, bare_line.to_string(), Some("new"));
            let error = apply_mutation(&mut doc, &args, args.content.as_deref())
                .expect_err("insert must reject bare line number");
            match error {
                FunctionCallError::RespondToModel(message) => {
                    assert!(message.contains("bare line numbers"), "{message}");
                }
                other => panic!("unexpected error: {other:?}"),
            }
        }
    }

    #[test]
    fn deleting_all_lines_renders_empty_file_without_stray_newline() {
        let mut doc = Document::parse("only-line\n");
        let args = make_args(
            HashlineAction::Delete,
            format!("1:{}", format_short_hash(full_hash("only-line"))),
            None,
        );
        apply_mutation(&mut doc, &args, None).expect("delete only line");

        assert!(doc.lines.is_empty());
        assert_eq!(doc.render(), "");
    }
}
