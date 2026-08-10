use std::sync::Arc;

use codex_history::ResponseItemEnvelope;
use codex_tools::ConversationHistory;
use codex_tools::ResponsesApiNamespaceTool;
use codex_tools::ToolApprovalReviewMode;
use codex_tools::ToolCall as ExtensionToolCall;
use codex_tools::ToolEnvironment;
use codex_tools::ToolExecutionEnvironment;
use codex_tools::ToolName;
use codex_tools::ToolSearchInfo;
use codex_tools::ToolSpec;
use codex_utils_string::to_ascii_json_string;

use crate::tools::context::ToolEnvironments;
use crate::tools::context::ToolInvocation;
use crate::tools::context::ToolPayload;
use crate::tools::handlers::extension_agent_configuration::project_agent_configuration;
use crate::tools::handlers::extension_environment::project_execution_environments;
use crate::tools::handlers::extension_turn_activity::CoreTurnActivitySubscription;
use crate::tools::handlers::extension_turn_item_emitter::CoreTurnItemEmitter;
use crate::tools::is_goal_tool;
use crate::tools::lifecycle::extension_tool_call_source;
use crate::tools::registry::CoreToolRuntime;
use crate::tools::registry::ToolExecutor;
use crate::turn_metadata::ExecutionMetadata;

pub(crate) struct ExtensionToolAdapter(Arc<dyn ToolExecutor>);

impl ExtensionToolAdapter {
    pub(crate) fn new(executor: Arc<dyn ToolExecutor>) -> Self {
        Self(executor)
    }
}

impl ToolExecutor<ToolInvocation> for ExtensionToolAdapter {
    fn tool_name(&self) -> ToolName {
        self.0.tool_name()
    }

    fn spec(&self) -> ToolSpec {
        self.0.spec()
    }

    fn exposure(&self) -> crate::tools::registry::ToolExposure {
        self.0.exposure()
    }

    fn availability(&self) -> codex_tools::ToolAvailability {
        self.0.availability()
    }

    fn supports_parallel_tool_calls(&self) -> bool {
        self.0.supports_parallel_tool_calls()
    }

    fn search_info(&self) -> Option<ToolSearchInfo> {
        self.0.search_info()
    }

    fn handle(&self, invocation: ToolInvocation) -> codex_tools::ToolExecutorFuture<'_> {
        Box::pin(async move {
            let step = &invocation.step_context;
            let default = step.environments.resolve_env(/*target*/ None).ok();
            let selected: Vec<_> = match &invocation.environments {
                ToolEnvironments::Arguments(environments) => {
                    environments.iter().map(|(_, env)| env.as_ref()).collect()
                }
                ToolEnvironments::All if self.0.uses_only_default_environment() => {
                    default.into_iter().collect()
                }
                _ => step.environments.turn_environments().collect(),
            };
            let accessors: Vec<_> = selected
                .into_iter()
                .map(|env| (env, step.fs_accessor(env)))
                .collect();
            let environments = accessors
                .iter()
                .map(|(environment, fs)| {
                    let mut target = ToolEnvironment::new(
                        environment.selection.environment_id.clone(),
                        environment.cwd().clone(),
                        fs,
                    );
                    target.is_default = default.is_some();
                    target
                })
                .collect();
            let execution_environments = project_execution_environments(&invocation).await;
            self.0
                .handle(to_extension_call(&invocation, environments, execution_environments).await)
                .await
        })
    }
}

impl CoreToolRuntime for ExtensionToolAdapter {
    fn environments_for_input(
        &self,
        invocation: &ToolInvocation,
    ) -> Result<ToolEnvironments, codex_tools::FunctionCallError> {
        let arguments = self.0.environment_arguments(&invocation.payload)?;
        if arguments.is_empty() {
            return Ok(ToolEnvironments::All);
        }
        arguments
            .into_iter()
            .map(|(field, id)| {
                let env = invocation
                    .step_context
                    .environments
                    .resolve_env(id.as_deref())?;
                Ok((field, Arc::new(env.clone())))
            })
            .collect::<Result<_, _>>()
            .map(ToolEnvironments::Arguments)
    }

    fn is_builtin_control_tool(&self) -> bool {
        let tool_name = self.0.tool_name();
        matches!(
            (tool_name.namespace.as_deref(), tool_name.name.as_str()),
            (
                Some("notes"),
                "list_files_by_prefix"
                    | "read_file"
                    | "search_contents"
                    | "append_to_file"
                    | "write_file"
            ) | (
                Some("history"),
                "list_windows" | "list_items" | "read_item" | "search_contents"
            )
        ) || is_goal_tool(&tool_name)
    }

