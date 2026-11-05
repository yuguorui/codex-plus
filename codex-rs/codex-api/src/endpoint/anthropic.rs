use crate::auth::SharedAuthProvider;
use crate::common::Reasoning;
use crate::common::ResponseStream;
use crate::common::ResponsesApiRequest;
use crate::endpoint::session::EndpointSession;
use crate::error::ApiError;
use crate::provider::Provider;
use crate::requests::Compression;
use crate::requests::headers::build_session_headers;
use crate::requests::headers::insert_header;
use crate::requests::headers::subagent_header;
use crate::sse::spawn_anthropic_response_stream;
use crate::telemetry::SseTelemetry;
use codex_client::EncodedJsonBody;
use codex_client::HttpTransport;
use codex_client::RequestCompression;
use codex_client::RequestTelemetry;
use codex_protocol::error::InvalidToolArgumentsError;
use codex_protocol::models::ContentItem;
use codex_protocol::models::FunctionCallOutputBody;
use codex_protocol::models::FunctionCallOutputContentItem;
use codex_protocol::models::ImageDetail;
use codex_protocol::models::ImageReference;
use codex_protocol::models::ReasoningItemContent;
use codex_protocol::models::ResponseItem;
use codex_protocol::openai_models::ReasoningEffort;
use codex_protocol::protocol::SessionSource;
use http::HeaderMap;
use http::HeaderValue;
use http::Method;
use serde::Deserialize;
use serde::Serialize;
use serde_json::Value;
use std::collections::HashMap;
use std::collections::HashSet;
use std::sync::Arc;
use std::sync::OnceLock;
use tracing::instrument;
use tracing::warn;

const DEFAULT_ANTHROPIC_VERSION: &str = "2023-06-01";
/// Fallback `max_tokens` when the provider configures no output-token ceiling.
/// The Messages API still requires `max_tokens`; `output_config.effort` only
/// signals how hard the model should try, it does not replace the output cap.
const DEFAULT_MAX_TOKENS: u32 = 64000;

/// Process-global device identifier: 32 random bytes encoded as 64 hex chars.
/// Generated once per process lifetime, mirroring Claude Code's `crypto.randomBytes(32).toString("hex")`.
fn process_device_id() -> &'static str {
    static DEVICE_ID: OnceLock<String> = OnceLock::new();
    DEVICE_ID.get_or_init(|| {
        let mut bytes = [0u8; 32];
        use rand::RngCore;
        rand::rng().fill_bytes(&mut bytes);
        bytes.iter().map(|b| format!("{b:02x}")).collect()
    })
}

/// Metadata attached to every Anthropic Messages request for prompt-cache routing.
///
/// - `device_id`: random 64-hex string, stable for the process lifetime.
/// - `account_uuid`: always empty (no OAuth account context).
/// - `session_id`: UUID v4, regenerated each session.
#[derive(Clone, Debug, Serialize, PartialEq, Eq)]
struct AnthropicMetadata {
    device_id: String,
    account_uuid: String,
    session_id: String,
}

/// Wrapper that serializes as `{"user_id": "<stringified metadata>"}` per the Anthropic Messages API contract.
#[derive(Clone, Debug, PartialEq, Eq)]
struct AnthropicRequestMetadata {
    user_id: String,
}

impl Serialize for AnthropicRequestMetadata {
    fn serialize<S: serde::Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        use serde::ser::SerializeMap;
        let mut map = serializer.serialize_map(Some(1))?;
        map.serialize_entry("user_id", &self.user_id)?;
        map.end()
    }
}

pub struct AnthropicClient<T: HttpTransport> {
    session: EndpointSession<T>,
    sse_telemetry: Option<Arc<dyn SseTelemetry>>,
}

#[derive(Default)]
pub struct AnthropicOptions {
    pub session_id: Option<String>,
    pub thread_id: Option<String>,
    pub session_source: Option<SessionSource>,
    pub extra_headers: HeaderMap,
    pub compression: Compression,
    pub turn_state: Option<Arc<OnceLock<String>>>,
    /// Provider-configured output-token ceiling; `None` uses [`DEFAULT_MAX_TOKENS`].
    pub max_output_tokens: Option<u32>,
}

#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub(crate) struct AnthropicToolName {
    pub(crate) namespace: Option<String>,
    pub(crate) name: String,
    /// True for Responses custom/freeform tools that Anthropic exposes as a tool taking
    /// `{"input": string}`. The response parser must turn these back into `CustomToolCall`
    /// so the runtime receives `ToolPayload::Custom`.
    pub(crate) custom: bool,
}

pub(crate) type AnthropicToolNameMap = HashMap<String, AnthropicToolName>;

#[derive(Debug)]
struct AnthropicRequestBody {
    body: Value,
    tool_names: AnthropicToolNameMap,
    extra_body: HashMap<String, Value>,
}

#[derive(Debug, Serialize)]
struct AnthropicMessagesRequest {
    model: String,
    max_tokens: u32,
    messages: Vec<AnthropicMessage>,
    stream: bool,
    #[serde(skip_serializing_if = "Option::is_none")]
    system: Option<Vec<AnthropicSystemBlock>>,
    #[serde(skip_serializing_if = "Vec::is_empty")]
    tools: Vec<AnthropicTool>,
    #[serde(skip_serializing_if = "Option::is_none")]
    tool_choice: Option<AnthropicToolChoice>,
    #[serde(skip_serializing_if = "Option::is_none")]
    output_config: Option<AnthropicOutputConfig>,
    #[serde(skip_serializing_if = "Option::is_none")]
    metadata: Option<AnthropicRequestMetadata>,
}

#[derive(Debug, Serialize)]
struct AnthropicSystemBlock {
    #[serde(rename = "type")]
    block_type: String,
    text: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    cache_control: Option<CacheControl>,
}

#[derive(Debug, Serialize)]
struct AnthropicMessage {
    role: AnthropicRole,
    content: Vec<AnthropicContentBlock>,
}

#[derive(Debug, Serialize)]
#[serde(rename_all = "snake_case")]
enum AnthropicRole {
    User,
    Assistant,
}

#[derive(Debug, Serialize)]
#[serde(tag = "type", rename_all = "snake_case")]
enum AnthropicContentBlock {
    Text {
        text: String,
        #[serde(skip_serializing_if = "Option::is_none")]
        cache_control: Option<CacheControl>,
    },
    Image {
        source: AnthropicImageSource,
        #[serde(skip_serializing_if = "Option::is_none")]
        cache_control: Option<CacheControl>,
    },
    ToolUse {
        id: String,
        name: String,
        input: Value,
        #[serde(skip_serializing_if = "Option::is_none")]
        cache_control: Option<CacheControl>,
    },
    ToolResult {
        tool_use_id: String,
        content: Value,
        #[serde(skip_serializing_if = "Option::is_none")]
        is_error: Option<bool>,
        #[serde(skip_serializing_if = "Option::is_none")]
        cache_control: Option<CacheControl>,
    },
    Thinking {
        thinking: String,
        #[serde(skip_serializing_if = "Option::is_none")]
        signature: Option<String>,
    },
    RedactedThinking {
        data: String,
    },
}

#[derive(Debug, Serialize)]
#[serde(tag = "type", rename_all = "snake_case")]
enum AnthropicImageSource {
    Url { url: String },
    Base64 { media_type: String, data: String },
}

#[derive(Debug, Serialize)]
struct AnthropicTool {
    name: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    description: Option<String>,
    input_schema: Value,
    #[serde(skip_serializing_if = "Option::is_none")]
    cache_control: Option<CacheControl>,
}

#[derive(Clone, Debug, Serialize, PartialEq, Eq)]
struct CacheControl {
    #[serde(rename = "type")]
    cache_type: CacheType,
}

#[derive(Clone, Debug, Serialize, PartialEq, Eq)]
#[serde(rename_all = "snake_case")]
enum CacheType {
    Ephemeral,
}

#[derive(Debug, Serialize)]
#[serde(tag = "type", rename_all = "snake_case")]
enum AnthropicToolChoice {
    Auto,
    Any,
    Tool { name: String },
}

/// Controls Anthropic reasoning strength through `output_config.effort`.
#[derive(Debug, Serialize)]
struct AnthropicOutputConfig {
    effort: &'static str,
}

#[derive(Debug, Deserialize)]
#[serde(tag = "type", rename_all = "snake_case")]
enum ResponsesTool {
    Function(ResponsesFunctionTool),
    Namespace(ResponsesNamespaceTool),
    Custom(ResponsesCustomTool),
    ToolSearch(ResponsesToolSearchTool),
    #[serde(other)]
    Unknown,
}

#[derive(Debug, Deserialize)]
struct ResponsesToolSearchTool {
    description: Option<String>,
    parameters: Option<Value>,
}

#[derive(Debug, Deserialize)]
struct ResponsesCustomTool {
    name: String,
    description: Option<String>,
}

#[derive(Debug, Deserialize)]
struct ResponsesFunctionTool {
    name: String,
    description: Option<String>,
    parameters: Option<Value>,
}

#[derive(Debug, Deserialize)]
struct ResponsesNamespaceTool {
    name: String,
    tools: Vec<ResponsesNamespaceToolItem>,
}

#[derive(Debug, Deserialize)]
#[serde(tag = "type", rename_all = "snake_case")]
enum ResponsesNamespaceToolItem {
    Function(ResponsesFunctionTool),
    Custom(ResponsesCustomTool),
    #[serde(other)]
    Unknown,
}

impl<T: HttpTransport> AnthropicClient<T> {
    pub fn new(transport: T, provider: Provider, auth: SharedAuthProvider) -> Self {
        Self {
            session: EndpointSession::new(transport, provider, auth),
            sse_telemetry: None,
        }
    }

    pub fn with_telemetry(
        self,
        request: Option<Arc<dyn RequestTelemetry>>,
        sse: Option<Arc<dyn SseTelemetry>>,
    ) -> Self {
        Self {
            session: self.session.with_request_telemetry(request),
            sse_telemetry: sse,
        }
    }

