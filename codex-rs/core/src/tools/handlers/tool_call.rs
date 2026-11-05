use std::collections::BTreeMap;
use std::sync::atomic::AtomicU64;
use std::sync::atomic::Ordering;

use codex_protocol::openai_models::ToolMode;
use codex_tools::JsonSchema;
use codex_tools::ResponsesApiNamespaceTool;
use codex_tools::ResponsesApiTool;
use codex_tools::TOOL_CALL_TOOL_NAME;
use codex_tools::TOOL_SEARCH_TOOL_NAME;
use codex_tools::ToolExecutor;
use codex_tools::ToolExecutorFuture;
use codex_tools::ToolExposure;
use codex_tools::ToolName;
use codex_tools::ToolSpec;
use codex_tools::code_mode_name_for_tool_name;
use serde::Deserialize;
use serde_json::Value;

use crate::function_tool::FunctionCallError;
use crate::tools::context::ToolCallSource;
use crate::tools::context::ToolInvocation;
use crate::tools::context::ToolPayload;
use crate::tools::registry::CoreToolRuntime;
use crate::tools::registry::RegisteredTool;
use crate::tools::router::ToolCall;
use crate::tools::router::ToolRouter;

static NEXT_INNER_CALL_SEQ: AtomicU64 = AtomicU64::new(1);

const MAX_VALIDATION_ERRORS: usize = 3;

#[derive(Debug, Deserialize)]
struct ToolCallArgs {
    name: String,
    arguments: Value,
}

#[derive(Default)]
pub(crate) struct ToolCallHandler;

impl ToolCallHandler {
    fn spec_value() -> ToolSpec {
        let properties = BTreeMap::from([
            (
                "name".to_string(),
                JsonSchema::string(Some(
                    "Exact tool name returned by `tool_search` (for namespaced tools, use `<namespace>__<tool_name>`)."
                        .to_string(),
                )),
            ),
            (
                "arguments".to_string(),
                JsonSchema::object(
                    BTreeMap::new(),
                    /*required*/ None,
                    Some(true.into()),
                ),
            ),
        ]);
        ToolSpec::Function(ResponsesApiTool {
            name: TOOL_CALL_TOOL_NAME.to_string(),
            description: "Invoke a deferred tool discovered via `tool_search`. Pass the exact tool `name` and an `arguments` object matching its JSON Schema (for custom tools, pass `{\"input\": \"...\"}`).".to_string(),
            strict: false,
            defer_loading: None,
            parameters: JsonSchema::object(
                properties,
                Some(vec!["name".to_string(), "arguments".to_string()]),
                Some(false.into()),
            ),
            output_schema: None,
        })
    }

    async fn handle_call(
        &self,
        invocation: ToolInvocation,
    ) -> Result<Box<dyn crate::tools::context::ToolOutput>, FunctionCallError> {
        let ToolInvocation {
            session,
            step_context,
            cancellation_token,
            tracker,
            call_id,
            payload,
            ..
        } = invocation;

        let arguments = match payload {
            ToolPayload::Function { arguments } => arguments,
            _ => {
                return Err(FunctionCallError::Fatal(format!(
                    "{TOOL_CALL_TOOL_NAME} handler received unsupported payload"
                )));
            }
        };

        let args: ToolCallArgs = super::parse_arguments(&arguments)?;
        let raw_name = args.name.trim();
        if raw_name.is_empty() {
            return Err(FunctionCallError::RespondToModel(
                "`name` must not be empty".to_string(),
            ));
        }
        if !args.arguments.is_object() {
            return Err(FunctionCallError::RespondToModel(
                "`arguments` must be a JSON object matching the target tool schema".to_string(),
            ));
        }

        let router = &step_context.tool_router;
        let (target_name, target_tool) = resolve_deferred_tool(router, raw_name)?;
        let target_payload = build_validated_payload(target_tool, &target_name, args.arguments)?;

        let inner_seq = NEXT_INNER_CALL_SEQ.fetch_add(1, Ordering::Relaxed);
        let inner_call_id = format!("{}:tc{inner_seq}", call_id.as_str()).into();
        let inner_call = ToolCall {
            tool_name: target_name,
            call_id: inner_call_id,
            payload: target_payload,
            encrypted_function_args: None,
            native_call: None,
        };

        let result = router
            .dispatch_tool_call_with_code_mode_result(
                session,
                std::sync::Arc::clone(&step_context),
                cancellation_token,
                tracker,
                inner_call,
                ToolCallSource::Direct,
            )
            .await?;
        Ok(result.result)
    }
}

