use super::*;
use crate::session::step_context::StepContext;
use crate::session::tests::make_session_and_context;
use crate::tools::context::ToolCallSource;
use crate::tools::context::ToolInvocation;
use crate::tools::registry::PreToolUsePayload;
use crate::turn_diff_tracker::TurnDiffTracker;
use pretty_assertions::assert_eq;
use serde_json::json;
use std::sync::Arc;
use tokio::sync::Mutex;

#[test]
fn write_args_map_to_create_shape() {
    let args = FileEditArgs::for_write(
        "/tmp/example.txt".to_string(),
        None,
        "hello\n".to_string(),
    );

    assert_eq!(args.file_path, "/tmp/example.txt");
    assert_eq!(args.old_string, "");
    assert_eq!(args.new_string, "hello\n");
    assert!(!args.replace_all);
}

#[tokio::test]
async fn pre_tool_use_payload_keeps_write_shape() {
    let (session, turn) = make_session_and_context().await;
    let turn = Arc::new(turn);
    let input = json!({
        "file_path": "/tmp/example.txt",
        "content": "hello"
    });
    let invocation = ToolInvocation {
        session: session.into(),
        step_context: StepContext::for_test(Arc::clone(&turn)),
        cancellation_token: tokio_util::sync::CancellationToken::new(),
        tracker: Arc::new(Mutex::new(TurnDiffTracker::new())),
        call_id: "call-write".to_string().into(),
        tool_name: ToolName::plain(FILE_WRITE_TOOL_NAME),
        source: ToolCallSource::Direct,
        native_call: None,
        environments: Default::default(),
        payload: ToolPayload::Function {
            arguments: input.to_string(),
        },
    };

    assert_eq!(
        FileWriteHandler::default().pre_tool_use_payload(&invocation),
        Some(PreToolUsePayload {
            tool_name: HookToolName::new(FILE_WRITE_TOOL_NAME),
            tool_input: input,
        })
    );
}