    #[instrument(
        name = "anthropic.stream_request",
        level = "info",
        skip_all,
        fields(
            transport = "anthropic_http",
            http.method = "POST",
            api.path = "messages"
        )
    )]
    pub async fn stream_request(
        &self,
        request: ResponsesApiRequest,
        options: AnthropicOptions,
    ) -> Result<ResponseStream, ApiError> {
        let AnthropicOptions {
            session_id,
            thread_id,
            session_source,
            extra_headers,
            compression,
            turn_state,
            max_output_tokens,
        } = options;

        let mut request_body = anthropic_body_from_responses_request(
            request,
            session_id.as_deref(),
            max_output_tokens,
        )?;
        merge_extra_body(&mut request_body.body, &self.session.provider().extra_body)?;
        merge_extra_body(&mut request_body.body, &request_body.extra_body)?;

        let mut headers = extra_headers;
        if !headers.contains_key("anthropic-version") {
            headers.insert(
                "anthropic-version",
                HeaderValue::from_static(DEFAULT_ANTHROPIC_VERSION),
            );
        }
        if let Some(ref thread_id) = thread_id {
            insert_header(&mut headers, "x-client-request-id", thread_id);
        }
        headers.extend(build_session_headers(session_id, thread_id));
        if let Some(subagent) = subagent_header(&session_source) {
            insert_header(&mut headers, "x-openai-subagent", &subagent);
        }

        self.stream(
            request_body.body,
            headers,
            compression,
            turn_state,
            request_body.tool_names,
        )
        .await
    }

    fn path() -> &'static str {
        "messages"
    }

    #[instrument(
        name = "anthropic.stream",
        level = "info",
        skip_all,
        fields(
            transport = "anthropic_http",
            http.method = "POST",
            api.path = "messages",
            turn.has_state = turn_state.is_some()
        )
    )]
    async fn stream(
        &self,
        body: Value,
        extra_headers: HeaderMap,
        compression: Compression,
        turn_state: Option<Arc<OnceLock<String>>>,
        tool_names: AnthropicToolNameMap,
    ) -> Result<ResponseStream, ApiError> {
        let request_compression = match compression {
            Compression::None => RequestCompression::None,
            Compression::Zstd => RequestCompression::Zstd,
        };

        let body = EncodedJsonBody::encode(&body)
            .map_err(|e| ApiError::Stream(format!("failed to encode anthropic request: {e}")))?;
        let stream_response = self
            .session
            .stream_encoded_json_with(
                Method::POST,
                Self::path(),
                extra_headers,
                Some(body),
                |req| {
                    req.headers.insert(
                        http::header::ACCEPT,
                        HeaderValue::from_static("text/event-stream"),
                    );
                    req.compression = request_compression;
                },
            )
            .await?;

        Ok(spawn_anthropic_response_stream(
            stream_response,
            self.session.provider().stream_idle_timeout,
            self.sse_telemetry.clone(),
            turn_state,
            tool_names,
        ))
    }
}

/// Merges one `extra_body` layer with the shared cross-wire semantics
/// ([`crate::extra_body`]), guarding the one key this wire cannot let go: `stream`
/// must stay `true` for SSE streaming, so any other value — including `null` — is
/// rejected before anything is merged.
pub(crate) fn merge_extra_body(
    body: &mut Value,
    extra_body: &std::collections::HashMap<String, Value>,
) -> Result<(), ApiError> {
    if extra_body.is_empty() {
        return Ok(());
    }
    if !body.is_object() {
        return Err(ApiError::Stream(
            "Anthropic request body must be a JSON object to merge extra_body".to_string(),
        ));
    }
    if let Some(stream) = extra_body.get("stream")
        && stream != &Value::Bool(true)
    {
        return Err(ApiError::Stream(
            "extra_body.stream must remain true for Anthropic streaming".to_string(),
        ));
    }
    crate::extra_body::merge_extra_body(body, extra_body);
    if let Some(body) = body.as_object_mut() {
        body.insert("stream".to_string(), Value::Bool(true));
    }
    Ok(())
}

fn anthropic_body_from_responses_request(
    request: ResponsesApiRequest,
    session_id: Option<&str>,
    max_output_tokens: Option<u32>,
) -> Result<AnthropicRequestBody, ApiError> {
    let mut tool_names = AnthropicToolNameMap::new();
    let tools = anthropic_tools_from_responses_tools(
        request
            .tools
            .as_ref()
            .map(|t| serde_json::from_str(t.as_raw_value().get()).unwrap_or_default())
            .unwrap_or_default(),
        &mut tool_names,
    )?;
    let has_tools = !tools.is_empty();
    let (system, messages) = anthropic_messages_from_items(request.input)?;
    validate_tool_use_results(&messages)?;
    let extra_body = request.extra_body;
    let metadata = session_id
        .map(|sid| {
            let inner = serde_json::to_string(&AnthropicMetadata {
                device_id: process_device_id().to_string(),
                account_uuid: String::new(),
                session_id: sid.to_string(),
            })
            .map_err(|err| ApiError::Stream(format!("failed to encode metadata: {err}")))?;
            Ok::<_, ApiError>(AnthropicRequestMetadata { user_id: inner })
        })
        .transpose()?;
    let mut request = AnthropicMessagesRequest {
        model: request.model,
        max_tokens: max_output_tokens.unwrap_or(DEFAULT_MAX_TOKENS),
        messages,
        stream: true,
        system,
        tools,
        tool_choice: has_tools
            .then(|| anthropic_tool_choice(&request.tool_choice))
            .flatten(),
        output_config: anthropic_output_config(request.reasoning.as_ref()),
        metadata,
    };
    apply_cache_breakpoints(&mut request);
    let body = serde_json::to_value(request)
        .map_err(|err| ApiError::Stream(format!("failed to encode Anthropic request: {err}")))?;
    Ok(AnthropicRequestBody {
        body,
        tool_names,
        extra_body,
    })
}

/// Maps Codex reasoning effort to Anthropic's `output_config.effort`.
///
/// Thinking itself is left to the model or compatible provider default. The legacy manual
/// `thinking: { type: "enabled", budget_tokens }` shape is rejected by newer Anthropic models
/// and unsupported by some compatible providers. Providers that need an explicit thinking block
/// can still set one through `extra_body`.
fn anthropic_output_config(reasoning: Option<&Reasoning>) -> Option<AnthropicOutputConfig> {
    let effort = match reasoning.and_then(|reasoning| reasoning.effort.as_ref())? {
        ReasoningEffort::None => return None,
        ReasoningEffort::Minimal | ReasoningEffort::Low => "low",
        ReasoningEffort::Medium => "medium",
        ReasoningEffort::High => "high",
        ReasoningEffort::XHigh => "xhigh",
        ReasoningEffort::Max | ReasoningEffort::Ultra | ReasoningEffort::Persistent => "max",
        ReasoningEffort::Custom(_) => return None,
    };
    Some(AnthropicOutputConfig { effort })
}

fn anthropic_tool_choice(tool_choice: &str) -> Option<AnthropicToolChoice> {
    match tool_choice {
        "required" => Some(AnthropicToolChoice::Any),
        "auto" => Some(AnthropicToolChoice::Auto),
        "none" => None,
        name => Some(AnthropicToolChoice::Tool {
            name: name.to_string(),
        }),
    }
}

fn anthropic_messages_from_items(
    items: Vec<ResponseItem>,
) -> Result<(Option<Vec<AnthropicSystemBlock>>, Vec<AnthropicMessage>), ApiError> {
    let mut system: Vec<AnthropicSystemBlock> = Vec::new();

    let mut messages = Vec::new();
    let mut pending_assistant_content = Vec::new();
    let mut pending_tool_results = Vec::new();
    let mut invalid_tool_calls: Vec<InvalidToolArgumentsError> = Vec::new();
    let mut invalid_tool_call_ids = HashSet::new();
    let mut unmatched_tool_calls: HashSet<String> = HashSet::new();

    for item in items {
        match item {
            ResponseItem::Message { role, content, .. } => match role.as_str() {
                "system" | "developer" => {
                    flush_message_boundary(
                        &mut messages,
                        &mut pending_assistant_content,
                        &mut pending_tool_results,
                        &mut invalid_tool_calls,
                        &mut unmatched_tool_calls,
                    );
                    let text = anthropic_content_from_items(content).into_text();
                    if !text.is_empty() {
                        system.push(AnthropicSystemBlock {
                            block_type: "text".to_string(),
                            text,
                            cache_control: None,
                        });
                    }
                }
                "assistant" => {
                    if !invalid_tool_calls.is_empty() {
                        flush_pending_assistant_content(
                            &mut messages,
                            &mut pending_assistant_content,
                            &mut unmatched_tool_calls,
                        );
                    }
                    drain_invalid_tool_results(
                        &mut pending_tool_results,
                        &mut invalid_tool_calls,
                        &mut unmatched_tool_calls,
                    );
                    flush_pending_tool_results(&mut messages, &mut pending_tool_results);
                    let text = anthropic_content_from_items(content).into_text();
                    if !text.is_empty() {
                        pending_assistant_content.push(AnthropicContentBlock::Text {
                            text,
                            cache_control: None,
                        });
                    }
                }
                _ => {
                    flush_message_boundary(
                        &mut messages,
                        &mut pending_assistant_content,
                        &mut pending_tool_results,
                        &mut invalid_tool_calls,
                        &mut unmatched_tool_calls,
                    );
                    let blocks = anthropic_content_from_items(content).blocks;
                    if !blocks.is_empty() {
                        messages.push(AnthropicMessage {
                            role: AnthropicRole::User,
                            content: blocks,
                        });
                    }
                }
            },
            ResponseItem::FunctionCall {
                name,
                namespace,
                arguments,
                call_id,
                ..
            } => {
                flush_pending_tool_results(&mut messages, &mut pending_tool_results);
                let (input, invalid_error) = match parse_anthropic_tool_arguments(&arguments) {
                    Ok(input) => (input, None),
                    Err(message) => {
                        let error = InvalidToolArgumentsError {
                            tool_name: name.clone(),
                            namespace: namespace.clone(),
                            call_id: call_id.clone(),
                            argument_bytes: arguments.len(),
                            message,
                        };
                        invalid_tool_call_ids.insert(call_id.clone());
                        (Value::Object(Default::default()), Some(error))
                    }
                };
                if let Some(error) = invalid_error {
                    invalid_tool_calls.push(error);
                }
                pending_assistant_content.push(AnthropicContentBlock::ToolUse {
                    id: call_id,
                    name: anthropic_tool_name(namespace.as_deref(), &name),
                    input,
                    cache_control: None,
                });
            }
            ResponseItem::CustomToolCall {
                call_id,
                name,
                namespace,
                input,
                ..
            } => {
                flush_pending_tool_results(&mut messages, &mut pending_tool_results);
                pending_assistant_content.push(AnthropicContentBlock::ToolUse {
                    id: call_id,
                    name: anthropic_tool_name(namespace.as_deref(), &name),
                    input: serde_json::json!({ "input": input }),
                    cache_control: None,
                });
            }
            ResponseItem::LocalShellCall {
                call_id: Some(call_id),
                action,
                ..
            } => {
                flush_pending_tool_results(&mut messages, &mut pending_tool_results);
                let input = match serde_json::to_value(&action) {
                    Ok(value) if value.is_object() => value,
                    _ => Value::Object(Default::default()),
                };
                pending_assistant_content.push(AnthropicContentBlock::ToolUse {
                    id: call_id,
                    name: "shell".to_string(),
                    input,
                    cache_control: None,
                });
            }
            ResponseItem::ToolSearchCall {
                call_id: Some(call_id),
                execution,
                arguments,
                ..
            } if execution == "client" => {
                flush_pending_tool_results(&mut messages, &mut pending_tool_results);
                let input = if arguments.is_object() {
                    arguments
                } else {
                    serde_json::json!({ "arguments": arguments })
                };
                pending_assistant_content.push(AnthropicContentBlock::ToolUse {
                    id: call_id,
                    name: "tool_search".to_string(),
                    input,
                    cache_control: None,
                });
            }
            ResponseItem::ToolSearchOutput {
                call_id: Some(call_id),
                execution,
                tools,
                ..
            } if execution == "client" => {
                flush_pending_assistant_content(
                    &mut messages,
                    &mut pending_assistant_content,
                    &mut unmatched_tool_calls,
                );
                drain_invalid_tool_results(
                    &mut pending_tool_results,
                    &mut invalid_tool_calls,
                    &mut unmatched_tool_calls,
                );
                unmatched_tool_calls.remove(&call_id);
                pending_tool_results.push(AnthropicContentBlock::ToolResult {
                    tool_use_id: call_id,
                    content: Value::String(
                        serde_json::to_string(&tools).unwrap_or_else(|_| "[]".to_string()),
                    ),
                    is_error: None,
                    cache_control: None,
                });
            }
            ResponseItem::ToolSearchCall { .. } | ResponseItem::ToolSearchOutput { .. } => {}
            ResponseItem::Reasoning {
                content,
                encrypted_content,
                ..
            } => {
                // Once the first sibling tool_result has sealed the assistant tool_use message,
                // later reasoning cannot join it. Flushing pending_tool_results here would split
                // the remaining sibling tool_results from their tool_use message, so drop it.
                if !unmatched_tool_calls.is_empty() && pending_assistant_content.is_empty() {
                    continue;
                }
                if !invalid_tool_calls.is_empty() {
                    flush_pending_assistant_content(
                        &mut messages,
                        &mut pending_assistant_content,
                        &mut unmatched_tool_calls,
                    );
                }
                drain_invalid_tool_results(
                    &mut pending_tool_results,
                    &mut invalid_tool_calls,
                    &mut unmatched_tool_calls,
                );
                flush_pending_tool_results(&mut messages, &mut pending_tool_results);
                let thinking = reasoning_content_to_text(&content);
                if let Some(data) = encrypted_content.as_ref()
                    && content.is_none()
                {
                    pending_assistant_content
                        .push(AnthropicContentBlock::RedactedThinking { data: data.clone() });
                } else if !thinking.is_empty() || encrypted_content.is_some() {
                    pending_assistant_content.push(AnthropicContentBlock::Thinking {
                        thinking,
                        signature: encrypted_content,
                    });
                }
            }
            ResponseItem::FunctionCallOutput {
                call_id: None,
                name,
                output,
                ..
            } => {
                flush_message_boundary(
                    &mut messages,
                    &mut pending_assistant_content,
                    &mut pending_tool_results,
                    &mut invalid_tool_calls,
                    &mut unmatched_tool_calls,
                );
                messages.push(AnthropicMessage {
                    role: AnthropicRole::User,
                    content: standalone_function_output_to_anthropic_content(name, output.body),
                });
            }
            ResponseItem::FunctionCallOutput {
                call_id: Some(call_id),
                output,
                internal_chat_message_metadata_passthrough: _,
                ..
            }
            | ResponseItem::CustomToolCallOutput {
                call_id, output, ..
            } => {
                flush_pending_assistant_content(
                    &mut messages,
                    &mut pending_assistant_content,
                    &mut unmatched_tool_calls,
                );
                let output_is_for_invalid_call = invalid_tool_call_ids.contains(&call_id);
                drain_invalid_tool_results(
                    &mut pending_tool_results,
                    &mut invalid_tool_calls,
                    &mut unmatched_tool_calls,
                );
                unmatched_tool_calls.remove(&call_id);
                if output_is_for_invalid_call {
                    continue;
                }
                pending_tool_results.push(AnthropicContentBlock::ToolResult {
                    tool_use_id: call_id,
                    content: function_output_to_anthropic_content(output.body),
                    is_error: (output.success == Some(false)).then_some(true),
                    cache_control: None,
                });
            }
            ResponseItem::Compaction {
                encrypted_content,
                internal_chat_message_metadata_passthrough: _,
                ..
            }
            | ResponseItem::ContextCompaction {
                encrypted_content: Some(encrypted_content),
                internal_chat_message_metadata_passthrough: _,
                ..
            } => {
                flush_message_boundary(
                    &mut messages,
                    &mut pending_assistant_content,
                    &mut pending_tool_results,
                    &mut invalid_tool_calls,
                    &mut unmatched_tool_calls,
                );
                system.push(AnthropicSystemBlock {
                    block_type: "text".to_string(),
                    text: encrypted_content,
                    cache_control: None,
                });
            }
            _ => {
                flush_message_boundary(
                    &mut messages,
                    &mut pending_assistant_content,
                    &mut pending_tool_results,
                    &mut invalid_tool_calls,
                    &mut unmatched_tool_calls,
                );
            }
        }
    }

    flush_message_boundary(
        &mut messages,
        &mut pending_assistant_content,
        &mut pending_tool_results,
        &mut invalid_tool_calls,
        &mut unmatched_tool_calls,
    );
    Ok(((!system.is_empty()).then_some(system), messages))
}