impl ToolExecutor<ToolInvocation> for ToolCallHandler {
    fn tool_name(&self) -> ToolName {
        ToolName::plain(TOOL_CALL_TOOL_NAME)
    }

    fn spec(&self) -> ToolSpec {
        Self::spec_value()
    }

    fn supports_parallel_tool_calls(&self) -> bool {
        true
    }

    fn handle(&self, invocation: ToolInvocation) -> ToolExecutorFuture<'_> {
        Box::pin(self.handle_call(invocation))
    }
}

impl CoreToolRuntime for ToolCallHandler {}

fn resolve_deferred_tool<'a>(
    router: &'a ToolRouter,
    raw_name: &str,
) -> Result<(ToolName, &'a RegisteredTool), FunctionCallError> {
    if raw_name == TOOL_CALL_TOOL_NAME || raw_name == TOOL_SEARCH_TOOL_NAME {
        return Err(FunctionCallError::RespondToModel(format!(
            "`{raw_name}` cannot be invoked through `{TOOL_CALL_TOOL_NAME}`"
        )));
    }

    let plain = ToolName::plain(raw_name).with_default_namespace();
    let matched = router
        .registered_tools()
        .find(|tool| tool.runtime.tool_name().with_default_namespace() == plain)
        .or_else(|| {
            router.registered_tools().find(|tool| {
                let candidate = tool.runtime.tool_name();
                code_mode_name_for_tool_name(&candidate) == raw_name
                    || candidate.to_string() == raw_name
            })
        })
        .ok_or_else(|| {
            FunctionCallError::RespondToModel(format!(
                "unknown tool `{raw_name}`; call `{TOOL_SEARCH_TOOL_NAME}` first to discover deferred tools"
            ))
        })?;

    let target_name = matched.runtime.tool_name();
    if target_name.is_default_namespace()
        && matches!(
            target_name.name.as_str(),
            TOOL_CALL_TOOL_NAME | TOOL_SEARCH_TOOL_NAME
        )
    {
        return Err(FunctionCallError::RespondToModel(format!(
            "`{raw_name}` cannot be invoked through `{TOOL_CALL_TOOL_NAME}`"
        )));
    }

    let allowed = match matched.exposure {
        ToolExposure::DeferredModelOnly => true,
        ToolExposure::Deferred => router.tool_mode() != ToolMode::CodeModeOnly,
        ToolExposure::Direct
        | ToolExposure::DirectModelOnly
        | ToolExposure::CodeModeOnly
        | ToolExposure::Hidden => false,
    };
    if !allowed {
        return Err(FunctionCallError::RespondToModel(match matched.exposure {
            ToolExposure::Direct | ToolExposure::DirectModelOnly => format!(
                "tool `{raw_name}` is already declared directly; call it directly instead of using `{TOOL_CALL_TOOL_NAME}`"
            ),
            ToolExposure::Deferred | ToolExposure::CodeModeOnly => {
                format!("tool `{raw_name}` must be called via `exec` in code-mode-only sessions")
            }
            ToolExposure::Hidden => {
                format!("tool `{raw_name}` is not callable via `{TOOL_CALL_TOOL_NAME}`")
            }
            ToolExposure::DeferredModelOnly => unreachable!(),
        }));
    }

    Ok((target_name, matched))
}

fn build_validated_payload(
    tool: &RegisteredTool,
    target_name: &ToolName,
    arguments: Value,
) -> Result<ToolPayload, FunctionCallError> {
    let spec = tool.spec();
    match spec.as_ref() {
        ToolSpec::Function(function) => {
            validate_json_arguments(&target_name.to_string(), &function.parameters, &arguments)?;
            Ok(ToolPayload::Function {
                arguments: serialize_arguments(&arguments)?,
            })
        }
        ToolSpec::Freeform(_) => build_custom_payload(&target_name.to_string(), &arguments),
        ToolSpec::Namespace(namespace) => {
            let member = namespace
                .tools
                .iter()
                .find(|member| match member {
                    ResponsesApiNamespaceTool::Function(function) => {
                        function.name == target_name.name
                    }
                    ResponsesApiNamespaceTool::Custom(custom) => custom.name == target_name.name,
                })
                .ok_or_else(|| {
                    FunctionCallError::RespondToModel(format!(
                        "tool `{target_name}` is not present in namespace `{}`",
                        namespace.name
                    ))
                })?;
            match member {
                ResponsesApiNamespaceTool::Function(function) => {
                    validate_json_arguments(
                        &code_mode_name_for_tool_name(target_name),
                        &function.parameters,
                        &arguments,
                    )?;
                    Ok(ToolPayload::Function {
                        arguments: serialize_arguments(&arguments)?,
                    })
                }
                ResponsesApiNamespaceTool::Custom(_) => {
                    build_custom_payload(&code_mode_name_for_tool_name(target_name), &arguments)
                }
            }
        }
        _ => Err(FunctionCallError::RespondToModel(format!(
            "tool `{target_name}` cannot be invoked via `{TOOL_CALL_TOOL_NAME}`"
        ))),
    }
}