    fn with_updated_hook_input(
        &self,
        invocation: &ToolInvocation,
        updated_input: serde_json::Value,
    ) -> Result<ToolPayload, codex_tools::FunctionCallError> {
        let payload =
            crate::tools::registry::with_updated_function_input(invocation, updated_input)?;
        // A hook can't add targets after Core has already selected the filesystems.
        if matches!(invocation.environments, ToolEnvironments::All)
            && !self.0.environment_arguments(&payload)?.is_empty()
        {
            return Err(codex_tools::FunctionCallError::RespondToModel(
                "hook input rewrite cannot add environment selectors".into(),
            ));
        }
        Ok(payload)
    }

    fn matches_kind(&self, payload: &ToolPayload) -> bool {
        match payload {
            ToolPayload::Function { .. } => true,
            ToolPayload::Custom { .. } => match self.0.spec() {
                ToolSpec::Freeform(_) => true,
                ToolSpec::Namespace(namespace) => namespace.tools.iter().any(|tool| {
                    matches!(
                        tool,
                        ResponsesApiNamespaceTool::Custom(tool)
                            if tool.name == self.0.tool_name().name
                    )
                }),
                ToolSpec::Function(_)
                | ToolSpec::ToolSearch { .. }
                | ToolSpec::WebSearch { .. } => false,
            },
            ToolPayload::ToolSearch { .. } => false,
        }
    }
}

async fn to_extension_call<'a>(
    invocation: &ToolInvocation,
    environments: Vec<ToolEnvironment<'a>>,
    execution_environments: Vec<ToolExecutionEnvironment>,
) -> ExtensionToolCall<'a> {
    let history = invocation
        .session
        .clone_history()
        .await
        .into_shared_annotated_items();
    let conversation_history = ConversationHistory::new_deferred(move || {
        Arc::unwrap_or_clone(history)
            .into_iter()
            .map(ResponseItemEnvelope::into_item)
            .collect()
    });
    let settings = &invocation.step_context.settings;
    let codex_turn_metadata = invocation
        .step_context
        .turn
        .turn_metadata_state
        .current_meta_value_for_extension_request(ExecutionMetadata::from_settings(
            &invocation.step_context.settings,
        ))
        .and_then(|metadata| to_ascii_json_string(&metadata).ok());
    let turn_state = invocation
        .session
        .turn_state_for(&invocation.step_context.turn)
        .await;
    let (activity_rx, pending_activity) = invocation
        .session
        .subscribe_input_activity(|turn| turn.same_execution(&invocation.step_context.turn))
        .await;
    let strict_auto_review = invocation.step_context.turn.strict_auto_review_enabled();
    let approval_review_mode = if strict_auto_review {
        ToolApprovalReviewMode::StrictAutomatic
    } else {
        match settings.approvals_reviewer() {
            codex_protocol::config_types::ApprovalsReviewer::User => ToolApprovalReviewMode::User,
            codex_protocol::config_types::ApprovalsReviewer::AutoReview => {
                ToolApprovalReviewMode::Automatic
            }
        }
    };
    let turn_activity = Arc::new(CoreTurnActivitySubscription::new(
        activity_rx,
        pending_activity,
        turn_state,
    ));
    let agent_configuration = project_agent_configuration(invocation).await;
    ExtensionToolCall {
        turn_id: invocation.step_context.turn.sub_id.clone(),
        call_id: invocation.call_id.to_string(),
        tool_name: invocation.tool_name.clone(),
        model: settings.model_info.slug.clone(),
        codex_turn_metadata,
        truncation_policy: settings.model_info.truncation_policy.into(),
        source: extension_tool_call_source(invocation.source.clone()),
        conversation_history,
        turn_item_emitter: Arc::new(CoreTurnItemEmitter::new(
            Arc::downgrade(&invocation.session),
            Arc::downgrade(&invocation.step_context),
            invocation.cancellation_token.clone(),
            invocation.call_id.to_string(),
            invocation.tool_name.clone(),
            approval_review_mode,
            turn_activity,
            execution_environments,
        )),
        attachment_store: Arc::clone(&invocation.session.services.image_store),
        ephemeral: invocation.step_context.turn.config.ephemeral,
        environments,
        agent_configuration: Some(agent_configuration),
        payload: invocation.payload.clone(),
    }
}