struct AnthropicContent {
    blocks: Vec<AnthropicContentBlock>,
}

impl AnthropicContent {
    fn into_text(self) -> String {
        self.blocks
            .into_iter()
            .filter_map(|block| match block {
                AnthropicContentBlock::Text { text, .. } => Some(text),
                AnthropicContentBlock::Image { .. }
                | AnthropicContentBlock::ToolUse { .. }
                | AnthropicContentBlock::ToolResult { .. }
                | AnthropicContentBlock::Thinking { .. }
                | AnthropicContentBlock::RedactedThinking { .. } => None,
            })
            .collect::<Vec<_>>()
            .join("\n")
    }
}

fn reasoning_content_to_text(content: &Option<Vec<ReasoningItemContent>>) -> String {
    content
        .clone()
        .unwrap_or_default()
        .into_iter()
        .map(|content| match content {
            ReasoningItemContent::ReasoningText { text } | ReasoningItemContent::Text { text } => {
                text
            }
        })
        .collect::<Vec<_>>()
        .join("")
}

fn anthropic_content_from_items(content: Vec<ContentItem>) -> AnthropicContent {
    let mut blocks = Vec::new();
    for item in content {
        match item {
            ContentItem::InputText { text } | ContentItem::OutputText { text, .. } => {
                blocks.push(AnthropicContentBlock::Text {
                    text,
                    cache_control: None,
                });
            }
            ContentItem::InputImage { image, detail } => {
                let _detail: Option<ImageDetail> = detail;
                // The Anthropic Messages API only accepts inline image sources.
                if let ImageReference::Inline { image_url } = image {
                    blocks.push(AnthropicContentBlock::Image {
                        source: anthropic_image_source(image_url),
                        cache_control: None,
                    });
                }
            }
            ContentItem::InputAudio { .. } => {}
        }
    }
    AnthropicContent { blocks }
}

fn flush_pending_assistant_content(
    messages: &mut Vec<AnthropicMessage>,
    pending_assistant_content: &mut Vec<AnthropicContentBlock>,
    unmatched_tool_calls: &mut HashSet<String>,
) {
    if pending_assistant_content.is_empty() {
        return;
    }
    let content = std::mem::take(pending_assistant_content);
    for block in &content {
        if let AnthropicContentBlock::ToolUse { id, .. } = block {
            unmatched_tool_calls.insert(id.clone());
        }
    }
    let (thinking, other): (Vec<_>, Vec<_>) = content.into_iter().partition(|block| {
        matches!(
            block,
            AnthropicContentBlock::Thinking { .. } | AnthropicContentBlock::RedactedThinking { .. }
        )
    });
    let mut sorted = thinking;
    sorted.extend(other);
    messages.push(AnthropicMessage {
        role: AnthropicRole::Assistant,
        content: sorted,
    });
}

fn flush_pending_tool_results(
    messages: &mut Vec<AnthropicMessage>,
    pending_tool_results: &mut Vec<AnthropicContentBlock>,
) {
    if pending_tool_results.is_empty() {
        return;
    }
    messages.push(AnthropicMessage {
        role: AnthropicRole::User,
        content: std::mem::take(pending_tool_results),
    });
}

fn flush_message_boundary(
    messages: &mut Vec<AnthropicMessage>,
    pending_assistant_content: &mut Vec<AnthropicContentBlock>,
    pending_tool_results: &mut Vec<AnthropicContentBlock>,
    invalid_tool_calls: &mut Vec<InvalidToolArgumentsError>,
    unmatched_tool_calls: &mut HashSet<String>,
) {
    flush_pending_assistant_content(messages, pending_assistant_content, unmatched_tool_calls);
    drain_invalid_tool_results(
        pending_tool_results,
        invalid_tool_calls,
        unmatched_tool_calls,
    );
    flush_pending_tool_results(messages, pending_tool_results);
}

/// Answers a rejected tool call without executing it so the model can correct its arguments.
fn drain_invalid_tool_results(
    pending_tool_results: &mut Vec<AnthropicContentBlock>,
    invalid_tool_calls: &mut Vec<InvalidToolArgumentsError>,
    unmatched_tool_calls: &mut HashSet<String>,
) {
    for error in std::mem::take(invalid_tool_calls) {
        unmatched_tool_calls.remove(&error.call_id);
        pending_tool_results.push(AnthropicContentBlock::ToolResult {
            tool_use_id: error.call_id.clone(),
            content: Value::String(error.feedback_message()),
            is_error: Some(true),
            cache_control: None,
        });
    }
}

/// Enforces the Messages API pairing rule before the request leaves the process.
///
/// Anthropic rejects a `tool_use` whose `tool_result` is missing from the user message that
/// immediately follows, and a `tool_result` that names an unknown `tool_use`. Catching both
/// locally turns a remote 400 into an actionable local error and guarantees the converter
/// never emits `assistant(tool_use) -> user(text) -> user(tool_result)`.
fn validate_tool_use_results(messages: &[AnthropicMessage]) -> Result<(), ApiError> {
    let mut tool_use_ids: HashSet<&str> = HashSet::new();
    let mut expected_results: Vec<String> = Vec::new();
    for (index, message) in messages.iter().enumerate() {
        match message.role {
            AnthropicRole::Assistant => {
                if !expected_results.is_empty() {
                    return Err(invalid_anthropic_tool_history(format!(
                        "tool_use blocks at message index {index} are not immediately followed by their tool_result"
                    )));
                }
                for block in &message.content {
                    let AnthropicContentBlock::ToolUse { id, .. } = block else {
                        continue;
                    };
                    if !tool_use_ids.insert(id.as_str()) {
                        return Err(invalid_anthropic_tool_history(format!(
                            "duplicate tool_use id '{id}' at message index {index}"
                        )));
                    }
                    expected_results.push(id.clone());
                }
            }
            AnthropicRole::User => {
                for block in &message.content {
                    let AnthropicContentBlock::ToolResult { tool_use_id, .. } = block else {
                        continue;
                    };
                    if !tool_use_ids.contains(tool_use_id.as_str()) {
                        return Err(invalid_anthropic_tool_history(format!(
                            "tool_result '{tool_use_id}' at message index {index} references an unknown tool_use"
                        )));
                    }
                    if !expected_results.iter().any(|id| id == tool_use_id) {
                        return Err(invalid_anthropic_tool_history(format!(
                            "tool_result '{tool_use_id}' at message index {index} is not in the user message immediately following its tool_use"
                        )));
                    }
                }
                // This user message is the direct successor of the tool_use turn; every
                // paired tool_use must be answered here.
                if let Some(missing) = expected_results
                    .iter()
                    .find(|id| {
                        !message.content.iter().any(|block| {
                            matches!(block, AnthropicContentBlock::ToolResult { tool_use_id, .. } if tool_use_id == *id)
                        })
                    })
                {
                    return Err(invalid_anthropic_tool_history(format!(
                        "tool_use '{missing}' at message index {index} has no immediately following tool_result"
                    )));
                }
                expected_results.clear();
            }
        }
    }
    if let Some(open) = expected_results.first() {
        return Err(invalid_anthropic_tool_history(format!(
            "tool_use '{open}' has no following tool_result"
        )));
    }
    Ok(())
}