fn build_custom_payload(
    target_name: &str,
    arguments: &Value,
) -> Result<ToolPayload, FunctionCallError> {
    let input = arguments
        .get("input")
        .and_then(Value::as_str)
        .ok_or_else(|| {
            FunctionCallError::RespondToModel(format!(
                "invalid arguments for custom tool `{target_name}`: expected object with string field `input`"
            ))
        })?;
    Ok(ToolPayload::Custom {
        input: input.to_string(),
    })
}

fn validate_json_arguments(
    target_name: &str,
    parameters: &JsonSchema,
    arguments: &Value,
) -> Result<(), FunctionCallError> {
    let schema = serde_json::to_value(parameters).map_err(|err| {
        FunctionCallError::Fatal(format!(
            "failed to serialize schema for `{target_name}`: {err}"
        ))
    })?;
    let validator = jsonschema::validator_for(&schema).map_err(|err| {
        FunctionCallError::Fatal(format!(
            "invalid JSON Schema for tool `{target_name}`: {err}"
        ))
    })?;
    let errors = validator
        .iter_errors(arguments)
        .take(MAX_VALIDATION_ERRORS)
        .map(|error| {
            let path = error.instance_path().to_string();
            if path.is_empty() {
                error.to_string()
            } else {
                format!("{path}: {error}")
            }
        })
        .collect::<Vec<_>>();
    if errors.is_empty() {
        return Ok(());
    }
    Err(FunctionCallError::RespondToModel(format!(
        "invalid arguments for tool `{target_name}`: {}",
        errors.join("; ")
    )))
}