#[cfg(test)]
mod tests {
    use std::sync::Arc;

    use codex_extension_items::ExtensionItem;
    use codex_extension_items::image_generation::GeneratedImageRef;
    use codex_extension_items::image_generation::ImageGenerationItem;
    use codex_extension_items::web_search::WebSearchItem;
    use codex_protocol::items::TurnItem;
    use codex_protocol::models::ContentItem;
    use codex_protocol::models::ResponseItem;
    use codex_protocol::protocol::EventMsg;
    use codex_protocol::protocol::ImageGenerationBeginEvent;
    use codex_protocol::protocol::ImageGenerationEndEvent;
    use codex_tools::ExtensionTurnItem;
    use codex_tools::ToolCallSource as ExtensionToolCallSource;
    use codex_utils_absolute_path::test_support::PathExt;
    use codex_utils_absolute_path::test_support::test_path_buf;
    use codex_utils_path_uri::PathUri;
    use core_test_support::responses::strip_response_item_id;
    use core_test_support::responses::strip_response_item_ids;
    use pretty_assertions::assert_eq;
    use serde_json::json;
    use tokio::sync::Mutex;

    use super::CoreTurnItemEmitter;
    use super::ExtensionToolAdapter;
    use crate::config::Config;
    use crate::session::step_context::StepContext;
    use crate::tools::context::ToolCallSource;
    use crate::tools::context::ToolInvocation;
    use crate::tools::context::ToolPayload;
    use crate::tools::hook_names::HookToolName;
    use crate::tools::registry::CoreToolRuntime;
    use crate::tools::registry::PostToolUsePayload;
    use crate::tools::registry::PreToolUsePayload;
    use crate::turn_diff_tracker::TurnDiffTracker;

    struct StubExtensionExecutor;

    impl codex_extension_api::ToolExecutor for StubExtensionExecutor {
        fn tool_name(&self) -> codex_tools::ToolName {
            codex_tools::ToolName::plain("extension_echo")
        }

        fn spec(&self) -> codex_tools::ToolSpec {
            codex_tools::ToolSpec::Function(codex_tools::ResponsesApiTool {
                name: "extension_echo".to_string(),
                description: "Echoes arguments.".to_string(),
                strict: true,
                parameters: codex_tools::parse_tool_input_schema(&json!({
                    "type": "object",
                    "properties": {
                        "message": { "type": "string" },
                    },
                    "required": ["message"],
                    "additionalProperties": false,
                }))
                .expect("extension schema should parse"),
                output_schema: None,
                defer_loading: None,
            })
        }