fn invalid_anthropic_tool_history(message: String) -> ApiError {
    ApiError::InvalidRequest {
        message: format!("invalid anthropic tool history: {message}"),
    }
}

/// Parses the JSON object persisted on a `FunctionCall` for replay as `tool_use.input`.
///
/// Anthropic requires `tool_use.input` to be an object. Empty arguments are treated as `{}`
/// because some historical function calls represent a no-argument invocation that way.
pub(crate) fn parse_anthropic_tool_arguments(arguments: &str) -> Result<Value, String> {
    let arguments = if arguments.is_empty() {
        "{}"
    } else {
        arguments
    };
    let value = serde_json::from_str::<Value>(arguments)
        .map_err(|error| format!("invalid JSON arguments: {error}"))?;
    if !value.is_object() {
        return Err(format!(
            "arguments must be a JSON object, got {}",
            json_value_kind(&value)
        ));
    }
    Ok(value)
}

fn json_value_kind(value: &Value) -> &'static str {
    match value {
        Value::Null => "null",
        Value::Bool(_) => "a boolean",
        Value::Number(_) => "a number",
        Value::String(_) => "a string",
        Value::Array(_) => "an array",
        Value::Object(_) => "an object",
    }
}

fn function_output_to_anthropic_content(output: FunctionCallOutputBody) -> Value {
    match output {
        FunctionCallOutputBody::Text(text) => Value::String(text),
        FunctionCallOutputBody::ContentItems(items) => Value::Array(
            items
                .into_iter()
                .filter_map(|item| match item {
                    FunctionCallOutputContentItem::InputText { text } => {
                        Some(AnthropicContentBlock::Text {
                            text,
                            cache_control: None,
                        })
                    }
                    FunctionCallOutputContentItem::InputImage { image, detail: _ } => match image {
                        ImageReference::Inline { image_url } => {
                            Some(AnthropicContentBlock::Image {
                                source: anthropic_image_source(image_url),
                                cache_control: None,
                            })
                        }
                        // The Anthropic Messages API only accepts inline image sources.
                        ImageReference::File { .. } => None,
                    },
                    FunctionCallOutputContentItem::InputAudio { .. }
                    | FunctionCallOutputContentItem::EncryptedContent { .. } => None,
                })
                .filter_map(|block| serde_json::to_value(block).ok())
                .collect(),
        ),
    }
}

fn push_anthropic_text_block(blocks: &mut Vec<AnthropicContentBlock>, text: String) {
    if let Some(AnthropicContentBlock::Text {
        text: current,
        cache_control: _,
    }) = blocks.last_mut()
    {
        if !current.is_empty() {
            current.push('\n');
        }
        current.push_str(&text);
    } else {
        blocks.push(AnthropicContentBlock::Text {
            text,
            cache_control: None,
        });
    }
}

fn standalone_function_output_to_anthropic_content(
    name: Option<String>,
    output: FunctionCallOutputBody,
) -> Vec<AnthropicContentBlock> {
    let name = name
        .as_deref()
        .filter(|name| !name.is_empty())
        .unwrap_or("untrusted_content");
    let items = match output {
        FunctionCallOutputBody::Text(content) => {
            return vec![AnthropicContentBlock::Text {
                text: format!("<external_{name}>\n{content}\n</external_{name}>"),
                cache_control: None,
            }];
        }
        FunctionCallOutputBody::ContentItems(items) => items,
    };

    let mut blocks = Vec::new();
    push_anthropic_text_block(&mut blocks, format!("<external_{name}>"));
    for item in items {
        match item {
            FunctionCallOutputContentItem::InputText { text } => {
                push_anthropic_text_block(&mut blocks, text);
            }
            FunctionCallOutputContentItem::InputImage { image, detail: _ } => {
                if let ImageReference::Inline { image_url } = image {
                    blocks.push(AnthropicContentBlock::Image {
                        source: anthropic_image_source(image_url),
                        cache_control: None,
                    });
                } else {
                    warn!(
                        context_name = name,
                        "dropping unsupported file image in standalone context output"
                    );
                }
            }
            FunctionCallOutputContentItem::InputAudio { .. } => warn!(
                context_name = name,
                "dropping unsupported audio in standalone context output"
            ),
            FunctionCallOutputContentItem::EncryptedContent { .. } => warn!(
                context_name = name,
                "dropping encrypted content in standalone context output"
            ),
        }
    }
    push_anthropic_text_block(&mut blocks, format!("</external_{name}>"));
    blocks
}

fn anthropic_image_source(image_url: impl AsRef<str>) -> AnthropicImageSource {
    let image_url = image_url.as_ref();
    if let Some(rest) = image_url.strip_prefix("data:")
        && let Some((media_type, data)) = rest.split_once(";base64,")
    {
        return AnthropicImageSource::Base64 {
            media_type: media_type.to_string(),
            data: data.to_string(),
        };
    }
    AnthropicImageSource::Url {
        url: image_url.to_string(),
    }
}

fn anthropic_tools_from_responses_tools(
    tools: Vec<Value>,
    tool_names: &mut AnthropicToolNameMap,
) -> Result<Vec<AnthropicTool>, ApiError> {
    let mut converted = Vec::new();
    for tool in tools {
        match serde_json::from_value::<ResponsesTool>(tool) {
            Ok(ResponsesTool::Function(tool)) => {
                converted.push(anthropic_function_tool(tool, None, tool_names)?);
            }
            Ok(ResponsesTool::Namespace(namespace)) => {
                for tool in namespace.tools {
                    match tool {
                        ResponsesNamespaceToolItem::Function(tool) => {
                            converted.push(anthropic_function_tool(
                                tool,
                                Some(&namespace.name),
                                tool_names,
                            )?);
                        }
                        ResponsesNamespaceToolItem::Custom(tool) => {
                            converted.push(anthropic_custom_tool(
                                tool,
                                Some(&namespace.name),
                                tool_names,
                            )?);
                        }
                        ResponsesNamespaceToolItem::Unknown => {}
                    }
                }
            }
            Ok(ResponsesTool::Custom(tool)) => {
                converted.push(anthropic_custom_tool(tool, None, tool_names)?);
            }
            Ok(ResponsesTool::ToolSearch(tool)) => {
                converted.push(anthropic_function_tool(
                    ResponsesFunctionTool {
                        name: "tool_search".to_string(),
                        description: tool.description,
                        parameters: tool.parameters.or_else(|| {
                            Some(serde_json::json!({"type": "object", "properties": {}}))
                        }),
                    },
                    None,
                    tool_names,
                )?);
            }
            Ok(ResponsesTool::Unknown) => {}
            Err(err) => {
                return Err(ApiError::Stream(format!(
                    "invalid Anthropic tool object: {err}"
                )));
            }
        }
    }
    Ok(converted)
}

fn anthropic_function_tool(
    tool: ResponsesFunctionTool,
    namespace: Option<&str>,
    tool_names: &mut AnthropicToolNameMap,
) -> Result<AnthropicTool, ApiError> {
    let anthropic_name = anthropic_tool_name(namespace, &tool.name);
    insert_tool_name_mapping(
        tool_names,
        anthropic_name.clone(),
        AnthropicToolName {
            namespace: namespace.map(str::to_string),
            name: tool.name,
            custom: false,
        },
    )?;
    Ok(AnthropicTool {
        name: anthropic_name,
        description: tool.description,
        input_schema: tool
            .parameters
            .unwrap_or_else(|| serde_json::json!({"type": "object"})),
        cache_control: None,
    })
}

fn anthropic_custom_tool(
    tool: ResponsesCustomTool,
    namespace: Option<&str>,
    tool_names: &mut AnthropicToolNameMap,
) -> Result<AnthropicTool, ApiError> {
    let anthropic_name = anthropic_tool_name(namespace, &tool.name);
    let input_description = custom_tool_input_description(&tool.name);
    insert_tool_name_mapping(
        tool_names,
        anthropic_name.clone(),
        AnthropicToolName {
            namespace: namespace.map(str::to_string),
            name: tool.name,
            custom: true,
        },
    )?;
    Ok(AnthropicTool {
        name: anthropic_name,
        description: tool.description,
        input_schema: serde_json::json!({
            "type": "object",
            "properties": {
                "input": {
                    "type": "string",
                    "description": input_description
                }
            },
            "required": ["input"],
            "additionalProperties": false
        }),
        cache_control: None,
    })
}

fn custom_tool_input_description(name: &str) -> &'static str {
    if name == "apply_patch" {
        "Raw apply_patch patch text. Do not wrap it in JSON. It must start with `*** Begin Patch`, use only `*** Add File:`, `*** Delete File:`, or `*** Update File:` hunks, and end with `*** End Patch`."
    } else {
        "Raw input for the custom tool."
    }
}

fn anthropic_tool_name(namespace: Option<&str>, name: &str) -> String {
    match namespace {
        Some(namespace) if namespace.ends_with('_') || name.starts_with('_') => {
            format!("{namespace}{name}")
        }
        Some(namespace) => format!("{namespace}_{name}"),
        None => name.to_string(),
    }
}

fn apply_cache_breakpoints(request: &mut AnthropicMessagesRequest) {
    let ephemeral = || CacheControl {
        cache_type: CacheType::Ephemeral,
    };

    // Breakpoint 1: system last block
    if let Some(ref mut system_blocks) = request.system
        && let Some(last) = system_blocks.last_mut()
    {
        last.cache_control = Some(ephemeral());
    }

    // Breakpoint 2: tools last
    if let Some(last_tool) = request.tools.last_mut() {
        last_tool.cache_control = Some(ephemeral());
    }

    // Breakpoints 3 & 4: second-to-last and latest user messages (using up to Anthropic's 4
    // breakpoints: system, tools, user[len-2], user[len-1]).
    let user_indices: Vec<usize> = request
        .messages
        .iter()
        .enumerate()
        .filter(|(_, m)| matches!(m.role, AnthropicRole::User))
        .map(|(i, _)| i)
        .collect();

    let targets: &[usize] = if user_indices.len() >= 2 {
        &user_indices[user_indices.len() - 2..]
    } else {
        &user_indices[..]
    };
    for &target_idx in targets {
        let msg = &mut request.messages[target_idx];
        if let Some(block) = msg.content.iter_mut().rev().find(|b| {
            !matches!(
                b,
                AnthropicContentBlock::Thinking { .. }
                    | AnthropicContentBlock::RedactedThinking { .. }
            )
        }) {
            set_cache_control_on_block(block, ephemeral());
        }
    }
}

fn set_cache_control_on_block(block: &mut AnthropicContentBlock, cc: CacheControl) {
    match block {
        AnthropicContentBlock::Text { cache_control, .. }
        | AnthropicContentBlock::Image { cache_control, .. }
        | AnthropicContentBlock::ToolUse { cache_control, .. }
        | AnthropicContentBlock::ToolResult { cache_control, .. } => {
            *cache_control = Some(cc);
        }
        AnthropicContentBlock::Thinking { .. } | AnthropicContentBlock::RedactedThinking { .. } => {
        }
    }
}