fn serialize_arguments(arguments: &Value) -> Result<String, FunctionCallError> {
    serde_json::to_string(arguments).map_err(|err| {
        FunctionCallError::RespondToModel(format!("failed to serialize tool arguments: {err}"))
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use codex_tools::FreeformTool;
    use codex_tools::FreeformToolFormat;
    use codex_tools::JsonToolOutput;
    use codex_tools::ResponsesApiNamespace;
    use codex_tools::ToolExecutor;
    use codex_tools::ToolSpec;
    use pretty_assertions::assert_eq;
    use serde_json::json;
    use std::sync::Arc;

    struct DummyTool {
        tool_name: ToolName,
        spec: ToolSpec,
    }

    impl ToolExecutor<ToolInvocation> for DummyTool {
        fn tool_name(&self) -> ToolName {
            self.tool_name.clone()
        }

        fn spec(&self) -> ToolSpec {
            self.spec.clone()
        }

        fn handle(&self, _invocation: ToolInvocation) -> ToolExecutorFuture<'_> {
            Box::pin(async {
                Ok(crate::tools::context::boxed_tool_output(
                    JsonToolOutput::new(json!({"ok": true})),
                ))
            })
        }
    }

    impl CoreToolRuntime for DummyTool {}

    fn function_spec(name: &str) -> ResponsesApiTool {
        ResponsesApiTool {
            name: name.to_string(),
            description: "Lookup weather".to_string(),
            strict: false,
            defer_loading: None,
            parameters: JsonSchema::object(
                BTreeMap::from([(
                    "city".to_string(),
                    JsonSchema::string(Some("City name".to_string())),
                )]),
                Some(vec!["city".to_string()]),
                Some(false.into()),
            ),
            output_schema: None,
        }
    }

    fn custom_spec(name: &str) -> FreeformTool {
        FreeformTool {
            name: name.to_string(),
            description: "Apply patch".to_string(),
            defer_loading: None,
            format: FreeformToolFormat {
                r#type: "grammar".to_string(),
                syntax: "lark".to_string(),
                definition: "start: /.*$/".to_string(),
            },
        }
    }

    fn make_registry(
        entries: Vec<(ToolName, ToolSpec, ToolExposure)>,
    ) -> crate::tools::registry::ToolRegistry {
        let mut registry = crate::tools::registry::ToolRegistry::default();
        for (tool_name, spec, exposure) in entries {
            registry
                .register_trusted_with_exposure(Arc::new(DummyTool { tool_name, spec }), exposure);
        }
        registry
    }

    #[test]
    fn validates_function_and_namespace_arguments_locally() {
        let ns_name = ToolName::namespaced("mcp__weather", "get_weather");
        let registry = make_registry(vec![
            (
                ToolName::plain("get_weather"),
                ToolSpec::Function(function_spec("get_weather")),
                ToolExposure::Deferred,
            ),
            (
                ns_name.clone(),
                ToolSpec::Namespace(ResponsesApiNamespace {
                    name: "mcp__weather".to_string(),
                    description: "Weather tools".to_string(),
                    tools: vec![ResponsesApiNamespaceTool::Function(function_spec(
                        "get_weather",
                    ))],
                }),
                ToolExposure::Deferred,
            ),
        ]);
        let plain = registry
            .registered_tool(&ToolName::plain("get_weather"))
            .expect("plain tool registered");
        let ok = build_validated_payload(
            plain,
            &ToolName::plain("get_weather"),
            json!({"city": "Shanghai"}),
        )
        .expect("valid args should pass");
        assert_eq!(
            ok,
            ToolPayload::Function {
                arguments: r#"{"city":"Shanghai"}"#.to_string(),
            }
        );

        let missing = build_validated_payload(plain, &ToolName::plain("get_weather"), json!({}))
            .expect_err("missing required field should fail");
        assert!(
            matches!(missing, FunctionCallError::RespondToModel(ref msg) if msg.contains("city")),
            "unexpected error: {missing:?}"
        );

        let namespaced = registry
            .registered_tool(&ns_name)
            .expect("namespaced tool registered");
        let bad_type = build_validated_payload(namespaced, &ns_name, json!({"city": 42}))
            .expect_err("wrong field type should fail");
        assert!(
            matches!(bad_type, FunctionCallError::RespondToModel(ref msg) if msg.contains("mcp__weather__get_weather") && msg.contains("/city")),
            "unexpected error: {bad_type:?}"
        );
    }

    #[test]
    fn validates_custom_tool_input_field() {
        let registry = make_registry(vec![(
            ToolName::plain("patch_tool"),
            ToolSpec::Freeform(custom_spec("patch_tool")),
            ToolExposure::Deferred,
        )]);
        let custom = registry
            .registered_tool(&ToolName::plain("patch_tool"))
            .expect("custom tool registered");
        assert_eq!(
            build_validated_payload(
                custom,
                &ToolName::plain("patch_tool"),
                json!({"input": "*** Begin Patch"}),
            )
            .expect("valid custom args"),
            ToolPayload::Custom {
                input: "*** Begin Patch".to_string(),
            }
        );
        let err = build_validated_payload(custom, &ToolName::plain("patch_tool"), json!({}))
            .expect_err("missing input should fail");
        assert!(
            matches!(err, FunctionCallError::RespondToModel(ref msg) if msg.contains("input")),
            "unexpected error: {err:?}"
        );
    }

    #[tokio::test]
    async fn dispatches_deferred_tools_and_blocks_disallowed_targets() {
        use std::sync::atomic::AtomicUsize;

        struct CountingTool {
            tool_name: ToolName,
            spec: ToolSpec,
            calls: Arc<AtomicUsize>,
        }

        impl ToolExecutor<ToolInvocation> for CountingTool {
            fn tool_name(&self) -> ToolName {
                self.tool_name.clone()
            }

            fn spec(&self) -> ToolSpec {
                self.spec.clone()
            }

            fn handle(&self, invocation: ToolInvocation) -> ToolExecutorFuture<'_> {
                self.calls.fetch_add(1, Ordering::Relaxed);
                Box::pin(async move {
                    let ToolPayload::Function { arguments } = invocation.payload else {
                        return Err(FunctionCallError::Fatal("expected function payload".into()));
                    };
                    let parsed: Value =
                        serde_json::from_str(&arguments).expect("validated JSON arguments");
                    Ok(crate::tools::context::boxed_tool_output(
                        JsonToolOutput::new(json!({"called": parsed})),
                    ))
                })
            }
        }

        impl CoreToolRuntime for CountingTool {}

        let (session, turn) = crate::session::tests::make_session_and_context().await;
        let deferred_calls = Arc::new(AtomicUsize::new(0));
        let mcp_calls = Arc::new(AtomicUsize::new(0));
        let direct_calls = Arc::new(AtomicUsize::new(0));
        let hidden_calls = Arc::new(AtomicUsize::new(0));
        let ns_name = ToolName::namespaced("mcp__weather", "get_weather");

        let mut registry = crate::tools::registry::ToolRegistry::default();
        registry.register_trusted_with_exposure(
            Arc::new(ToolCallHandler),
            ToolExposure::DirectModelOnly,
        );
        registry.register_trusted_with_exposure(
            Arc::new(CountingTool {
                tool_name: ToolName::plain("lookup_item"),
                spec: ToolSpec::Function(function_spec("lookup_item")),
                calls: Arc::clone(&deferred_calls),
            }),
            ToolExposure::Deferred,
        );
        registry.register_trusted_with_exposure(
            Arc::new(CountingTool {
                tool_name: ns_name.clone(),
                spec: ToolSpec::Namespace(ResponsesApiNamespace {
                    name: "mcp__weather".to_string(),
                    description: "Weather tools".to_string(),
                    tools: vec![ResponsesApiNamespaceTool::Function(function_spec(
                        "get_weather",
                    ))],
                }),
                calls: Arc::clone(&mcp_calls),
            }),
            ToolExposure::Deferred,
        );
        registry.register_trusted_with_exposure(
            Arc::new(CountingTool {
                tool_name: ToolName::plain("direct_only"),
                spec: ToolSpec::Function(function_spec("direct_only")),
                calls: Arc::clone(&direct_calls),
            }),
            ToolExposure::Direct,
        );
        registry.register_trusted_with_exposure(
            Arc::new(CountingTool {
                tool_name: ToolName::plain("hidden_tool"),
                spec: ToolSpec::Function(function_spec("hidden_tool")),
                calls: Arc::clone(&hidden_calls),
            }),
            ToolExposure::Hidden,
        );

        let router = Arc::new(ToolRouter::from_parts(
            registry,
            /*model_visible_specs*/ Vec::new(),
            ToolMode::Direct,
            BTreeMap::new(),
            /*exec_definitions*/ None,
            /*tool_namespaces_info*/ None,
            /*child_management_tools*/ &[],
        ));
        let step_context = crate::session::step_context::StepContext::for_test(Arc::new(turn))
            .with_tool_router_for_test(Arc::clone(&router));
        let session = Arc::new(session);
        let invoke = |args: Value| {
            let session = Arc::clone(&session);
            let step_context = Arc::clone(&step_context);
            let router = Arc::clone(&router);
            async move {
                let call = ToolCall {
                    tool_name: ToolName::plain(TOOL_CALL_TOOL_NAME),
                    call_id: "call-outer".to_string().into(),
                    payload: ToolPayload::Function {
                        arguments: args.to_string(),
                    },
                    encrypted_function_args: None,
                    native_call: None,
                };
                router
                    .dispatch_tool_call_with_code_mode_result(
                        session,
                        step_context,
                        tokio_util::sync::CancellationToken::new(),
                        Arc::new(tokio::sync::Mutex::new(
                            crate::turn_diff_tracker::TurnDiffTracker::new(),
                        )),
                        call,
                        ToolCallSource::Direct,
                    )
                    .await
            }
        };

        // Plain deferred tool succeeds.
        let res = invoke(json!({"name": "lookup_item", "arguments": {"city": "Beijing"}}))
            .await
            .expect("plain deferred dispatch should succeed");
        assert_eq!(deferred_calls.load(Ordering::Relaxed), 1);
        assert!(res.result.log_output().contains("Beijing"));

        // Namespaced MCP tool succeeds via flattened `<namespace>__<tool>` name.
        let res =
            invoke(json!({"name": "mcp__weather__get_weather", "arguments": {"city": "Shanghai"}}))
                .await
                .expect("namespaced deferred dispatch should succeed");
        assert_eq!(mcp_calls.load(Ordering::Relaxed), 1);
        assert!(res.result.log_output().contains("Shanghai"));

        // Invalid schema rejects before calling target.
        let err = invoke(json!({"name": "lookup_item", "arguments": {}}))
            .await
            .err()
            .expect("invalid arguments must fail validation");
        assert_eq!(deferred_calls.load(Ordering::Relaxed), 1);
        assert!(matches!(err, FunctionCallError::RespondToModel(ref msg) if msg.contains("city")));

        // Self-recursion, direct, and hidden tools are rejected.
        assert!(
            invoke(json!({"name": "tool_call", "arguments": {}}))
                .await
                .is_err()
        );
        assert!(
            invoke(json!({"name": "tool_search", "arguments": {}}))
                .await
                .is_err()
        );
        assert!(
            invoke(json!({"name": "direct_only", "arguments": {"city": "X"}}))
                .await
                .is_err()
        );
        assert!(
            invoke(json!({"name": "hidden_tool", "arguments": {"city": "X"}}))
                .await
                .is_err()
        );
        assert_eq!(direct_calls.load(Ordering::Relaxed), 0);
        assert_eq!(hidden_calls.load(Ordering::Relaxed), 0);
    }
}
