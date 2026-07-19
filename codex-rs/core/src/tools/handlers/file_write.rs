use crate::function_tool::FunctionCallError;
use crate::tools::context::ToolEnvironments;
use crate::tools::context::ToolInvocation;
use crate::tools::context::ToolPayload;
use crate::tools::handlers::ToolEnvironmentArgs;
use crate::tools::handlers::file_edit::FileEditArgs;
use crate::tools::handlers::file_edit::handle_file_edit_args;
use crate::tools::handlers::file_path::bound_function_call_error;
use crate::tools::handlers::file_write_spec::FILE_WRITE_TOOL_NAME;
use crate::tools::handlers::file_write_spec::FileWriteToolOptions;
use crate::tools::handlers::file_write_spec::create_file_write_tool;
use crate::tools::handlers::function_tool_environment;
use crate::tools::handlers::parse_arguments;
use crate::tools::hook_names::HookToolName;
use crate::tools::registry::CoreToolRuntime;
use crate::tools::registry::PreToolUsePayload;
use codex_tools::ToolExecutor;
use codex_tools::ToolName;
use codex_tools::ToolSpec;
use serde::Deserialize;

pub(crate) struct FileWriteHandler {
    options: FileWriteToolOptions,
}

impl FileWriteHandler {
    pub(crate) fn new(options: FileWriteToolOptions) -> Self {
        Self { options }
    }
}

impl Default for FileWriteHandler {
    fn default() -> Self {
        Self::new(FileWriteToolOptions::default())
    }
}

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
struct FileWriteArgs {
    file_path: String,
    #[serde(default)]
    environment_id: Option<String>,
    content: String,
}

impl ToolExecutor<ToolInvocation> for FileWriteHandler {
    fn tool_name(&self) -> ToolName {
        ToolName::plain(FILE_WRITE_TOOL_NAME)
    }

    fn spec(&self) -> ToolSpec {
        create_file_write_tool(self.options)
    }

    fn supports_parallel_tool_calls(&self) -> bool {
        false
    }

    fn handle(&self, invocation: ToolInvocation) -> codex_tools::ToolExecutorFuture<'_> {
        Box::pin(async move {
            handle_file_write(invocation)
                .await
                .map_err(bound_function_call_error)
        })
    }
}

impl CoreToolRuntime for FileWriteHandler {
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
        Some(PreToolUsePayload {
            tool_name: HookToolName::new(FILE_WRITE_TOOL_NAME),
            tool_input: serde_json::from_str(arguments).ok()?,
        })
    }
}

async fn handle_file_write(
    invocation: ToolInvocation,
) -> Result<Box<dyn crate::tools::context::ToolOutput>, FunctionCallError> {
    let ToolPayload::Function { arguments } = &invocation.payload else {
        return Err(FunctionCallError::RespondToModel(
            "Write handler received unsupported payload".to_string(),
        ));
    };
    let args: FileWriteArgs = parse_arguments(arguments)?;
    handle_file_edit_args(
        invocation,
        FileEditArgs::for_write(args.file_path, args.environment_id, args.content),
        FILE_WRITE_TOOL_NAME,
        /*is_write*/ true,
    )
    .await
}

#[cfg(test)]
#[path = "file_write_tests.rs"]
mod tests;