fn insert_tool_name_mapping(
    tool_names: &mut AnthropicToolNameMap,
    anthropic_name: String,
    tool_name: AnthropicToolName,
) -> Result<(), ApiError> {
    if let Some(existing) = tool_names.get(&anthropic_name)
        && existing != &tool_name
    {
        return Err(ApiError::Stream(format!(
            "duplicate Anthropic tool name after namespace encoding: {anthropic_name}"
        )));
    }
    tool_names.insert(anthropic_name, tool_name);
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::ResponsesApiTools;
    use crate::common::ResponsesApiRequest;
    use codex_protocol::models::FunctionCallOutputPayload;
    use pretty_assertions::assert_eq;
    use serde_json::json;
    use serde_json::value::RawValue;

    fn request(input: Vec<ResponseItem>, tools: Vec<Value>) -> ResponsesApiRequest {
        let mut input = input;
        input.insert(
            0,
            ResponseItem::Message {
                encrypted_content: None,
                status: None,
                id: None,
                role: "developer".to_string(),
                content: vec![ContentItem::InputText {
                    text: "system prompt".to_string(),
                }],
                phase: None,
                internal_chat_message_metadata_passthrough: None,
            },
        );
        ResponsesApiRequest {
            model: "claude-sonnet-4-5".to_string(),
            input,
            tools: Some(ResponsesApiTools::from(Arc::from(
                RawValue::from_string(serde_json::to_string(&tools).unwrap()).unwrap(),
            ))),
            tool_choice: "auto".to_string(),
            parallel_tool_calls: false,
            reasoning: None,
            store: false,
            stream: true,
            stream_options: None,
            include: Vec::new(),
            service_tier: None,
            prompt_cache_key: None,
            prompt_cache_options: None,
            text: None,
            client_metadata: None,
            access_programs: None,
            request_country: Default::default(),
            extra_body: HashMap::new(),
        }
    }

    fn body_from(request: ResponsesApiRequest) -> Value {
        anthropic_body_from_responses_request(request, None, None)
            .expect("Anthropic body should convert")
            .body
    }

    fn anthropic_body_error(input: Vec<ResponseItem>) -> String {
        match anthropic_body_from_responses_request(request(input, Vec::new()), None, None) {
            Ok(_) => panic!("Anthropic body should fail"),
            Err(ApiError::InvalidRequest { message }) => message,
            Err(err) => panic!("unexpected error: {err}"),
        }
    }

    fn function_call(name: &str, call_id: &str, arguments: &str) -> ResponseItem {
        ResponseItem::FunctionCall {
            encrypted_content: None,
            status: None,
            id: None,
            name: name.to_string(),
            namespace: None,
            arguments: arguments.to_string(),
            encrypted_function_args: None,
            call_id: call_id.to_string(),
            internal_chat_message_metadata_passthrough: None,
        }
    }

    fn standalone_function_call_output(name: &str, output: &str) -> ResponseItem {
        ResponseItem::FunctionCallOutput {
            call_id: None,
            name: Some(name.to_string()),
            namespace: Some("agent".to_string()),
            output: FunctionCallOutputPayload::from_text(output.to_string()),
            internal_chat_message_metadata_passthrough: None,
            id: None,
        }
    }

    fn standalone_multimodal_function_call_output(name: &str) -> ResponseItem {
        ResponseItem::FunctionCallOutput {
            call_id: None,
            name: Some(name.to_string()),
            namespace: Some("agent".to_string()),
            output: FunctionCallOutputPayload::from_content_items(vec![
                FunctionCallOutputContentItem::InputText {
                    text: "before".to_string(),
                },
                FunctionCallOutputContentItem::InputImage {
                    image: ImageReference::Inline {
                        image_url: Arc::from("data:image/png;base64,aGVsbG8="),
                    },
                    detail: Some(ImageDetail::Low),
                },
                FunctionCallOutputContentItem::InputText {
                    text: "after".to_string(),
                },
            ]),
            internal_chat_message_metadata_passthrough: None,
            id: None,
        }
    }

    fn function_call_output(call_id: &str, output: &str) -> ResponseItem {
        ResponseItem::FunctionCallOutput {
            call_id: Some(call_id.to_string()),
            name: None,
            namespace: None,
            output: FunctionCallOutputPayload::from_text(output.to_string()),
            internal_chat_message_metadata_passthrough: None,
            id: None,
        }
    }

    #[test]
    fn converts_text_messages_and_tool_results() {
        let body = body_from(request(
            vec![
                ResponseItem::Message {
                    encrypted_content: None,
                    status: None,
                    id: None,
                    role: "user".to_string(),
                    content: vec![ContentItem::InputText {
                        text: "hello".to_string(),
                    }],
                    phase: None,
                    internal_chat_message_metadata_passthrough: None,
                },
                ResponseItem::Reasoning {
                    id: None,
                    summary: Vec::new(),
                    content: Some(vec![ReasoningItemContent::ReasoningText {
                        text: "think".to_string(),
                    }]),
                    encrypted_content: Some("signature".to_string()),
                    internal_chat_message_metadata_passthrough: None,
                },
                ResponseItem::Message {
                    encrypted_content: None,
                    status: None,
                    id: None,
                    role: "assistant".to_string(),
                    content: vec![ContentItem::OutputText {
                        annotations: None,
                        logprobs: None,
                        text: "about to call a tool".to_string(),
                    }],
                    phase: None,
                    internal_chat_message_metadata_passthrough: None,
                },
                ResponseItem::FunctionCall {
                    encrypted_content: None,
                    status: None,
                    id: None,
                    name: "shell".to_string(),
                    namespace: None,
                    arguments: "{\"cmd\":\"ls\"}".to_string(),
                    encrypted_function_args: None,
                    call_id: "call-1".to_string(),
                    internal_chat_message_metadata_passthrough: None,
                },
                ResponseItem::FunctionCallOutput {
                    call_id: Some("call-1".to_string()),
                    name: None,
                    namespace: None,
                    output: FunctionCallOutputPayload::from_text("ok".to_string()),
                    internal_chat_message_metadata_passthrough: None,
                    id: None,
                },
            ],
            Vec::new(),
        ));

        assert_eq!(
            body["system"],
            json!([{"type": "text", "text": "system prompt", "cache_control": {"type": "ephemeral"}}])
        );
        assert_eq!(body["stream"], true);
        assert_eq!(body["max_tokens"], DEFAULT_MAX_TOKENS);
        assert_eq!(
            body["messages"],
            json!([
                {"role": "user", "content": [{"type": "text", "text": "hello", "cache_control": {"type": "ephemeral"}}]},
                {
                    "role": "assistant",
                    "content": [
                        {
                            "type": "thinking",
                            "thinking": "think",
                            "signature": "signature"
                        },
                        {
                            "type": "text",
                            "text": "about to call a tool"
                        },
                        {
                            "type": "tool_use",
                            "id": "call-1",
                            "name": "shell",
                            "input": {"cmd": "ls"}
                        }
                    ]
                },
                {
                    "role": "user",
                    "content": [{
                        "type": "tool_result",
                        "tool_use_id": "call-1",
                        "content": "ok",
                        "cache_control": {"type": "ephemeral"}
                    }]
                },
            ])
        );
    }

    #[test]
    fn preserves_standalone_function_call_output_as_user_message() {
        let body = body_from(request(
            vec![standalone_function_call_output(
                "workflow_child_3_task_part_0001_of_0001",
                "Analyze the assigned batch.",
            )],
            Vec::new(),
        ));

        assert_eq!(
            body["messages"],
            json!([
                {
                    "role": "user",
                    "content": [{
                        "type": "text",
                        "text": "<external_workflow_child_3_task_part_0001_of_0001>\nAnalyze the assigned batch.\n</external_workflow_child_3_task_part_0001_of_0001>",
                        "cache_control": {"type": "ephemeral"}
                    }]
                },
            ])
        );
    }

    #[test]
    fn preserves_standalone_context_item_order() {
        let body = body_from(request(
            vec![standalone_multimodal_function_call_output("context")],
            Vec::new(),
        ));

        assert_eq!(
            body["messages"],
            json!([
                {
                    "role": "user",
                    "content": [
                        {"type": "text", "text": "<external_context>\nbefore"},
                        {
                            "type": "image",
                            "source": {
                                "type": "base64",
                                "media_type": "image/png",
                                "data": "aGVsbG8="
                            }
                        },
                        {
                            "type": "text",
                            "text": "after\n</external_context>",
                            "cache_control": {"type": "ephemeral"}
                        }
                    ]
                },
            ])
        );
    }

    #[test]
    fn preserves_object_function_call_arguments() {
        let body = body_from(request(
            vec![
                function_call("shell", "call-1", "{\"cmd\":\"ls\"}"),
                function_call_output("call-1", "ok"),
            ],
            Vec::new(),
        ));

        assert_eq!(
            body["messages"][0]["content"][0]["input"],
            json!({"cmd": "ls"})
        );
    }

    #[test]
    fn defaults_empty_function_call_arguments_to_object() {
        let body = body_from(request(
            vec![
                function_call("shell", "call-1", ""),
                function_call_output("call-1", "ok"),
            ],
            Vec::new(),
        ));

        assert_eq!(body["messages"][0]["content"][0]["input"], json!({}));
    }

    #[test]
    fn repairs_truncated_function_call_arguments_with_failed_tool_result() {
        let body = body_from(request(
            vec![function_call(
                "shell",
                "call-1",
                "{\"cmd\":\"ls\",\"items\":[",
            )],
            Vec::new(),
        ));

        assert_eq!(
            body["messages"][0]["content"][0],
            json!({
                "type": "tool_use",
                "id": "call-1",
                "name": "shell",
                "input": {}
            })
        );
        let result = &body["messages"][1]["content"][0];
        assert_eq!(result["type"], "tool_result");
        assert_eq!(result["tool_use_id"], "call-1");
        assert_eq!(result["is_error"], true);
        let content = result["content"].as_str().expect("tool result content");
        assert!(content.contains("was not executed"));
        assert!(content.contains("invalid JSON arguments"));
        assert!(!content.contains("items"));
    }

    #[test]
    fn repairs_non_object_function_call_arguments_with_failed_tool_result() {
        let body = body_from(request(
            vec![function_call("shell", "call-1", "[]")],
            Vec::new(),
        ));

        assert_eq!(body["messages"][0]["content"][0]["input"], json!({}));
        let result = &body["messages"][1]["content"][0];
        assert_eq!(result["is_error"], true);
        assert!(
            result["content"]
                .as_str()
                .is_some_and(|content| content.contains("got an array"))
        );
    }

    #[test]
    fn invalid_tool_call_replaces_its_recorded_output() {
        let body = body_from(request(
            vec![
                function_call("shell", "call-1", "{\"cmd\":"),
                function_call_output("call-1", "untrusted output"),
            ],
            Vec::new(),
        ));

        let results = body["messages"][1]["content"].as_array().unwrap();
        assert_eq!(results.len(), 1);
        assert_eq!(results[0]["is_error"], true);
        assert!(
            results[0]["content"]
                .as_str()
                .is_some_and(|content| !content.contains("untrusted output"))
        );
    }

    #[test]
    fn invalid_tool_call_result_precedes_the_next_assistant_message() {
        let body = body_from(request(
            vec![
                function_call("shell", "call-1", "{\"cmd\":"),
                ResponseItem::Message {
                    encrypted_content: None,
                    status: None,
                    id: None,
                    role: "assistant".to_string(),
                    content: vec![ContentItem::OutputText {
                        annotations: None,
                        logprobs: None,
                        text: "retrying".to_string(),
                    }],
                    phase: None,
                    internal_chat_message_metadata_passthrough: None,
                },
            ],
            Vec::new(),
        ));

        let messages = body["messages"].as_array().unwrap();
        assert_eq!(messages.len(), 3);
        assert_eq!(messages[0]["role"], "assistant");
        assert_eq!(messages[1]["role"], "user");
        assert_eq!(messages[1]["content"][0]["type"], "tool_result");
        assert_eq!(messages[1]["content"][0]["is_error"], true);
        assert_eq!(messages[2]["role"], "assistant");
    }

    #[test]
    fn keeps_parallel_invalid_and_valid_tool_results_in_one_message() {
        let body = body_from(request(
            vec![
                function_call("shell", "call-bad", "{\"cmd\":"),
                function_call("shell", "call-good", "{}"),
                function_call_output("call-bad", "ignored"),
                function_call_output("call-good", "ok"),
            ],
            Vec::new(),
        ));

        assert_eq!(body["messages"][0]["content"].as_array().unwrap().len(), 2);
        let results = body["messages"][1]["content"].as_array().unwrap();
        assert_eq!(results.len(), 2);
        assert_eq!(results[0]["tool_use_id"], "call-bad");
        assert_eq!(results[0]["is_error"], true);
        assert_eq!(results[1]["tool_use_id"], "call-good");
        assert_eq!(results[1]["content"], "ok");
    }

    #[test]
    fn preserves_multimodal_tool_results_and_error_status() {
        let body = body_from(request(
            vec![
                ResponseItem::FunctionCall {
                    encrypted_content: None,
                    status: None,
                    id: None,
                    name: "Read".to_string(),
                    namespace: None,
                    arguments: "{}".to_string(),
                    encrypted_function_args: None,
                    call_id: "call-image".to_string(),
                    internal_chat_message_metadata_passthrough: None,
                },
                ResponseItem::FunctionCallOutput {
                    call_id: Some("call-image".to_string()),
                    name: None,
                    namespace: None,
                    output: FunctionCallOutputPayload {
                        body: FunctionCallOutputBody::ContentItems(vec![
                            FunctionCallOutputContentItem::InputText {
                                text: "page 1".to_string(),
                            },
                            FunctionCallOutputContentItem::InputImage {
                                image: ImageReference::Inline {
                                    image_url: Arc::from("data:image/png;base64,iVBORw0KGgo="),
                                },
                                detail: None,
                            },
                        ]),
                        success: Some(false),
                    },
                    internal_chat_message_metadata_passthrough: None,
                    id: None,
                },
            ],
            Vec::new(),
        ));

        let tool_result = &body["messages"][1]["content"][0];
        assert_eq!(tool_result["is_error"], true);
        assert_eq!(tool_result["content"][0]["text"], "page 1");
        assert_eq!(tool_result["content"][1]["type"], "image");
        assert_eq!(tool_result["content"][1]["source"]["type"], "base64");
    }

    #[test]
    fn converts_redacted_reasoning_for_replay() {
        let body = body_from(request(
            vec![ResponseItem::Reasoning {
                id: None,
                summary: Vec::new(),
                content: None,
                encrypted_content: Some("redacted-data".to_string()),
                internal_chat_message_metadata_passthrough: None,
            }],
            Vec::new(),
        ));

        assert_eq!(
            body["messages"],
            json!([{
                "role": "assistant",
                "content": [{"type": "redacted_thinking", "data": "redacted-data"}]
            }])
        );
    }

    #[test]
    fn converts_function_and_namespace_tools() {
        let request_body = anthropic_body_from_responses_request(
            request(
                Vec::new(),
                vec![
                    json!({
                        "type": "function",
                        "name": "shell",
                        "description": "run",
                        "parameters": {"type": "object"}
                    }),
                    json!({
                        "type": "namespace",
                        "name": "mcp__calendar__",
                        "tools": [{
                            "type": "function",
                            "name": "lookup_order",
                            "description": "lookup",
                            "parameters": {"type": "object"}
                        }]
                    }),
                ],
            ),
            None,
            None,
        )
        .expect("Anthropic body should convert");

        assert_eq!(
            request_body.body["tools"],
            json!([
                {
                    "name": "shell",
                    "description": "run",
                    "input_schema": {"type": "object"}
                },
                {
                    "name": "mcp__calendar__lookup_order",
                    "description": "lookup",
                    "input_schema": {"type": "object"},
                    "cache_control": {"type": "ephemeral"}
                }
            ])
        );
        assert_eq!(
            request_body.tool_names.get("mcp__calendar__lookup_order"),
            Some(&AnthropicToolName {
                namespace: Some("mcp__calendar__".to_string()),
                name: "lookup_order".to_string(),
                custom: false,
            })
        );
    }

    #[test]
    fn converts_custom_tools_to_function_tools() {
        let request_body = anthropic_body_from_responses_request(
            request(
                Vec::new(),
                vec![json!({
                    "type": "custom",
                    "name": "apply_patch",
                    "description": "patch",
                    "format": {"type": "grammar", "syntax": "lark", "definition": "start: /x/"}
                })],
            ),
            None,
            None,
        )
        .expect("Anthropic body should convert");

        assert_eq!(
            request_body.body["tools"],
            json!([{
                "name": "apply_patch",
                "description": "patch",
                "input_schema": {
                    "type": "object",
                    "properties": {
                        "input": {
                            "type": "string",
                            "description": "Raw apply_patch patch text. Do not wrap it in JSON. It must start with `*** Begin Patch`, use only `*** Add File:`, `*** Delete File:`, or `*** Update File:` hunks, and end with `*** End Patch`."
                        }
                    },
                    "required": ["input"],
                    "additionalProperties": false
                },
                "cache_control": {"type": "ephemeral"}
            }])
        );
    }

    #[test]
    fn preserves_custom_tool_call_history_as_function_input() {
        let body = body_from(request(
            vec![
                ResponseItem::CustomToolCall {
                    encrypted_content: None,
                    id: None,
                    status: None,
                    call_id: "call-custom".to_string(),
                    name: "apply_patch".to_string(),
                    input: "*** Begin Patch\n*** End Patch".to_string(),
                    internal_chat_message_metadata_passthrough: None,
                    namespace: None,
                },
                ResponseItem::CustomToolCallOutput {
                    id: None,
                    call_id: "call-custom".to_string(),
                    name: None,
                    output: FunctionCallOutputPayload::from_text("applied".to_string()),
                    internal_chat_message_metadata_passthrough: None,
                },
            ],
            Vec::new(),
        ));

        assert_eq!(
            body["messages"],
            json!([
                {
                    "role": "assistant",
                    "content": [{
                        "type": "tool_use",
                        "id": "call-custom",
                        "name": "apply_patch",
                        "input": {"input": "*** Begin Patch\n*** End Patch"}
                    }]
                },
                {
                    "role": "user",
                    "content": [{
                        "type": "tool_result",
                        "tool_use_id": "call-custom",
                        "content": "applied",
                        "cache_control": {"type": "ephemeral"}
                    }]
                },
            ])
        );
    }

    #[test]
    fn merges_extra_body_but_keeps_streaming_enabled() {
        let mut body = json!({"model": "claude", "stream": true});
        merge_extra_body(
            &mut body,
            &HashMap::from([
                ("max_tokens".to_string(), json!(1024)),
                ("metadata".to_string(), json!({"user_id": "u"})),
            ]),
        )
        .expect("extra body should merge");

        assert_eq!(body["stream"], true);
        assert_eq!(body["max_tokens"], 1024);
        assert_eq!(body["metadata"], json!({"user_id": "u"}));

        let err = merge_extra_body(
            &mut body,
            &HashMap::from([("stream".to_string(), json!(false))]),
        )
        .expect_err("stream false should be rejected");
        assert!(err.to_string().contains("stream must remain true"));

        let err = merge_extra_body(
            &mut body,
            &HashMap::from([("stream".to_string(), json!(null))]),
        )
        .expect_err("stream null should be rejected, not remove the key");
        assert!(err.to_string().contains("stream must remain true"));
        assert_eq!(body["stream"], true);

        let mut non_object_body = json!("not an object");
        let err = merge_extra_body(
            &mut non_object_body,
            &HashMap::from([("metadata".to_string(), json!({"user_id": "u"}))]),
        )
        .expect_err("non-object body should be rejected");
        assert!(err.to_string().contains("must be a JSON object"));
    }

    #[test]
    fn max_output_tokens_option_overrides_default_cap() {
        let body = anthropic_body_from_responses_request(
            request(Vec::new(), Vec::new()),
            None,
            Some(8192),
        )
        .expect("Anthropic body should convert")
        .body;

        assert_eq!(body["max_tokens"], 8192);
    }

    #[test]
    fn max_output_tokens_none_keeps_documented_fallback() {
        let body =
            anthropic_body_from_responses_request(request(Vec::new(), Vec::new()), None, None)
                .expect("Anthropic body should convert")
                .body;

        assert_eq!(DEFAULT_MAX_TOKENS, 64000);
        assert_eq!(body["max_tokens"], DEFAULT_MAX_TOKENS);
    }

    #[test]
    fn extra_body_max_tokens_overrides_configured_cap() {
        let mut request = request(Vec::new(), Vec::new());
        request
            .extra_body
            .insert("max_tokens".to_string(), json!(1024));
        let mut request_body = anthropic_body_from_responses_request(request, None, Some(8192))
            .expect("Anthropic body should convert");

        merge_extra_body(
            &mut request_body.body,
            &HashMap::from([("max_tokens".to_string(), json!(2048))]),
        )
        .expect("provider extra body should merge");
        assert_eq!(request_body.body["max_tokens"], 2048);

        merge_extra_body(&mut request_body.body, &request_body.extra_body)
            .expect("request extra body should merge");
        assert_eq!(request_body.body["max_tokens"], 1024);
    }

    #[test]
    fn extra_body_uses_the_shared_merge_semantics() {
        let mut body = json!({
            "model": "claude",
            "stream": true,
            "metadata": {"user_id": "u", "session": "s"},
            "tools": [{"name": "shell"}],
            "temperature": 1.0,
        });
        merge_extra_body(
            &mut body,
            &HashMap::from([
                ("metadata".to_string(), json!({"session": null, "tag": "t"})),
                ("tools".to_string(), json!([{"name": "web"}])),
                ("temperature".to_string(), json!(null)),
                ("absent".to_string(), json!(null)),
            ]),
        )
        .expect("extra body should merge");

        assert_eq!(body["metadata"], json!({"user_id": "u", "tag": "t"}));
        assert_eq!(body["tools"], json!([{"name": "web"}]));
        assert!(
            body.get("temperature").is_none(),
            "null must remove the key instead of sending JSON null: {body}"
        );
        assert!(
            body.get("absent").is_none(),
            "a null for an absent key must be a no-op: {body}"
        );
        assert_eq!(body["stream"], true);
    }

    #[test]
    fn tool_choice_none_omits_tool_choice() {
        let mut request = request(
            Vec::new(),
            vec![json!({
                "type": "function",
                "name": "shell",
                "parameters": {"type": "object"}
            })],
        );
        request.tool_choice = "none".to_string();

        let body = body_from(request);

        assert_eq!(body.get("tool_choice"), None);
    }

    #[test]
    fn cache_breakpoints_on_system_tools_and_second_to_last_user() {
        let body = body_from(request(
            vec![
                ResponseItem::Message {
                    encrypted_content: None,
                    status: None,
                    id: None,
                    role: "user".to_string(),
                    content: vec![ContentItem::InputText {
                        text: "first".to_string(),
                    }],
                    phase: None,
                    internal_chat_message_metadata_passthrough: None,
                },
                ResponseItem::Message {
                    encrypted_content: None,
                    status: None,
                    id: None,
                    role: "assistant".to_string(),
                    content: vec![ContentItem::OutputText {
                        annotations: None,
                        logprobs: None,
                        text: "reply".to_string(),
                    }],
                    phase: None,
                    internal_chat_message_metadata_passthrough: None,
                },
                ResponseItem::Message {
                    encrypted_content: None,
                    status: None,
                    id: None,
                    role: "user".to_string(),
                    content: vec![ContentItem::InputText {
                        text: "second".to_string(),
                    }],
                    phase: None,
                    internal_chat_message_metadata_passthrough: None,
                },
            ],
            vec![json!({
                "type": "function",
                "name": "shell",
                "parameters": {"type": "object"}
            })],
        ));

        assert_eq!(
            body["system"],
            json!([{"type": "text", "text": "system prompt", "cache_control": {"type": "ephemeral"}}])
        );

        assert_eq!(
            body["tools"],
            json!([{
                "name": "shell",
                "input_schema": {"type": "object"},
                "cache_control": {"type": "ephemeral"}
            }])
        );

        let messages = body["messages"].as_array().unwrap();
        assert_eq!(
            messages[0]["content"][0]["cache_control"],
            json!({"type": "ephemeral"})
        );
        assert_eq!(
            messages[2]["content"][0]["cache_control"],
            json!({"type": "ephemeral"})
        );
    }

    #[test]
    fn thinking_blocks_never_get_cache_control() {
        let body = body_from(request(
            vec![
                ResponseItem::Message {
                    encrypted_content: None,
                    status: None,
                    id: None,
                    role: "user".to_string(),
                    content: vec![ContentItem::InputText {
                        text: "first".to_string(),
                    }],
                    phase: None,
                    internal_chat_message_metadata_passthrough: None,
                },
                ResponseItem::Reasoning {
                    id: None,
                    summary: Vec::new(),
                    content: Some(vec![ReasoningItemContent::ReasoningText {
                        text: "think".to_string(),
                    }]),
                    encrypted_content: Some("sig".to_string()),
                    internal_chat_message_metadata_passthrough: None,
                },
                ResponseItem::Message {
                    encrypted_content: None,
                    status: None,
                    id: None,
                    role: "assistant".to_string(),
                    content: vec![ContentItem::OutputText {
                        annotations: None,
                        logprobs: None,
                        text: "reply".to_string(),
                    }],
                    phase: None,
                    internal_chat_message_metadata_passthrough: None,
                },
                ResponseItem::Message {
                    encrypted_content: None,
                    status: None,
                    id: None,
                    role: "user".to_string(),
                    content: vec![ContentItem::InputText {
                        text: "second".to_string(),
                    }],
                    phase: None,
                    internal_chat_message_metadata_passthrough: None,
                },
            ],
            Vec::new(),
        ));

        let messages = body["messages"].as_array().unwrap();
        let assistant_msg = &messages[1];
        let content = assistant_msg["content"].as_array().unwrap();
        assert_eq!(content[0]["type"], "thinking");
        assert_eq!(content[0].get("cache_control"), None);
        assert_eq!(content[1]["type"], "text");
        // Breakpoint targets user messages, not assistant; assistant text has no cache_control
        assert_eq!(content[1].get("cache_control"), None);
        // First user message (second-to-last user) is the breakpoint target
        assert_eq!(
            messages[0]["content"][0]["cache_control"],
            json!({"type": "ephemeral"})
        );
    }

    #[test]
    fn single_turn_caches_latest_user_message() {
        let body = body_from(request(
            vec![ResponseItem::Message {
                encrypted_content: None,
                status: None,
                id: None,
                role: "user".to_string(),
                content: vec![ContentItem::InputText {
                    text: "only".to_string(),
                }],
                phase: None,
                internal_chat_message_metadata_passthrough: None,
            }],
            Vec::new(),
        ));

        let messages = body["messages"].as_array().unwrap();
        assert_eq!(
            messages[0]["content"][0]["cache_control"],
            json!({"type": "ephemeral"})
        );
    }

    #[test]
    fn cache_control_none_fields_are_omitted() {
        let body = body_from(request(
            vec![
                ResponseItem::Message {
                    encrypted_content: None,
                    status: None,
                    id: None,
                    role: "user".to_string(),
                    content: vec![ContentItem::InputText {
                        text: "first".to_string(),
                    }],
                    phase: None,
                    internal_chat_message_metadata_passthrough: None,
                },
                ResponseItem::Message {
                    encrypted_content: None,
                    status: None,
                    id: None,
                    role: "assistant".to_string(),
                    content: vec![ContentItem::OutputText {
                        annotations: None,
                        logprobs: None,
                        text: "reply".to_string(),
                    }],
                    phase: None,
                    internal_chat_message_metadata_passthrough: None,
                },
                ResponseItem::Message {
                    encrypted_content: None,
                    status: None,
                    id: None,
                    role: "user".to_string(),
                    content: vec![ContentItem::InputText {
                        text: "second".to_string(),
                    }],
                    phase: None,
                    internal_chat_message_metadata_passthrough: None,
                },
                ResponseItem::Message {
                    encrypted_content: None,
                    status: None,
                    id: None,
                    role: "assistant".to_string(),
                    content: vec![ContentItem::OutputText {
                        annotations: None,
                        logprobs: None,
                        text: "reply2".to_string(),
                    }],
                    phase: None,
                    internal_chat_message_metadata_passthrough: None,
                },
                ResponseItem::Message {
                    encrypted_content: None,
                    status: None,
                    id: None,
                    role: "user".to_string(),
                    content: vec![ContentItem::InputText {
                        text: "third".to_string(),
                    }],
                    phase: None,
                    internal_chat_message_metadata_passthrough: None,
                },
            ],
            Vec::new(),
        ));

        let messages = body["messages"].as_array().unwrap();
        let first_user_content = &messages[0]["content"][0];
        assert!(
            first_user_content.get("cache_control").is_none(),
            "cache_control should be omitted when None"
        );
        assert_eq!(
            messages[2]["content"][0]["cache_control"],
            json!({"type": "ephemeral"})
        );
        assert_eq!(
            messages[4]["content"][0]["cache_control"],
            json!({"type": "ephemeral"})
        );
    }

    #[test]
    fn base64_image_data_url_uses_base64_source() {
        let body = body_from(request(
            vec![ResponseItem::Message {
                encrypted_content: None,
                status: None,
                id: None,
                role: "user".to_string(),
                content: vec![ContentItem::InputImage {
                    image: ImageReference::Inline {
                        image_url: Arc::from("data:image/png;base64,iVBORw0KGgo="),
                    },
                    detail: None,
                }],
                phase: None,
                internal_chat_message_metadata_passthrough: None,
            }],
            Vec::new(),
        ));

        let messages = body["messages"].as_array().unwrap();
        let image = &messages[0]["content"][0];
        assert_eq!(image["type"], "image");
        assert_eq!(image["source"]["type"], "base64");
        assert_eq!(image["source"]["media_type"], "image/png");
        assert_eq!(image["source"]["data"], "iVBORw0KGgo=");
    }

    #[test]
    fn thinking_blocks_are_reordered_before_text() {
        let body = body_from(request(
            vec![
                ResponseItem::Message {
                    encrypted_content: None,
                    status: None,
                    id: None,
                    role: "assistant".to_string(),
                    content: vec![ContentItem::OutputText {
                        annotations: None,
                        logprobs: None,
                        text: "text first".to_string(),
                    }],
                    phase: None,
                    internal_chat_message_metadata_passthrough: None,
                },
                ResponseItem::Reasoning {
                    id: None,
                    summary: Vec::new(),
                    content: Some(vec![ReasoningItemContent::ReasoningText {
                        text: "thinking".to_string(),
                    }]),
                    encrypted_content: None,
                    internal_chat_message_metadata_passthrough: None,
                },
            ],
            Vec::new(),
        ));

        let messages = body["messages"].as_array().unwrap();
        let content = messages[0]["content"].as_array().unwrap();
        assert_eq!(content[0]["type"], "thinking");
        assert_eq!(content[1]["type"], "text");
    }

    #[test]
    fn accepts_repaired_call_result_before_user_context() {
        // The core history normalize moves a delayed tool output directly after its call; the
        // Anthropic message list must then be assistant(tool_use) -> user(tool_result) ->
        // user(text), never tool_use followed by a plain user message.
        let body = body_from(request(
            vec![
                ResponseItem::Message {
                    encrypted_content: None,
                    status: None,
                    id: None,
                    role: "user".to_string(),
                    content: vec![ContentItem::InputText {
                        text: "hello".to_string(),
                    }],
                    phase: None,
                    internal_chat_message_metadata_passthrough: None,
                },
                ResponseItem::FunctionCall {
                    encrypted_content: None,
                    status: None,
                    id: None,
                    name: "shell".to_string(),
                    namespace: None,
                    arguments: "{\"cmd\":\"ls\"}".to_string(),
                    encrypted_function_args: None,
                    call_id: "call-1".to_string(),
                    internal_chat_message_metadata_passthrough: None,
                },
                ResponseItem::FunctionCallOutput {
                    call_id: Some("call-1".to_string()),
                    name: None,
                    namespace: None,
                    output: FunctionCallOutputPayload::from_text("ok".to_string()),
                    internal_chat_message_metadata_passthrough: None,
                    id: None,
                },
                ResponseItem::Message {
                    encrypted_content: None,
                    status: None,
                    id: None,
                    role: "user".to_string(),
                    content: vec![ContentItem::InputText {
                        text: "steer".to_string(),
                    }],
                    phase: None,
                    internal_chat_message_metadata_passthrough: None,
                },
            ],
            Vec::new(),
        ));

        assert_eq!(
            body["messages"],
            json!([
                {"role": "user", "content": [{"type": "text", "text": "hello"}]},
                {
                    "role": "assistant",
                    "content": [{
                        "type": "tool_use",
                        "id": "call-1",
                        "name": "shell",
                        "input": {"cmd": "ls"}
                    }]
                },
                {
                    "role": "user",
                    "content": [{
                        "type": "tool_result",
                        "tool_use_id": "call-1",
                        "content": "ok",
                        "cache_control": {"type": "ephemeral"}
                    }]
                },
                {
                    "role": "user",
                    "content": [{
                        "type": "text",
                        "text": "steer",
                        "cache_control": {"type": "ephemeral"}
                    }]
                },
            ])
        );
    }

    #[test]
    fn accepts_parallel_tool_results_in_one_user_message() {
        let body = body_from(request(
            vec![
                ResponseItem::FunctionCall {
                    encrypted_content: None,
                    status: None,
                    id: None,
                    name: "shell".to_string(),
                    namespace: None,
                    arguments: "{}".to_string(),
                    encrypted_function_args: None,
                    call_id: "call-a".to_string(),
                    internal_chat_message_metadata_passthrough: None,
                },
                ResponseItem::FunctionCall {
                    encrypted_content: None,
                    status: None,
                    id: None,
                    name: "shell".to_string(),
                    namespace: None,
                    arguments: "{}".to_string(),
                    encrypted_function_args: None,
                    call_id: "call-b".to_string(),
                    internal_chat_message_metadata_passthrough: None,
                },
                ResponseItem::FunctionCallOutput {
                    call_id: Some("call-a".to_string()),
                    name: None,
                    namespace: None,
                    output: FunctionCallOutputPayload::from_text("a".to_string()),
                    internal_chat_message_metadata_passthrough: None,
                    id: None,
                },
                ResponseItem::FunctionCallOutput {
                    call_id: Some("call-b".to_string()),
                    name: None,
                    namespace: None,
                    output: FunctionCallOutputPayload::from_text("b".to_string()),
                    internal_chat_message_metadata_passthrough: None,
                    id: None,
                },
                ResponseItem::Message {
                    encrypted_content: None,
                    status: None,
                    id: None,
                    role: "user".to_string(),
                    content: vec![ContentItem::InputText {
                        text: "steer".to_string(),
                    }],
                    phase: None,
                    internal_chat_message_metadata_passthrough: None,
                },
            ],
            Vec::new(),
        ));

        assert_eq!(
            body["messages"],
            json!([
                {
                    "role": "assistant",
                    "content": [
                        {"type": "tool_use", "id": "call-a", "name": "shell", "input": {}},
                        {"type": "tool_use", "id": "call-b", "name": "shell", "input": {}}
                    ]
                },
                {
                    "role": "user",
                    "content": [
                        {"type": "tool_result", "tool_use_id": "call-a", "content": "a"},
                        {
                            "type": "tool_result",
                            "tool_use_id": "call-b",
                            "content": "b",
                            "cache_control": {"type": "ephemeral"}
                        }
                    ]
                },
                {
                    "role": "user",
                    "content": [{
                        "type": "text",
                        "text": "steer",
                        "cache_control": {"type": "ephemeral"}
                    }]
                },
            ])
        );
    }

    #[test]
    fn rejects_tool_use_without_direct_tool_result() {
        let message = anthropic_body_error(vec![
            ResponseItem::FunctionCall {
                encrypted_content: None,
                status: None,
                id: None,
                name: "shell".to_string(),
                namespace: None,
                arguments: "{}".to_string(),
                encrypted_function_args: None,
                call_id: "call-1".to_string(),
                internal_chat_message_metadata_passthrough: None,
            },
            ResponseItem::Message {
                encrypted_content: None,
                status: None,
                id: None,
                role: "user".to_string(),
                content: vec![ContentItem::InputText {
                    text: "interleaved".to_string(),
                }],
                phase: None,
                internal_chat_message_metadata_passthrough: None,
            },
        ]);

        assert_eq!(
            message,
            "invalid anthropic tool history: tool_use 'call-1' at message index 1 has no immediately following tool_result"
        );
    }

    #[test]
    fn rejects_parallel_tool_use_batch_whose_first_result_is_missing() {
        // Two tool_use blocks in one assistant turn, but the following user message only
        // answers the second one.
        let message = anthropic_body_error(vec![
            ResponseItem::FunctionCall {
                encrypted_content: None,
                status: None,
                id: None,
                name: "shell".to_string(),
                namespace: None,
                arguments: "{}".to_string(),
                encrypted_function_args: None,
                call_id: "call-open".to_string(),
                internal_chat_message_metadata_passthrough: None,
            },
            ResponseItem::FunctionCall {
                encrypted_content: None,
                status: None,
                id: None,
                name: "shell".to_string(),
                namespace: None,
                arguments: "{}".to_string(),
                encrypted_function_args: None,
                call_id: "call-other".to_string(),
                internal_chat_message_metadata_passthrough: None,
            },
            ResponseItem::FunctionCallOutput {
                call_id: Some("call-other".to_string()),
                name: None,
                namespace: None,
                output: FunctionCallOutputPayload::from_text("late".to_string()),
                internal_chat_message_metadata_passthrough: None,
                id: None,
            },
        ]);

        assert_eq!(
            message,
            "invalid anthropic tool history: tool_use 'call-open' at message index 1 has no immediately following tool_result"
        );
    }

    #[test]
    fn converts_tool_search_spec_and_history_items_for_anthropic() {
        let body = body_from(request(
            vec![
                ResponseItem::ToolSearchCall {
                    id: None,
                    call_id: Some("call-search".to_string()),
                    status: None,
                    execution: "client".to_string(),
                    arguments: json!({"query": "calendar"}),
                    encrypted_content: None,
                    internal_chat_message_metadata_passthrough: None,
                },
                ResponseItem::ToolSearchOutput {
                    id: None,
                    call_id: Some("call-search".to_string()),
                    status: "completed".to_string(),
                    execution: "client".to_string(),
                    tools: vec![json!({"type": "function", "name": "lookup"})],
                    internal_chat_message_metadata_passthrough: None,
                },
            ],
            vec![json!({
                "type": "tool_search",
                "execution": "client",
                "description": "Search deferred tools.",
                "parameters": {
                    "type": "object",
                    "properties": {
                        "query": {"type": "string"}
                    },
                    "required": ["query"],
                    "additionalProperties": false
                }
            })],
        ));

        assert_eq!(
            body["tools"],
            json!([{
                "name": "tool_search",
                "description": "Search deferred tools.",
                "input_schema": {
                    "type": "object",
                    "properties": {
                        "query": {"type": "string"}
                    },
                    "required": ["query"],
                    "additionalProperties": false
                },
                "cache_control": {"type": "ephemeral"}
            }])
        );
        assert_eq!(
            body["messages"],
            json!([
                {
                    "role": "assistant",
                    "content": [{
                        "type": "tool_use",
                        "id": "call-search",
                        "name": "tool_search",
                        "input": {"query": "calendar"}
                    }]
                },
                {
                    "role": "user",
                    "content": [{
                        "type": "tool_result",
                        "tool_use_id": "call-search",
                        "content": "[{\"type\":\"function\",\"name\":\"lookup\"}]",
                        "cache_control": {"type": "ephemeral"}
                    }]
                }
            ])
        );
    }

    #[test]
    fn converts_local_shell_call_and_drops_reasoning_between_sibling_results() {
        let body = body_from(request(
            vec![
                ResponseItem::LocalShellCall {
                    encrypted_content: None,
                    id: None,
                    call_id: Some("call-shell".to_string()),
                    status: codex_protocol::models::LocalShellStatus::Completed,
                    action: codex_protocol::models::LocalShellAction::Exec(
                        codex_protocol::models::LocalShellExecAction {
                            command: vec!["echo".to_string(), "hi".to_string()],
                            timeout_ms: None,
                            working_directory: None,
                            env: None,
                            user: None,
                        },
                    ),
                    internal_chat_message_metadata_passthrough: None,
                },
                function_call("shell", "call-b", "{}"),
                function_call_output("call-shell", "hi"),
                ResponseItem::Reasoning {
                    id: None,
                    summary: Vec::new(),
                    content: Some(vec![ReasoningItemContent::ReasoningText {
                        text: "mid-batch reasoning".to_string(),
                    }]),
                    encrypted_content: None,
                    internal_chat_message_metadata_passthrough: None,
                },
                function_call_output("call-b", "ok"),
            ],
            Vec::new(),
        ));

        let messages = body["messages"].as_array().expect("messages");
        assert_eq!(messages.len(), 2);
        assert_eq!(messages[0]["role"], "assistant");
        assert_eq!(messages[0]["content"][0]["id"], "call-shell");
        assert_eq!(messages[0]["content"][0]["name"], "shell");
        assert_eq!(messages[0]["content"][1]["id"], "call-b");
        assert_eq!(messages[1]["role"], "user");
        assert_eq!(messages[1]["content"].as_array().unwrap().len(), 2);
    }

    #[test]
    fn skips_empty_user_message_when_only_unsupported_media_present() {
        let body = body_from(request(
            vec![
                ResponseItem::Message {
                    encrypted_content: None,
                    status: None,
                    id: None,
                    role: "user".to_string(),
                    content: vec![ContentItem::InputImage {
                        image: ImageReference::File {
                            file_id: "file-unsupported".to_string(),
                        },
                        detail: None,
                    }],
                    phase: None,
                    internal_chat_message_metadata_passthrough: None,
                },
                ResponseItem::Message {
                    encrypted_content: None,
                    status: None,
                    id: None,
                    role: "user".to_string(),
                    content: vec![ContentItem::InputText {
                        text: "hello".to_string(),
                    }],
                    phase: None,
                    internal_chat_message_metadata_passthrough: None,
                },
            ],
            Vec::new(),
        ));

        assert_eq!(body["messages"].as_array().unwrap().len(), 1);
        assert_eq!(body["messages"][0]["content"][0]["text"], "hello");
    }

    #[test]
    fn supports_namespaced_custom_tools_and_skips_server_tool_search() {
        let request_body = anthropic_body_from_responses_request(
            request(
                vec![
                    ResponseItem::ToolSearchCall {
                        id: None,
                        call_id: Some("server-search".to_string()),
                        status: None,
                        execution: "server".to_string(),
                        arguments: json!({"paths": ["crm"]}),
                        encrypted_content: None,
                        internal_chat_message_metadata_passthrough: None,
                    },
                    ResponseItem::ToolSearchOutput {
                        id: None,
                        call_id: Some("server-search".to_string()),
                        status: "completed".to_string(),
                        execution: "server".to_string(),
                        tools: Vec::new(),
                        internal_chat_message_metadata_passthrough: None,
                    },
                    ResponseItem::CustomToolCall {
                        encrypted_content: None,
                        id: None,
                        status: None,
                        call_id: "call-custom".to_string(),
                        name: "apply_patch".to_string(),
                        namespace: Some("mcp__fs__".to_string()),
                        input: "*** Begin Patch\n*** End Patch".to_string(),
                        internal_chat_message_metadata_passthrough: None,
                    },
                    ResponseItem::CustomToolCallOutput {
                        id: None,
                        call_id: "call-custom".to_string(),
                        name: None,
                        output: FunctionCallOutputPayload::from_text("ok".to_string()),
                        internal_chat_message_metadata_passthrough: None,
                    },
                ],
                vec![json!({
                    "type": "namespace",
                    "name": "mcp__fs__",
                    "tools": [{
                        "type": "custom",
                        "name": "apply_patch",
                        "description": "patch"
                    }]
                })],
            ),
            None,
            None,
        )
        .expect("Anthropic body should convert");

        assert_eq!(
            request_body.tool_names.get("mcp__fs__apply_patch"),
            Some(&AnthropicToolName {
                namespace: Some("mcp__fs__".to_string()),
                name: "apply_patch".to_string(),
                custom: true,
            })
        );
        assert_eq!(
            request_body.body["messages"][0]["content"][0]["name"],
            "mcp__fs__apply_patch"
        );
    }
}