        fn handle<'a>(
            &'a self,
            _call: codex_tools::ToolCall<'a>,
        ) -> codex_tools::ToolExecutorFuture<'a> {
            Box::pin(async {
                Ok(
                    Box::new(codex_tools::JsonToolOutput::new(json!({ "ok": true })))
                        as Box<dyn codex_tools::ToolOutput>,
                )
            })
        }
    }

    struct CapturingExtensionExecutor {
        captured_call: Arc<Mutex<Option<codex_tools::ToolCall<'static>>>>,
        captured_sandbox_cwds: Arc<Mutex<Vec<PathUri>>>,
    }

    impl codex_extension_api::ToolExecutor for CapturingExtensionExecutor {
        fn tool_name(&self) -> codex_tools::ToolName {
            codex_tools::ToolName::plain("extension_echo")
        }

        fn spec(&self) -> codex_tools::ToolSpec {
            codex_tools::ToolSpec::Function(codex_tools::ResponsesApiTool {
                name: "extension_echo".to_string(),
                description: "Captures arguments.".to_string(),
                strict: false,
                parameters: codex_tools::JsonSchema::default(),
                output_schema: None,
                defer_loading: None,
            })
        }

        fn handle<'a>(
            &'a self,
            call: codex_tools::ToolCall<'a>,
        ) -> codex_tools::ToolExecutorFuture<'a> {
            Box::pin(self.handle_call(call))
        }
    }

    impl CapturingExtensionExecutor {
        async fn handle_call(
            &self,
            call: codex_tools::ToolCall<'_>,
        ) -> Result<Box<dyn codex_tools::ToolOutput>, codex_tools::FunctionCallError> {
            call.turn_item_emitter
                .emit_started(ExtensionTurnItem {
                    item: ExtensionItem::WebSearch(WebSearchItem {
                        id: call.call_id.clone(),
                        query: String::new(),
                        action: None,
                        results: None,
                    }),
                    legacy_events: Vec::new(),
                })
                .await;
            // Record owned metadata only; the invocation lifetime belongs to this callback.
            *self.captured_sandbox_cwds.lock().await = call
                .environments
                .iter()
                .map(|environment| environment.cwd.clone())
                .collect();
            let call = codex_tools::ToolCall {
                environments: Vec::new(),
                ..call
            };
            *self.captured_call.lock().await = Some(call);
            Ok(
                Box::new(codex_tools::JsonToolOutput::new(json!({ "ok": true })))
                    as Box<dyn codex_tools::ToolOutput>,
            )
        }
    }

    #[test]
    fn function_extensions_reject_custom_payloads() {
        let handler = ExtensionToolAdapter::new(Arc::new(StubExtensionExecutor));

        assert!(handler.matches_kind(&ToolPayload::Function {
            arguments: "{}".to_string(),
        }));
        assert!(!handler.matches_kind(&ToolPayload::Custom {
            input: "raw input".to_string(),
        }));
    }

    #[tokio::test]
    async fn exposes_generic_hook_payloads() {
        let handler = ExtensionToolAdapter::new(Arc::new(StubExtensionExecutor));
        let (session, turn) =
            crate::session::tests::make_session_and_context_with_post_tool_use_hook(
                "^extension_echo$",
            )
            .await;
        let turn = Arc::new(turn);
        let invocation = ToolInvocation {
            session: session.into(),
            step_context: StepContext::for_test(Arc::clone(&turn)),
            cancellation_token: tokio_util::sync::CancellationToken::new(),
            tracker: Arc::new(tokio::sync::Mutex::new(TurnDiffTracker::new())),
            call_id: "call-extension".into(),
            tool_name: codex_tools::ToolName::plain("extension_echo"),
            source: ToolCallSource::Direct,
            native_call: None,
            environments: Default::default(),
            payload: ToolPayload::Function {
                arguments: json!({ "message": "hello" }).to_string(),
            },
        };
        let output = codex_tools::JsonToolOutput::new(json!({ "ok": true }));

        assert_eq!(
            CoreToolRuntime::pre_tool_use_payload(&handler, &invocation),
            Some(PreToolUsePayload {
                tool_name: HookToolName::new("extension_echo"),
                tool_input: json!({ "message": "hello" }),
            })
        );
        assert_eq!(
            CoreToolRuntime::post_tool_use_payload(&handler, &invocation, &output),
            Some(PostToolUsePayload {
                tool_cwd: None,
                tool_name: HookToolName::new("extension_echo"),
                tool_use_id: "call-extension".to_string(),
                parent_tool_use_id: None,
                tool_input: json!({ "message": "hello" }),
                tool_response: json!({ "ok": true }),
            })
        );
    }

    #[tokio::test]
    async fn passes_step_node_repl_flag_and_scoped_turn_item_emitter_to_extension_call() {
        let captured_call = Arc::new(Mutex::new(None));
        let captured_sandbox_cwds = Arc::new(Mutex::new(Vec::new()));
        let handler = ExtensionToolAdapter::new(Arc::new(CapturingExtensionExecutor {
            captured_call: Arc::clone(&captured_call),
            captured_sandbox_cwds: Arc::clone(&captured_sandbox_cwds),
        }));
        let (session, turn, rx) = crate::session::tests::make_session_and_context_with_rx().await;
        let weak_session = Arc::downgrade(&session);
        let weak_turn = Arc::downgrade(&turn);
        let turn_id = turn.sub_id.clone();
        let expected_sandbox_cwds = turn
            .initial_environments
            .turn_environments()
            .map(|environment| environment.cwd().clone())
            .collect::<Vec<_>>();
        let history_item = ResponseItem::Message {
            status: None,
            encrypted_content: None,
            id: None,
            role: "user".to_string(),
            content: vec![ContentItem::InputText {
                text: "extension history".to_string(),
            }],
            phase: None,
            internal_chat_message_metadata_passthrough: None,
        };
        session
            .record_conversation_items(
                &turn,
                turn.model_info(),
                std::slice::from_ref(&history_item),
            )
            .await;
        let expected_history_item = strip_response_item_id(
            session
                .clone_history()
                .await
                .raw_items()
                .next()
                .expect("history item")
                .clone(),
        );
        let raw_history_event = rx.recv().await.expect("history raw response item event");
        let EventMsg::RawResponseItem(raw_history_item) = raw_history_event.msg else {
            panic!("expected raw response item event");
        };
        assert_eq!(
            strip_response_item_id(raw_history_item.item),
            expected_history_item
        );
        let mut step_context = StepContext::for_test(Arc::clone(&turn));
        let settings = Arc::make_mut(
            &mut Arc::get_mut(&mut step_context)
                .expect("unshared step")
                .settings,
        );
        let model_info = Arc::make_mut(&mut settings.model_info);
        model_info.node_repl_disabled = !turn.model_info().node_repl_disabled;
        let node_repl_disabled = model_info.node_repl_disabled;
        let expected_base_instructions = session.get_base_instructions().await;
        let expected_model = settings.model_info.slug.clone();
        let expected_truncation_policy = settings.model_info.truncation_policy.into();
        let mut expected_agent_config = (*turn.config).clone();
        expected_agent_config.model = Some(expected_model.clone());
        expected_agent_config.model_reasoning_effort = settings.reasoning_effort().cloned();
        expected_agent_config.model_reasoning_summary = Some(settings.reasoning_summary);
        expected_agent_config
            .service_tier
            .clone_from(&settings.service_tier);
        expected_agent_config.permissions.approval_policy =
            codex_config::Constrained::allow_only(settings.approval_policy());
        expected_agent_config.approvals_reviewer = settings.approvals_reviewer();
        expected_agent_config.base_instructions = Some(expected_base_instructions.text);
        expected_agent_config.base_instructions_provenance = expected_base_instructions.provenance;
        expected_agent_config
            .developer_instructions
            .clone_from(&turn.developer_instructions);
        expected_agent_config.personality = turn.personality();
        expected_agent_config.model_provider = turn.provider.info().clone();
        drop(turn);
        let invocation = ToolInvocation {
            session,
            step_context,
            cancellation_token: tokio_util::sync::CancellationToken::new(),
            tracker: Arc::new(tokio::sync::Mutex::new(TurnDiffTracker::new())),
            call_id: "call-extension".into(),
            tool_name: codex_tools::ToolName::plain("extension_echo"),
            source: ToolCallSource::CodeMode {
                cell_id: "cell-1".to_string(),
                runtime_tool_call_id: "nested-call-1".to_string(),
            },
            native_call: None,
            environments: Default::default(),
            payload: ToolPayload::Function {
                arguments: json!({ "message": "hello" }).to_string(),
            },
        };

        crate::tools::registry::ToolExecutor::handle(&handler, invocation)
            .await
            .expect("extension call should succeed");

        let captured_call = captured_call.lock().await.clone().expect("captured call");
        assert!(weak_session.upgrade().is_none());
        assert!(weak_turn.upgrade().is_none());
        assert_eq!(captured_call.turn_id, turn_id);
        assert_eq!(captured_call.call_id, "call-extension");
        assert_eq!(
            captured_call.tool_name,
            codex_tools::ToolName::plain("extension_echo")
        );
        assert_eq!(captured_call.model, expected_model);
        assert_eq!(captured_call.truncation_policy, expected_truncation_policy);
        assert_eq!(
            captured_call.agent_configuration::<Config>(),
            Some(&expected_agent_config)
        );
        assert!(captured_call.turn_activity().is_some());
        let metadata: serde_json::Value = serde_json::from_str(
            captured_call
                .codex_turn_metadata
                .as_deref()
                .expect("turn metadata"),
        )
        .expect("metadata JSON");
        assert_eq!(metadata["node_repl_disabled"], json!(node_repl_disabled));
        assert_eq!(
            captured_call.source,
            ExtensionToolCallSource::CodeMode {
                cell_id: "cell-1".to_string(),
                runtime_tool_call_id: "nested-call-1".to_string(),
            }
        );
        assert_eq!(*captured_sandbox_cwds.lock().await, expected_sandbox_cwds);
        assert_eq!(
            strip_response_item_ids(captured_call.conversation_history.items()),
            vec![expected_history_item]
        );
        match captured_call.payload {
            ToolPayload::Function { arguments } => {
                assert_eq!(arguments, json!({ "message": "hello" }).to_string());
            }
            payload => panic!("expected function payload, got {payload:?}"),
        }

        let started = rx.recv().await.expect("item started event");
        let EventMsg::ItemStarted(started) = started.msg else {
            panic!("expected item started event");
        };
        let TurnItem::Extension(ExtensionItem::WebSearch(started_item)) = started.item else {
            panic!("expected extension web search item");
        };
        assert_eq!(
            started_item,
            WebSearchItem {
                id: "call-extension".to_string(),
                query: String::new(),
                action: None,
                results: None,
            }
        );
    }
    #[tokio::test]
    async fn image_generation_publication_preserves_extension_saved_path() {
        let (session, turn, rx) = crate::session::tests::make_session_and_context_with_rx().await;
        let expected_path = test_path_buf("/tmp/extension-claimed.png").abs();
        let step_context = StepContext::for_test(Arc::clone(&turn));
        let emitter = CoreTurnItemEmitter::new(
            Arc::downgrade(&session),
            Arc::downgrade(&step_context),
            tokio_util::sync::CancellationToken::new(),
            "call-image".to_string(),
            codex_tools::ToolName::plain("image_generation"),
            codex_tools::ToolApprovalReviewMode::User,
            {
                let (_activity_tx, activity_rx) =
                    tokio::sync::watch::channel(crate::session::InputQueueActivity::Mailbox);
                Arc::new(
                    crate::tools::handlers::extension_turn_activity::CoreTurnActivitySubscription::new(
                        activity_rx,
                        /*pending_activity*/ None,
                        /*turn_state*/ None,
                    ),
                )
            },
            Vec::new(),
        );
        let expected_started_item = ExtensionItem::ImageGeneration(ImageGenerationItem {
            id: "call-image".to_string(),
            status: "in_progress".to_string(),
            revised_prompt: None,
            image: GeneratedImageRef::Inline {
                result: Arc::default(),
            },
            transparent_background: None,
            failure: None,
            saved_path: None,
            saved_path_display: None,
            saved_path_uri: None,
            input_images: Vec::new(),
            imagegen_request_id: None,
            generation_id: None,
            image_metadata: Default::default(),
        });
        let expected_completed_item = ExtensionItem::ImageGeneration(ImageGenerationItem {
            id: "call-image".to_string(),
            status: "completed".to_string(),
            revised_prompt: Some("A tiny blue square".to_string()),
            image: GeneratedImageRef::Inline {
                result: Arc::from("cG5n"),
            },
            transparent_background: Some(true),
            failure: None,
            saved_path: Some(expected_path.clone().into()),
            saved_path_display: None,
            saved_path_uri: None,
            input_images: Vec::new(),
            imagegen_request_id: None,
            generation_id: None,
            image_metadata: Default::default(),
        });
        codex_tools::TurnItemEmitter::emit_started(
            &emitter,
            ExtensionTurnItem {
                item: expected_started_item.clone(),
                legacy_events: vec![EventMsg::ImageGenerationBegin(ImageGenerationBeginEvent {
                    call_id: "call-image".to_string(),
                })],
            },
        )
        .await;
        codex_tools::TurnItemEmitter::emit_completed(
            &emitter,
            ExtensionTurnItem {
                item: expected_completed_item.clone(),
                legacy_events: vec![EventMsg::ImageGenerationEnd(ImageGenerationEndEvent {
                    call_id: "call-image".to_string(),
                    status: "completed".to_string(),
                    revised_prompt: Some("A tiny blue square".to_string()),
                    image: GeneratedImageRef::Inline {
                        result: Arc::from("cG5n"),
                    },
                    transparent_background: Some(true),
                    failure: None,
                    saved_path: Some(expected_path.clone().into()),
                    saved_path_uri: None,
                    input_images: Vec::new(),
                    generation_id: None,
                    image_metadata: Default::default(),
                })],
            },
        )
        .await;

        let started = rx.recv().await.expect("item started event");
        let EventMsg::ItemStarted(started) = started.msg else {
            panic!("expected item started event");
        };
        let TurnItem::Extension(started_item) = started.item else {
            panic!("expected extension item");
        };
        let begin = rx.recv().await.expect("legacy image start event");
        assert!(matches!(begin.msg, EventMsg::ImageGenerationBegin(_)));
        let completed = rx.recv().await.expect("item completed event");
        let EventMsg::ItemCompleted(completed) = completed.msg else {
            panic!("expected item completed event");
        };
        let TurnItem::Extension(completed_item) = completed.item else {
            panic!("expected extension item");
        };
        let end = rx.recv().await.expect("legacy image end event");
        assert!(matches!(end.msg, EventMsg::ImageGenerationEnd(_)));

        assert_eq!(started_item, expected_started_item);
        assert_eq!(completed_item, expected_completed_item);
    }
}
