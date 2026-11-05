use crate::auth::SharedAuthProvider;
use crate::common::ResponseStream;
use crate::common::ResponsesApiRequest;
use crate::endpoint::chat_body;
use crate::endpoint::session::EndpointSession;
use crate::error::ApiError;
use crate::provider::Provider;
use crate::requests::Compression;
use crate::requests::headers::build_session_headers;
use crate::requests::headers::insert_header;
use crate::requests::headers::subagent_header;
use crate::sse::spawn_chat_response_stream;
use crate::telemetry::SseTelemetry;
use codex_client::EncodedJsonBody;
use codex_client::HttpTransport;
use codex_client::RequestCompression;
use codex_client::RequestTelemetry;
use codex_protocol::models::ContentItem;
use codex_protocol::models::FunctionCallOutputBody;
use codex_protocol::models::FunctionCallOutputContentItem;
use codex_protocol::models::ImageDetail;
use codex_protocol::models::ImageReference;
use codex_protocol::models::ResponseItem;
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

pub struct ChatClient<T: HttpTransport> {
    session: EndpointSession<T>,
    sse_telemetry: Option<Arc<dyn SseTelemetry>>,
}

#[derive(Default)]
pub struct ChatOptions {
    pub session_id: Option<String>,
    pub thread_id: Option<String>,
    pub session_source: Option<SessionSource>,
    pub extra_headers: HeaderMap,
    pub compression: Compression,
    pub turn_state: Option<Arc<OnceLock<String>>>,
    /// Provider-configured output-token ceiling; `None` uses [`DEFAULT_CHAT_MAX_COMPLETION_TOKENS`].
    pub max_output_tokens: Option<u32>,
}

#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub(crate) struct ChatToolName {
    pub(crate) namespace: Option<String>,
    pub(crate) name: String,
    /// True for Responses custom/freeform tools that Chat exposes as a function taking
    /// `{"input": string}`. The response parser must turn these back into `CustomToolCall`
    /// so the runtime receives `ToolPayload::Custom`.
    pub(crate) custom: bool,
}

pub(crate) type ChatToolNameMap = HashMap<String, ChatToolName>;

#[derive(Debug)]
struct ChatRequestBody {
    body: Value,
    tool_names: ChatToolNameMap,
    extra_body: HashMap<String, Value>,
}

const DEFAULT_CHAT_MAX_COMPLETION_TOKENS: u32 = 131_072;
const CHAT_EXTRA_CONTENT_PREFIX: &str = "codex_chat_extra_content:";

pub fn is_chat_extra_content(value: &str) -> bool {
    value.starts_with(CHAT_EXTRA_CONTENT_PREFIX)
}

pub(crate) fn encode_chat_extra_content(value: &Value) -> Option<String> {
    if value.is_null() {
        return None;
    }
    serde_json::to_string(value)
        .ok()
        .map(|json| format!("{CHAT_EXTRA_CONTENT_PREFIX}{json}"))
}

pub(crate) fn decode_chat_extra_content(value: &str) -> Option<Value> {
    let json = value.strip_prefix(CHAT_EXTRA_CONTENT_PREFIX)?;
    serde_json::from_str::<Value>(json)
        .ok()
        .filter(|value| !value.is_null())
}

pub(crate) fn merge_chat_extra_content(target: &mut Option<Value>, incoming: Option<Value>) {
    let Some(incoming) = incoming.filter(|value| !value.is_null()) else {
        return;
    };
    match (target.as_mut(), incoming) {
        (Some(Value::Object(dst)), Value::Object(src)) => merge_json_objects(dst, src),
        (_, value) => *target = Some(value),
    }
}

fn merge_json_objects(
    dst: &mut serde_json::Map<String, Value>,
    src: serde_json::Map<String, Value>,
) {
    for (key, value) in src {
        if value.is_null() {
            continue;
        }
        match (dst.get_mut(&key), value) {
            (Some(Value::Object(dst_child)), Value::Object(src_child)) => {
                merge_json_objects(dst_child, src_child);
            }
            (_, value) => {
                dst.insert(key, value);
            }
        }
    }
}

#[derive(Debug, Serialize)]
struct ChatCompletionsRequest {
    model: String,
    messages: Vec<ChatMessage>,
    stream: bool,
    max_completion_tokens: u32,
    stream_options: ChatStreamOptions,
    #[serde(skip_serializing_if = "Vec::is_empty")]
    tools: Vec<ChatTool>,
    #[serde(skip_serializing_if = "Option::is_none")]
    tool_choice: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    parallel_tool_calls: Option<bool>,
    /// Reasoning strength, projected onto the vocabulary chat providers accept.
    ///
    /// Omitted when the effort has no chat-wire meaning; see
    /// `chat_body::chat_wire_reasoning_effort`. A model catalog can override or remove it
    /// through `extra_body`, which is merged over this body.
    #[serde(skip_serializing_if = "Option::is_none")]
    reasoning_effort: Option<String>,
}

#[derive(Debug, Serialize)]
struct ChatStreamOptions {
    include_usage: bool,
}

#[derive(Debug, Serialize)]
#[serde(tag = "role", rename_all = "snake_case")]
enum ChatMessage {
    System {
        content: String,
    },
    User {
        content: ChatContent,
    },
    Assistant {
        // DashScope/Qwen chat templates require a string `content` on every message;
        // an assistant turn with only tool calls or reasoning must send "", not null.
        content: String,
        #[serde(skip_serializing_if = "Option::is_none")]
        reasoning_content: Option<String>,
        #[serde(skip_serializing_if = "Vec::is_empty")]
        tool_calls: Vec<ChatToolCall>,
        #[serde(skip_serializing_if = "Option::is_none")]
        extra_content: Option<Value>,
    },
    Tool {
        tool_call_id: String,
        content: String,
    },
}

#[derive(Debug, Serialize)]
#[serde(untagged)]
enum ChatContent {
    Text(String),
    Parts(Vec<ChatContentPart>),
}

#[derive(Debug, Serialize)]
#[serde(tag = "type", rename_all = "snake_case")]
enum ChatContentPart {
    Text { text: String },
    ImageUrl { image_url: ChatImageUrl },
}

#[derive(Debug, Serialize)]
struct ChatImageUrl {
    url: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    detail: Option<ImageDetail>,
}

#[derive(Debug, Serialize)]
struct ChatToolCall {
    id: String,
    #[serde(rename = "type")]
    kind: ChatToolCallKind,
    function: ChatToolCallFunction,
    #[serde(skip_serializing_if = "Option::is_none")]
    extra_content: Option<Value>,
}

#[derive(Debug, Serialize)]
#[serde(rename_all = "snake_case")]
enum ChatToolCallKind {
    Function,
}

#[derive(Debug, Serialize)]
struct ChatToolCallFunction {
    name: String,
    arguments: String,
}

#[derive(Debug, Serialize)]
struct ChatTool {
    #[serde(rename = "type")]
    kind: ChatToolKind,
    function: ChatFunctionTool,
}

#[derive(Debug, Serialize)]
#[serde(rename_all = "snake_case")]
enum ChatToolKind {
    Function,
}

#[derive(Debug, Serialize)]
struct ChatFunctionTool {
    name: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    description: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    parameters: Option<Value>,
    #[serde(skip_serializing_if = "Option::is_none")]
    strict: Option<bool>,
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
    strict: Option<bool>,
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

impl<T: HttpTransport> ChatClient<T> {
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
        name = "chat.stream_request",
        level = "info",
        skip_all,
        fields(
            transport = "chat_http",
            http.method = "POST",
            api.path = "chat/completions"
        )
    )]
    pub async fn stream_request(
        &self,
        request: ResponsesApiRequest,
        options: ChatOptions,
    ) -> Result<ResponseStream, ApiError> {
        let ChatOptions {
            session_id,
            thread_id,
            session_source,
            extra_headers,
            compression,
            turn_state,
            max_output_tokens,
        } = options;

        let mut request_body = chat_body_from_responses_request(request, max_output_tokens)?;
        chat_body::finalize_chat_body(
            &mut request_body.body,
            &self.session.provider().extra_body,
            &request_body.extra_body,
        )?;

        let mut headers = extra_headers;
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
        "chat/completions"
    }

    #[instrument(
        name = "chat.stream",
        level = "info",
        skip_all,
        fields(
            transport = "chat_http",
            http.method = "POST",
            api.path = "chat/completions",
            turn.has_state = turn_state.is_some()
        )
    )]
    async fn stream(
        &self,
        body: Value,
        extra_headers: HeaderMap,
        compression: Compression,
        turn_state: Option<Arc<OnceLock<String>>>,
        tool_names: ChatToolNameMap,
    ) -> Result<ResponseStream, ApiError> {
        let request_compression = match compression {
            Compression::None => RequestCompression::None,
            Compression::Zstd => RequestCompression::Zstd,
        };

        let body = EncodedJsonBody::encode(&body)
            .map_err(|e| ApiError::Stream(format!("failed to encode chat request: {e}")))?;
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

        Ok(spawn_chat_response_stream(
            stream_response,
            self.session.provider().stream_idle_timeout,
            self.sse_telemetry.clone(),
            turn_state,
            tool_names,
        ))
    }
}

fn chat_body_from_responses_request(
    request: ResponsesApiRequest,
    max_output_tokens: Option<u32>,
) -> Result<ChatRequestBody, ApiError> {
    let mut tool_names = ChatToolNameMap::new();
    let tools = chat_tools_from_responses_tools(
        request
            .tools
            .as_ref()
            .map(|t| serde_json::from_str(t.as_raw_value().get()).unwrap_or_default())
            .unwrap_or_default(),
        &mut tool_names,
    )?;
    let has_tools = !tools.is_empty();
    let extra_body = request.extra_body;
    let reasoning_effort = chat_body::chat_wire_reasoning_effort(request.reasoning.as_ref());
    let request = ChatCompletionsRequest {
        model: request.model,
        messages: chat_messages_from_items(request.input)?,
        stream: true,
        max_completion_tokens: max_output_tokens.unwrap_or(DEFAULT_CHAT_MAX_COMPLETION_TOKENS),
        stream_options: ChatStreamOptions {
            include_usage: true,
        },
        tools,
        tool_choice: has_tools.then_some(request.tool_choice),
        parallel_tool_calls: has_tools.then_some(request.parallel_tool_calls),
        reasoning_effort,
    };
    let body = serde_json::to_value(request)
        .map_err(|err| ApiError::Stream(format!("failed to encode chat request: {err}")))?;
    Ok(ChatRequestBody {
        body,
        tool_names,
        extra_body,
    })
}

fn chat_messages_from_items(items: Vec<ResponseItem>) -> Result<Vec<ChatMessage>, ApiError> {
    let mut messages = Vec::new();

    let mut pending_tool_calls = Vec::new();
    let mut pending_tool_output_images = Vec::new();
    let mut pending_reasoning: Option<String> = None;
    let mut pending_assistant_content: Option<String> = None;
    let mut pending_assistant_extra_content: Option<Value> = None;
    // Calls that have already been emitted in an assistant message but do not have a matching
    // tool output yet. Tool-output images cannot be re-emitted while this is non-empty.
    let mut unmatched_tool_calls: HashSet<String> = HashSet::new();
    // Stays true across a run of `developer` messages immediately following an assistant turn so
    // consecutive wakeups are all mapped to `user` instead of letting only the first promote.
    let mut promote_following_developer = false;
    for item in items {
        match item {
            ResponseItem::Message {
                role,
                content,
                encrypted_content,
                ..
            } => {
                flush_pending_tool_output_images(
                    &mut messages,
                    &mut pending_tool_output_images,
                    &unmatched_tool_calls,
                );
                match role.as_str() {
                    "developer" => {
                        flush_pending_assistant(
                            &mut messages,
                            &mut pending_assistant_content,
                            &mut pending_tool_calls,
                            &mut pending_reasoning,
                            &mut pending_assistant_extra_content,
                            &mut unmatched_tool_calls,
                        );
                        // OpenAI-compatible Gemini endpoints hoist `system` messages out of
                        // `contents`, so a post-assistant `developer` wakeup (such as a
                        // background command notification or scheduled heartbeat) would leave the
                        // request ending on a model turn and fail with HTTP 400. Mapping
                        // post-assistant developer runs to `user` avoids that error and stays
                        // prefix-stable on later turns.
                        if promote_following_developer
                            || matches!(messages.last(), Some(ChatMessage::Assistant { .. }))
                        {
                            promote_following_developer = true;
                            messages.push(ChatMessage::User {
                                content: chat_content_from_items(content),
                            });
                        } else {
                            messages.push(ChatMessage::System {
                                content: chat_content_from_items(content).into_text(),
                            });
                        }
                    }
                    "system" => {
                        flush_pending_assistant(
                            &mut messages,
                            &mut pending_assistant_content,
                            &mut pending_tool_calls,
                            &mut pending_reasoning,
                            &mut pending_assistant_extra_content,
                            &mut unmatched_tool_calls,
                        );
                        messages.push(ChatMessage::System {
                            content: chat_content_from_items(content).into_text(),
                        });
                    }
                    "assistant" => {
                        promote_following_developer = false;
                        let extra_content = encrypted_content
                            .as_deref()
                            .and_then(decode_chat_extra_content);
                        // Text that arrives while tool calls are still awaiting their outputs
                        // rides in the same assistant message as those calls: the wire requires
                        // the tool results to follow that message directly, so flushing the
                        // calls here would leave them unanswered. Pending reasoning is
                        // intentionally NOT flushed here — it attaches to the pending message.
                        if !pending_tool_calls.is_empty() {
                            let text = chat_content_from_items(content).into_text();
                            match pending_assistant_content.as_mut() {
                                Some(existing) if !existing.is_empty() && !text.is_empty() => {
                                    existing.push('\n');
                                    existing.push_str(&text);
                                }
                                Some(existing) if existing.is_empty() => *existing = text,
                                None if !text.is_empty() => pending_assistant_content = Some(text),
                                _ => {}
                            }
                            merge_chat_extra_content(
                                &mut pending_assistant_extra_content,
                                extra_content,
                            );
                        } else {
                            // If there is already a deferred assistant message, flush it first so
                            // consecutive assistant messages don't overwrite each other.
                            if pending_assistant_content.is_some() {
                                messages.push(ChatMessage::Assistant {
                                    content: pending_assistant_content.take().unwrap_or_default(),
                                    reasoning_content: pending_reasoning.take(),
                                    tool_calls: std::mem::take(&mut pending_tool_calls),
                                    extra_content: pending_assistant_extra_content.take(),
                                });
                            }
                            pending_assistant_content =
                                Some(chat_content_from_items(content).into_text());
                            merge_chat_extra_content(
                                &mut pending_assistant_extra_content,
                                extra_content,
                            );
                        }
                    }
                    _ => {
                        flush_pending_assistant(
                            &mut messages,
                            &mut pending_assistant_content,
                            &mut pending_tool_calls,
                            &mut pending_reasoning,
                            &mut pending_assistant_extra_content,
                            &mut unmatched_tool_calls,
                        );
                        promote_following_developer = false;
                        messages.push(ChatMessage::User {
                            content: chat_content_from_items(content),
                        });
                    }
                }
            }
            ResponseItem::FunctionCallOutput {
                call_id: None,
                name,
                output,
                ..
            } => {
                flush_pending_tool_output_images(
                    &mut messages,
                    &mut pending_tool_output_images,
                    &unmatched_tool_calls,
                );
                flush_pending_assistant(
                    &mut messages,
                    &mut pending_assistant_content,
                    &mut pending_tool_calls,
                    &mut pending_reasoning,
                    &mut pending_assistant_extra_content,
                    &mut unmatched_tool_calls,
                );
                promote_following_developer = false;
                messages.push(ChatMessage::User {
                    content: standalone_function_output_to_chat_content(name, output.body),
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
                flush_pending_assistant(
                    &mut messages,
                    &mut pending_assistant_content,
                    &mut pending_tool_calls,
                    &mut pending_reasoning,
                    &mut pending_assistant_extra_content,
                    &mut unmatched_tool_calls,
                );
                promote_following_developer = false;
                let (content, images) = function_output_to_chat_content(output.body);
                messages.push(ChatMessage::Tool {
                    tool_call_id: call_id.clone(),
                    content,
                });
                unmatched_tool_calls.remove(&call_id);
                if !images.is_empty() {
                    pending_tool_output_images.push(ChatContentPart::Text {
                        text: format!("Images returned by tool call `{call_id}`:"),
                    });
                    pending_tool_output_images.extend(images);
                }
            }
            ResponseItem::FunctionCall {
                name,
                namespace,
                arguments,
                call_id,
                encrypted_content,
                ..
            } => {
                flush_pending_tool_output_images(
                    &mut messages,
                    &mut pending_tool_output_images,
                    &unmatched_tool_calls,
                );
                let name = chat_function_name(namespace.as_deref(), &name);
                let extra_content = encrypted_content
                    .as_deref()
                    .and_then(decode_chat_extra_content);
                pending_tool_calls.push(ChatToolCall {
                    id: call_id,
                    kind: ChatToolCallKind::Function,
                    function: ChatToolCallFunction { name, arguments },
                    extra_content,
                });
            }
            ResponseItem::CustomToolCall {
                call_id,
                name,
                namespace,
                input,
                encrypted_content,
                ..
            } => {
                flush_pending_tool_output_images(
                    &mut messages,
                    &mut pending_tool_output_images,
                    &unmatched_tool_calls,
                );
                let name = chat_function_name(namespace.as_deref(), &name);
                let arguments = serde_json::json!({ "input": input }).to_string();
                let extra_content = encrypted_content
                    .as_deref()
                    .and_then(decode_chat_extra_content);
                pending_tool_calls.push(ChatToolCall {
                    id: call_id,
                    kind: ChatToolCallKind::Function,
                    function: ChatToolCallFunction { name, arguments },
                    extra_content,
                });
            }
            ResponseItem::LocalShellCall {
                call_id: Some(call_id),
                action,
                ..
            } => {
                flush_pending_tool_output_images(
                    &mut messages,
                    &mut pending_tool_output_images,
                    &unmatched_tool_calls,
                );
                let arguments = serde_json::to_string(&action).unwrap_or_else(|_| "{}".to_string());
                pending_tool_calls.push(ChatToolCall {
                    id: call_id,
                    kind: ChatToolCallKind::Function,
                    function: ChatToolCallFunction {
                        name: "shell".to_string(),
                        arguments,
                    },
                    extra_content: None,
                });
            }
            ResponseItem::ToolSearchCall {
                call_id: Some(call_id),
                execution,
                arguments,
                ..
            } if execution == "client" => {
                flush_pending_tool_output_images(
                    &mut messages,
                    &mut pending_tool_output_images,
                    &unmatched_tool_calls,
                );
                pending_tool_calls.push(ChatToolCall {
                    id: call_id,
                    kind: ChatToolCallKind::Function,
                    function: ChatToolCallFunction {
                        name: "tool_search".to_string(),
                        arguments: arguments.to_string(),
                    },
                    extra_content: None,
                });
            }
            ResponseItem::ToolSearchOutput {
                call_id: Some(call_id),
                execution,
                tools,
                ..
            } if execution == "client" => {
                flush_pending_assistant(
                    &mut messages,
                    &mut pending_assistant_content,
                    &mut pending_tool_calls,
                    &mut pending_reasoning,
                    &mut pending_assistant_extra_content,
                    &mut unmatched_tool_calls,
                );
                promote_following_developer = false;
                messages.push(ChatMessage::Tool {
                    tool_call_id: call_id.clone(),
                    content: serde_json::to_string(&tools).unwrap_or_else(|_| "[]".to_string()),
                });
                unmatched_tool_calls.remove(&call_id);
            }
            ResponseItem::ToolSearchCall { .. } | ResponseItem::ToolSearchOutput { .. } => {}
            ResponseItem::Reasoning { content, .. } => {
                // Once the first sibling output has sealed the assistant tool-call message,
                // later reasoning cannot join it. Emitting a standalone reasoning message here
                // would split the remaining tool results from the message that carried their
                // calls, so drop it instead.
                if !unmatched_tool_calls.is_empty() && pending_tool_calls.is_empty() {
                    continue;
                }
                flush_pending_tool_output_images(
                    &mut messages,
                    &mut pending_tool_output_images,
                    &unmatched_tool_calls,
                );
                // Reasoning that arrives while a tool call is still open belongs to the same
                // assistant message as that call. Flushing here would emit the call without its
                // output and make the subsequent tool result invalid on the wire.
                if pending_tool_calls.is_empty() && pending_assistant_content.is_some() {
                    flush_pending_assistant(
                        &mut messages,
                        &mut pending_assistant_content,
                        &mut pending_tool_calls,
                        &mut pending_reasoning,
                        &mut pending_assistant_extra_content,
                        &mut unmatched_tool_calls,
                    );
                }
                if let Some(content) = content {
                    let text = content
                        .into_iter()
                        .map(|c| match c {
                            codex_protocol::models::ReasoningItemContent::ReasoningText {
                                text,
                            }
                            | codex_protocol::models::ReasoningItemContent::Text { text } => text,
                        })
                        .collect::<Vec<_>>()
                        .join("");
                    if !text.is_empty() {
                        pending_reasoning
                            .get_or_insert_with(String::new)
                            .push_str(&text);
                    }
                }
            }
            ResponseItem::Compaction {
                encrypted_content,
                internal_chat_message_metadata_passthrough: _,
                ..
            } => {
                flush_pending_assistant(
                    &mut messages,
                    &mut pending_assistant_content,
                    &mut pending_tool_calls,
                    &mut pending_reasoning,
                    &mut pending_assistant_extra_content,
                    &mut unmatched_tool_calls,
                );
                messages.push(ChatMessage::System {
                    content: encrypted_content,
                });
            }
            ResponseItem::ContextCompaction {
                encrypted_content: Some(encrypted_content),
                internal_chat_message_metadata_passthrough: _,
                ..
            } => {
                flush_pending_assistant(
                    &mut messages,
                    &mut pending_assistant_content,
                    &mut pending_tool_calls,
                    &mut pending_reasoning,
                    &mut pending_assistant_extra_content,
                    &mut unmatched_tool_calls,
                );
                messages.push(ChatMessage::System {
                    content: encrypted_content,
                });
            }
            _ => {
                flush_pending_assistant(
                    &mut messages,
                    &mut pending_assistant_content,
                    &mut pending_tool_calls,
                    &mut pending_reasoning,
                    &mut pending_assistant_extra_content,
                    &mut unmatched_tool_calls,
                );
            }
        }
    }
    flush_pending_assistant(
        &mut messages,
        &mut pending_assistant_content,
        &mut pending_tool_calls,
        &mut pending_reasoning,
        &mut pending_assistant_extra_content,
        &mut unmatched_tool_calls,
    );
    flush_pending_tool_output_images(
        &mut messages,
        &mut pending_tool_output_images,
        &unmatched_tool_calls,
    );
    validate_tool_call_history(&messages)?;
    Ok(messages)
}

fn validate_tool_call_history(messages: &[ChatMessage]) -> Result<(), ApiError> {
    let mut seen_tool_calls = HashSet::new();
    let mut pending_tool_calls: Vec<String> = Vec::new();
    let mut pending_assistant_index: Option<usize> = None;

    for (message_index, message) in messages.iter().enumerate() {
        match message {
            ChatMessage::Assistant { tool_calls, .. } if !tool_calls.is_empty() => {
                if !pending_tool_calls.is_empty() {
                    return Err(invalid_chat_tool_history(format!(
                        "assistant message at index {assistant_index} has tool calls without matching tool outputs before message index {message_index}",
                        assistant_index = pending_assistant_index.unwrap_or(message_index)
                    )));
                }

                for tool_call in tool_calls {
                    if tool_call.id.is_empty() {
                        return Err(invalid_chat_tool_history(format!(
                            "assistant tool call at message index {message_index} has an empty id"
                        )));
                    }
                    if !seen_tool_calls.insert(tool_call.id.clone()) {
                        return Err(invalid_chat_tool_history(format!(
                            "duplicate assistant tool call id '{}' at message index {message_index}",
                            tool_call.id
                        )));
                    }
                    pending_tool_calls.push(tool_call.id.clone());
                }
                pending_assistant_index = Some(message_index);
            }
            ChatMessage::Tool { tool_call_id, .. } => {
                if tool_call_id.is_empty() {
                    return Err(invalid_chat_tool_history(format!(
                        "tool message at index {message_index} has an empty tool_call_id"
                    )));
                }

                if pending_tool_calls.is_empty() {
                    return Err(invalid_chat_tool_history(format!(
                        "tool message at index {message_index} references '{tool_call_id}' without a preceding assistant tool call"
                    )));
                }

                let Some(position) = pending_tool_calls
                    .iter()
                    .position(|pending_id| pending_id == tool_call_id)
                else {
                    return Err(invalid_chat_tool_history(format!(
                        "tool message at index {message_index} references '{tool_call_id}' but expected one of [{}]",
                        pending_tool_calls.join(", ")
                    )));
                };

                pending_tool_calls.remove(position);
                if pending_tool_calls.is_empty() {
                    pending_assistant_index = None;
                    // Tool-call ids only need to be unique within the message that carries the
                    // calls. OpenAI-compatible providers may reuse short ids on later turns.
                    seen_tool_calls.clear();
                }
            }
            _ => {
                if !pending_tool_calls.is_empty() {
                    return Err(invalid_chat_tool_history(format!(
                        "assistant message at index {assistant_index} has tool calls without matching tool outputs before message index {message_index}",
                        assistant_index = pending_assistant_index.unwrap_or(message_index)
                    )));
                }
            }
        }
    }

    if !pending_tool_calls.is_empty() {
        return Err(invalid_chat_tool_history(format!(
            "assistant message at index {assistant_index} has tool calls without matching tool outputs",
            assistant_index = pending_assistant_index.unwrap_or(messages.len())
        )));
    }

    Ok(())
}

fn invalid_chat_tool_history(message: String) -> ApiError {
    ApiError::InvalidRequest {
        message: format!("invalid chat tool call history: {message}"),
    }
}

impl ChatContent {
    fn into_text(self) -> String {
        match self {
            Self::Text(text) => text,
            Self::Parts(parts) => parts
                .into_iter()
                .filter_map(|part| match part {
                    ChatContentPart::Text { text } => Some(text),
                    ChatContentPart::ImageUrl { .. } => None,
                })
                .collect::<Vec<_>>()
                .join("\n"),
        }
    }
}

fn flush_pending_assistant(
    messages: &mut Vec<ChatMessage>,
    pending_assistant_content: &mut Option<String>,
    pending_tool_calls: &mut Vec<ChatToolCall>,
    pending_reasoning: &mut Option<String>,
    pending_assistant_extra_content: &mut Option<Value>,
    unmatched_tool_calls: &mut HashSet<String>,
) {
    if pending_tool_calls.is_empty()
        && pending_reasoning.is_none()
        && pending_assistant_content.is_none()
    {
        *pending_assistant_extra_content = None;
        return;
    }
    unmatched_tool_calls.extend(pending_tool_calls.iter().map(|call| call.id.clone()));
    messages.push(ChatMessage::Assistant {
        content: pending_assistant_content.take().unwrap_or_default(),
        reasoning_content: pending_reasoning.take(),
        tool_calls: std::mem::take(pending_tool_calls),
        extra_content: pending_assistant_extra_content.take(),
    });
}

fn flush_pending_tool_output_images(
    messages: &mut Vec<ChatMessage>,
    pending_tool_output_images: &mut Vec<ChatContentPart>,
    unmatched_tool_calls: &HashSet<String>,
) {
    if pending_tool_output_images.is_empty() || !unmatched_tool_calls.is_empty() {
        return;
    }
    messages.push(ChatMessage::User {
        content: ChatContent::Parts(std::mem::take(pending_tool_output_images)),
    });
}

fn chat_content_from_items(content: Vec<ContentItem>) -> ChatContent {
    let mut parts = Vec::new();
    for item in content {
        match item {
            ContentItem::InputText { text } | ContentItem::OutputText { text, .. } => {
                parts.push(ChatContentPart::Text { text });
            }
            ContentItem::InputImage { image, detail } => {
                // The Chat Completions API only accepts inline image URLs.
                if let ImageReference::Inline { image_url } = image {
                    parts.push(ChatContentPart::ImageUrl {
                        image_url: ChatImageUrl {
                            url: image_url.to_string(),
                            detail,
                        },
                    });
                }
            }
            ContentItem::InputAudio { .. } => {}
        }
    }

    if parts.len() == 1
        && let ChatContentPart::Text { text } = &parts[0]
    {
        return ChatContent::Text(text.clone());
    }
    ChatContent::Parts(parts)
}

fn function_output_to_chat_content(
    output: FunctionCallOutputBody,
) -> (String, Vec<ChatContentPart>) {
    let items = match output {
        FunctionCallOutputBody::Text(text) => return (text, Vec::new()),
        FunctionCallOutputBody::ContentItems(items) => items,
    };

    let mut text = Vec::new();
    let mut images = Vec::new();
    for item in items {
        match item {
            FunctionCallOutputContentItem::InputText { text: item_text } => text.push(item_text),
            FunctionCallOutputContentItem::InputImage { image, detail } => {
                // The Chat Completions API only accepts inline image URLs.
                if let ImageReference::Inline { image_url } = image {
                    images.push(ChatContentPart::ImageUrl {
                        image_url: ChatImageUrl {
                            url: image_url.to_string(),
                            detail,
                        },
                    });
                }
            }
            FunctionCallOutputContentItem::InputAudio { .. }
            | FunctionCallOutputContentItem::EncryptedContent { .. } => {}
        }
    }
    let content = if text.is_empty() && !images.is_empty() {
        "Image output is included in the following user message.".to_string()
    } else {
        text.join("\n")
    };
    (content, images)
}

fn push_chat_text_part(parts: &mut Vec<ChatContentPart>, text: String) {
    if let Some(ChatContentPart::Text { text: current }) = parts.last_mut() {
        if !current.is_empty() {
            current.push('\n');
        }
        current.push_str(&text);
    } else {
        parts.push(ChatContentPart::Text { text });
    }
}

fn standalone_function_output_to_chat_content(
    name: Option<String>,
    output: FunctionCallOutputBody,
) -> ChatContent {
    let name = name
        .as_deref()
        .filter(|name| !name.is_empty())
        .unwrap_or("untrusted_content");
    let items = match output {
        FunctionCallOutputBody::Text(content) => {
            return ChatContent::Text(format!("<external_{name}>\n{content}\n</external_{name}>"));
        }
        FunctionCallOutputBody::ContentItems(items) => items,
    };

    let mut parts = Vec::new();
    push_chat_text_part(&mut parts, format!("<external_{name}>"));
    for item in items {
        match item {
            FunctionCallOutputContentItem::InputText { text } => {
                push_chat_text_part(&mut parts, text);
            }
            FunctionCallOutputContentItem::InputImage { image, detail } => {
                if let ImageReference::Inline { image_url } = image {
                    parts.push(ChatContentPart::ImageUrl {
                        image_url: ChatImageUrl {
                            url: image_url.to_string(),
                            detail,
                        },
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
    push_chat_text_part(&mut parts, format!("</external_{name}>"));
    if let [ChatContentPart::Text { text }] = parts.as_slice() {
        return ChatContent::Text(text.clone());
    }
    ChatContent::Parts(parts)
}

fn chat_tools_from_responses_tools(
    tools: Vec<Value>,
    tool_names: &mut ChatToolNameMap,
) -> Result<Vec<ChatTool>, ApiError> {
    let mut converted = Vec::new();
    for tool in tools {
        match serde_json::from_value::<ResponsesTool>(tool) {
            Ok(ResponsesTool::Function(tool)) => {
                converted.push(chat_function_tool(tool, None, tool_names)?);
            }
            Ok(ResponsesTool::Namespace(namespace)) => {
                for tool in namespace.tools {
                    match tool {
                        ResponsesNamespaceToolItem::Function(tool) => {
                            converted.push(chat_function_tool(
                                tool,
                                Some(&namespace.name),
                                tool_names,
                            )?);
                        }
                        ResponsesNamespaceToolItem::Custom(tool) => {
                            converted.push(chat_custom_tool(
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
                converted.push(chat_custom_tool(tool, None, tool_names)?);
            }
            Ok(ResponsesTool::ToolSearch(tool)) => {
                converted.push(chat_function_tool(
                    ResponsesFunctionTool {
                        name: "tool_search".to_string(),
                        description: tool.description,
                        parameters: tool.parameters.or_else(|| {
                            Some(serde_json::json!({"type": "object", "properties": {}}))
                        }),
                        strict: None,
                    },
                    None,
                    tool_names,
                )?);
            }
            Ok(ResponsesTool::Unknown) => {}
            Err(err) => {
                return Err(ApiError::Stream(format!("invalid chat tool object: {err}")));
            }
        }
    }
    Ok(converted)
}

fn chat_function_tool(
    tool: ResponsesFunctionTool,
    namespace: Option<&str>,
    tool_names: &mut ChatToolNameMap,
) -> Result<ChatTool, ApiError> {
    let chat_name = chat_function_name(namespace, &tool.name);
    insert_tool_name_mapping(
        tool_names,
        chat_name.clone(),
        ChatToolName {
            namespace: namespace.map(str::to_string),
            name: tool.name,
            custom: false,
        },
    )?;
    Ok(ChatTool {
        kind: ChatToolKind::Function,
        function: ChatFunctionTool {
            name: chat_name,
            description: tool.description,
            parameters: tool.parameters,
            strict: tool.strict,
        },
    })
}

fn chat_custom_tool(
    tool: ResponsesCustomTool,
    namespace: Option<&str>,
    tool_names: &mut ChatToolNameMap,
) -> Result<ChatTool, ApiError> {
    let chat_name = chat_function_name(namespace, &tool.name);
    let input_description = custom_tool_input_description(&tool.name);
    insert_tool_name_mapping(
        tool_names,
        chat_name.clone(),
        ChatToolName {
            namespace: namespace.map(str::to_string),
            name: tool.name,
            custom: true,
        },
    )?;
    Ok(ChatTool {
        kind: ChatToolKind::Function,
        function: ChatFunctionTool {
            name: chat_name,
            description: tool.description,
            parameters: Some(serde_json::json!({
                "type": "object",
                "properties": {
                    "input": {
                        "type": "string",
                        "description": input_description
                    }
                },
                "required": ["input"],
                "additionalProperties": false
            })),
            strict: Some(true),
        },
    })
}

fn custom_tool_input_description(name: &str) -> &'static str {
    if name == "apply_patch" {
        "Raw apply_patch patch text. Do not wrap it in JSON. It must start with `*** Begin Patch`, use only `*** Add File:`, `*** Delete File:`, or `*** Update File:` hunks, and end with `*** End Patch`."
    } else if name == "exec" {
        "Raw JavaScript source for the exec tool. Put the source in this `input` string; do not send a `{\"cmd\": ...}` object."
    } else {
        "Raw input for the custom tool."
    }
}

fn chat_function_name(namespace: Option<&str>, name: &str) -> String {
    match namespace {
        Some(namespace) if namespace.ends_with('_') || name.starts_with('_') => {
            format!("{namespace}{name}")
        }
        Some(namespace) => format!("{namespace}_{name}"),
        None => name.to_string(),
    }
}

fn insert_tool_name_mapping(
    tool_names: &mut ChatToolNameMap,
    chat_name: String,
    tool_name: ChatToolName,
) -> Result<(), ApiError> {
    if let Some(existing) = tool_names.get(&chat_name)
        && existing != &tool_name
    {
        return Err(ApiError::Stream(format!(
            "duplicate chat tool name after namespace encoding: {chat_name}"
        )));
    }
    tool_names.insert(chat_name, tool_name);
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::ResponsesApiTools;
    use crate::common::Reasoning;
    use crate::common::ResponsesApiRequest;
    use codex_protocol::models::FunctionCallOutputPayload;
    use codex_protocol::openai_models::ReasoningEffort;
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
            model: "qwen".to_string(),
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
        chat_body_from_responses_request(request, None)
            .expect("chat body should convert")
            .body
    }

    fn chat_body_error(input: Vec<ResponseItem>) -> String {
        match chat_body_from_responses_request(request(input, Vec::new()), None) {
            Ok(_) => panic!("chat body should fail"),
            Err(ApiError::InvalidRequest { message }) => message,
            Err(err) => panic!("unexpected error: {err}"),
        }
    }

    fn function_call(call_id: &str, name: &str) -> ResponseItem {
        ResponseItem::FunctionCall {
            encrypted_content: None,
            status: None,
            id: None,
            name: name.to_string(),
            namespace: None,
            arguments: "{}".to_string(),
            encrypted_function_args: None,
            call_id: call_id.to_string(),
            internal_chat_message_metadata_passthrough: None,
        }
    }

    fn function_call_output(call_id: &str) -> ResponseItem {
        ResponseItem::FunctionCallOutput {
            call_id: Some(call_id.to_string()),
            name: None,
            namespace: None,
            output: FunctionCallOutputPayload::from_text("ok".to_string()),
            internal_chat_message_metadata_passthrough: None,
            id: None,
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

    fn function_call_output_with_image(call_id: &str) -> ResponseItem {
        ResponseItem::FunctionCallOutput {
            call_id: Some(call_id.to_string()),
            name: None,
            namespace: None,
            output: FunctionCallOutputPayload::from_content_items(vec![
                FunctionCallOutputContentItem::InputImage {
                    image: ImageReference::Inline {
                        image_url: Arc::from("data:image/png;base64,aGVsbG8="),
                    },
                    detail: Some(ImageDetail::Low),
                },
            ]),
            internal_chat_message_metadata_passthrough: None,
            id: None,
        }
    }

    #[test]
    fn converts_text_messages_and_tool_outputs() {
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
                    arguments: "{\"cmd\":\"printf ok\"}".to_string(),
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
            body["messages"],
            json!([
                {"role": "system", "content": "system prompt"},
                {"role": "user", "content": "hello"},
                {
                    "role": "assistant",
                    "content": "",
                    "tool_calls": [{
                        "id": "call-1",
                        "type": "function",
                        "function": {
                            "name": "shell",
                            "arguments": "{\"cmd\":\"printf ok\"}"
                        }
                    }]
                },
                {"role": "tool", "tool_call_id": "call-1", "content": "ok"},
            ])
        );
        assert_eq!(body["stream"], true);
        assert_eq!(body["stream_options"], json!({"include_usage": true}));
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
                {"role": "system", "content": "system prompt"},
                {
                    "role": "user",
                    "content": "<external_workflow_child_3_task_part_0001_of_0001>\nAnalyze the assigned batch.\n</external_workflow_child_3_task_part_0001_of_0001>"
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
                {"role": "system", "content": "system prompt"},
                {
                    "role": "user",
                    "content": [
                        {"type": "text", "text": "<external_context>\nbefore"},
                        {
                            "type": "image_url",
                            "image_url": {
                                "url": "data:image/png;base64,aGVsbG8=",
                                "detail": "low"
                            }
                        },
                        {"type": "text", "text": "after\n</external_context>"}
                    ]
                },
            ])
        );
    }

    #[test]
    fn accepts_partial_parallel_batch_after_late_outputs_are_moved() {
        let body = body_from(request(
            vec![
                function_call("call-a", "exec"),
                function_call("call-b", "exec"),
                function_call("call-c", "exec_command"),
                function_call_output("call-c"),
                function_call_output("call-a"),
                function_call_output("call-b"),
                ResponseItem::Reasoning {
                    id: None,
                    summary: Vec::new(),
                    content: Some(vec![
                        codex_protocol::models::ReasoningItemContent::ReasoningText {
                            text: "continued".to_string(),
                        },
                    ]),
                    encrypted_content: None,
                    internal_chat_message_metadata_passthrough: None,
                },
                function_call("call-d", "exec_command"),
                function_call_output("call-d"),
            ],
            Vec::new(),
        ));

        let messages = body["messages"].as_array().expect("messages");
        assert_eq!(messages.len(), 7);
        assert_eq!(
            messages[1]["tool_calls"].as_array().expect("calls").len(),
            3
        );
        assert_eq!(messages[2]["tool_call_id"], "call-c");
        assert_eq!(messages[3]["tool_call_id"], "call-a");
        assert_eq!(messages[4]["tool_call_id"], "call-b");
        assert_eq!(messages[5]["tool_calls"][0]["id"], "call-d");
        assert_eq!(messages[6]["tool_call_id"], "call-d");
    }

    #[test]
    fn accepts_reasoning_between_a_tool_call_and_its_output() {
        let body = body_from(request(
            vec![
                function_call("call-a", "exec_command"),
                ResponseItem::Reasoning {
                    id: None,
                    summary: Vec::new(),
                    content: Some(vec![
                        codex_protocol::models::ReasoningItemContent::ReasoningText {
                            text: "waiting".to_string(),
                        },
                    ]),
                    encrypted_content: None,
                    internal_chat_message_metadata_passthrough: None,
                },
                function_call_output("call-a"),
            ],
            Vec::new(),
        ));

        let messages = body["messages"].as_array().expect("messages");
        assert_eq!(messages.len(), 3);
        assert_eq!(messages[1]["tool_calls"][0]["id"], "call-a");
        assert_eq!(messages[2]["tool_call_id"], "call-a");
    }

    #[test]
    fn marks_custom_tools_in_the_response_name_map() {
        let request_body = chat_body_from_responses_request(
            request(
                Vec::new(),
                vec![json!({
                    "type": "custom",
                    "name": "exec",
                    "description": "Run JavaScript code."
                })],
            ),
            None,
        )
        .expect("chat body should convert");

        assert_eq!(
            request_body.tool_names.get("exec"),
            Some(&ChatToolName {
                namespace: None,
                name: "exec".to_string(),
                custom: true,
            })
        );
    }

    #[test]
    fn defers_tool_output_images_until_sibling_calls_close() {
        let body = body_from(request(
            vec![
                function_call("call-a", "view_image"),
                function_call("call-b", "exec_command"),
                function_call_output_with_image("call-a"),
                ResponseItem::Reasoning {
                    id: None,
                    summary: Vec::new(),
                    content: Some(vec![
                        codex_protocol::models::ReasoningItemContent::ReasoningText {
                            text: "still waiting".to_string(),
                        },
                    ]),
                    encrypted_content: None,
                    internal_chat_message_metadata_passthrough: None,
                },
                function_call_output("call-b"),
            ],
            Vec::new(),
        ));

        let messages = body["messages"].as_array().expect("messages");
        assert_eq!(messages.len(), 5);
        assert_eq!(
            messages[1]["tool_calls"].as_array().expect("calls").len(),
            2
        );
        assert_eq!(messages[2]["tool_call_id"], "call-a");
        assert_eq!(messages[3]["tool_call_id"], "call-b");
        assert_eq!(messages[4]["role"], "user");
    }

    #[test]
    fn converts_function_tools() {
        let request_body = chat_body_from_responses_request(
            request(
                Vec::new(),
                vec![json!({
                    "type": "function",
                    "name": "shell",
                    "description": "run",
                    "strict": false,
                    "parameters": {"type": "object"}
                })],
            ),
            None,
        )
        .expect("chat body should convert");
        let body = request_body.body;

        assert_eq!(
            body["tools"],
            json!([{
                "type": "function",
                "function": {
                    "name": "shell",
                    "description": "run",
                    "strict": false,
                    "parameters": {"type": "object"}
                }
            }])
        );
        assert_eq!(body["tool_choice"], "auto");
        assert_eq!(body["parallel_tool_calls"], false);
        assert_eq!(
            request_body.tool_names.get("shell"),
            Some(&ChatToolName {
                namespace: None,
                name: "shell".to_string(),
                custom: false,
            })
        );
    }

    #[test]
    fn converts_namespace_tools_with_reversible_chat_names() {
        let request_body = chat_body_from_responses_request(
            request(
                Vec::new(),
                vec![json!({
                    "type": "namespace",
                    "name": "mcp__calendar__",
                    "description": "calendar tools",
                    "tools": [{
                        "type": "function",
                        "name": "lookup_order",
                        "description": "lookup",
                        "strict": false,
                        "parameters": {"type": "object"}
                    }]
                })],
            ),
            None,
        )
        .expect("chat body should convert");
        let body = request_body.body;

        assert_eq!(
            body["tools"],
            json!([{
                "type": "function",
                "function": {
                    "name": "mcp__calendar__lookup_order",
                    "description": "lookup",
                    "strict": false,
                    "parameters": {"type": "object"}
                }
            }])
        );
        assert_eq!(
            request_body.tool_names.get("mcp__calendar__lookup_order"),
            Some(&ChatToolName {
                namespace: Some("mcp__calendar__".to_string()),
                name: "lookup_order".to_string(),
                custom: false,
            })
        );
    }

    #[test]
    fn converts_parallel_tool_calls_flag() {
        let mut request = request(
            Vec::new(),
            vec![json!({
                "type": "function",
                "name": "shell",
                "parameters": {"type": "object"}
            })],
        );
        request.parallel_tool_calls = true;

        let body = body_from(request);

        assert_eq!(body["parallel_tool_calls"], true);
    }

    #[test]
    fn coalesces_consecutive_function_calls_into_one_assistant_message() {
        let body = body_from(request(
            vec![
                ResponseItem::FunctionCall {
                    encrypted_content: None,
                    status: None,
                    id: None,
                    name: "shell".to_string(),
                    namespace: None,
                    arguments: "{\"cmd\":\"printf alpha\"}".to_string(),
                    encrypted_function_args: None,
                    call_id: "call-alpha".to_string(),
                    internal_chat_message_metadata_passthrough: None,
                },
                ResponseItem::FunctionCall {
                    encrypted_content: None,
                    status: None,
                    id: None,
                    name: "shell".to_string(),
                    namespace: None,
                    arguments: "{\"cmd\":\"printf beta\"}".to_string(),
                    encrypted_function_args: None,
                    call_id: "call-beta".to_string(),
                    internal_chat_message_metadata_passthrough: None,
                },
                ResponseItem::FunctionCallOutput {
                    call_id: Some("call-alpha".to_string()),
                    name: None,
                    namespace: None,
                    output: FunctionCallOutputPayload::from_text("alpha".to_string()),
                    internal_chat_message_metadata_passthrough: None,
                    id: None,
                },
                ResponseItem::Other,
                ResponseItem::FunctionCallOutput {
                    call_id: Some("call-beta".to_string()),
                    name: None,
                    namespace: None,
                    output: FunctionCallOutputPayload::from_text("beta".to_string()),
                    internal_chat_message_metadata_passthrough: None,
                    id: None,
                },
            ],
            Vec::new(),
        ));

        assert_eq!(
            body["messages"],
            json!([
                {"role": "system", "content": "system prompt"},
                {
                    "role": "assistant",
                    "content": "",
                    "tool_calls": [
                        {
                            "id": "call-alpha",
                            "type": "function",
                            "function": {
                                "name": "shell",
                                "arguments": "{\"cmd\":\"printf alpha\"}"
                            }
                        },
                        {
                            "id": "call-beta",
                            "type": "function",
                            "function": {
                                "name": "shell",
                                "arguments": "{\"cmd\":\"printf beta\"}"
                            }
                        }
                    ]
                },
                {"role": "tool", "tool_call_id": "call-alpha", "content": "alpha"},
                {"role": "tool", "tool_call_id": "call-beta", "content": "beta"},
            ])
        );
    }

    #[test]
    fn preserves_images_after_parallel_tool_outputs() {
        let body = body_from(request(
            vec![
                ResponseItem::FunctionCall {
                    encrypted_content: None,
                    status: None,
                    id: None,
                    name: "read_first".to_string(),
                    namespace: None,
                    arguments: "{}".to_string(),
                    encrypted_function_args: None,
                    call_id: "call-alpha".to_string(),
                    internal_chat_message_metadata_passthrough: None,
                },
                ResponseItem::FunctionCall {
                    encrypted_content: None,
                    status: None,
                    id: None,
                    name: "read_second".to_string(),
                    namespace: None,
                    arguments: "{}".to_string(),
                    encrypted_function_args: None,
                    call_id: "call-beta".to_string(),
                    internal_chat_message_metadata_passthrough: None,
                },
                ResponseItem::FunctionCallOutput {
                    call_id: Some("call-alpha".to_string()),
                    name: None,
                    namespace: None,
                    output: FunctionCallOutputPayload::from_content_items(vec![
                        FunctionCallOutputContentItem::InputText {
                            text: "first image".to_string(),
                        },
                        FunctionCallOutputContentItem::InputImage {
                            image: ImageReference::Inline {
                                image_url: Arc::from("data:image/png;base64,alpha"),
                            },
                            detail: Some(ImageDetail::High),
                        },
                    ]),
                    internal_chat_message_metadata_passthrough: None,
                    id: None,
                },
                ResponseItem::FunctionCallOutput {
                    call_id: Some("call-beta".to_string()),
                    name: None,
                    namespace: None,
                    output: FunctionCallOutputPayload::from_content_items(vec![
                        FunctionCallOutputContentItem::InputImage {
                            image: ImageReference::Inline {
                                image_url: Arc::from("data:image/png;base64,beta"),
                            },
                            detail: None,
                        },
                    ]),
                    internal_chat_message_metadata_passthrough: None,
                    id: None,
                },
            ],
            Vec::new(),
        ));

        assert_eq!(
            body["messages"],
            json!([
                {"role": "system", "content": "system prompt"},
                {
                    "role": "assistant",
                    "content": "",
                    "tool_calls": [
                        {
                            "id": "call-alpha",
                            "type": "function",
                            "function": {"name": "read_first", "arguments": "{}"}
                        },
                        {
                            "id": "call-beta",
                            "type": "function",
                            "function": {"name": "read_second", "arguments": "{}"}
                        }
                    ]
                },
                {"role": "tool", "tool_call_id": "call-alpha", "content": "first image"},
                {
                    "role": "tool",
                    "tool_call_id": "call-beta",
                    "content": "Image output is included in the following user message."
                },
                {
                    "role": "user",
                    "content": [
                        {"type": "text", "text": "Images returned by tool call `call-alpha`:"},
                        {
                            "type": "image_url",
                            "image_url": {"url": "data:image/png;base64,alpha", "detail": "high"}
                        },
                        {"type": "text", "text": "Images returned by tool call `call-beta`:"},
                        {
                            "type": "image_url",
                            "image_url": {"url": "data:image/png;base64,beta"}
                        }
                    ]
                }
            ])
        );
    }

    #[test]
    fn encodes_namespaced_function_call_history() {
        let body = body_from(request(
            vec![
                ResponseItem::FunctionCall {
                    encrypted_content: None,
                    status: None,
                    id: None,
                    name: "lookup_order".to_string(),
                    namespace: Some("mcp__calendar__".to_string()),
                    arguments: "{\"id\":\"ord_123\"}".to_string(),
                    encrypted_function_args: None,
                    call_id: "call-namespace".to_string(),
                    internal_chat_message_metadata_passthrough: None,
                },
                ResponseItem::FunctionCallOutput {
                    call_id: Some("call-namespace".to_string()),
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
            body["messages"],
            json!([
                {"role": "system", "content": "system prompt"},
                {
                    "role": "assistant",
                    "content": "",
                    "tool_calls": [{
                        "id": "call-namespace",
                        "type": "function",
                        "function": {
                            "name": "mcp__calendar__lookup_order",
                            "arguments": "{\"id\":\"ord_123\"}"
                        }
                    }]
                },
                {"role": "tool", "tool_call_id": "call-namespace", "content": "ok"},
            ])
        );
    }

    #[test]
    fn rejects_empty_tool_call_ids() {
        let message = chat_body_error(vec![
            ResponseItem::FunctionCall {
                encrypted_content: None,
                status: None,
                id: None,
                name: "shell".to_string(),
                namespace: None,
                arguments: "{\"cmd\":\"ls\"}".to_string(),
                encrypted_function_args: None,
                call_id: String::new(),
                internal_chat_message_metadata_passthrough: None,
            },
            ResponseItem::FunctionCallOutput {
                call_id: Some(String::new()),
                name: None,
                namespace: None,
                output: FunctionCallOutputPayload::from_text("ok".to_string()),
                internal_chat_message_metadata_passthrough: None,
                id: None,
            },
        ]);

        assert_eq!(
            message,
            "invalid chat tool call history: assistant tool call at message index 1 has an empty id"
        );
    }

    #[test]
    fn rejects_tool_outputs_without_preceding_tool_calls() {
        let message = chat_body_error(vec![ResponseItem::FunctionCallOutput {
            call_id: Some("call-orphan".to_string()),
            name: None,
            namespace: None,
            output: FunctionCallOutputPayload::from_text("ok".to_string()),
            internal_chat_message_metadata_passthrough: None,
            id: None,
        }]);

        assert_eq!(
            message,
            "invalid chat tool call history: tool message at index 1 references 'call-orphan' without a preceding assistant tool call"
        );
    }

    #[test]
    fn rejects_mismatched_tool_outputs() {
        let message = chat_body_error(vec![
            ResponseItem::FunctionCall {
                encrypted_content: None,
                status: None,
                id: None,
                name: "shell".to_string(),
                namespace: None,
                arguments: "{\"cmd\":\"ls\"}".to_string(),
                encrypted_function_args: None,
                call_id: "call-a".to_string(),
                internal_chat_message_metadata_passthrough: None,
            },
            ResponseItem::FunctionCallOutput {
                call_id: Some("call-b".to_string()),
                name: None,
                namespace: None,
                output: FunctionCallOutputPayload::from_text("ok".to_string()),
                internal_chat_message_metadata_passthrough: None,
                id: None,
            },
        ]);

        assert_eq!(
            message,
            "invalid chat tool call history: tool message at index 2 references 'call-b' but expected one of [call-a]"
        );
    }

    #[test]
    fn allows_reused_tool_call_ids_after_the_previous_batch_closes() {
        let body = body_from(request(
            vec![
                ResponseItem::FunctionCall {
                    encrypted_content: None,
                    status: None,
                    id: None,
                    name: "shell".to_string(),
                    namespace: None,
                    arguments: "{\"cmd\":\"printf one\"}".to_string(),
                    encrypted_function_args: None,
                    call_id: "call-dup".to_string(),
                    internal_chat_message_metadata_passthrough: None,
                },
                ResponseItem::FunctionCallOutput {
                    call_id: Some("call-dup".to_string()),
                    name: None,
                    namespace: None,
                    output: FunctionCallOutputPayload::from_text("one".to_string()),
                    internal_chat_message_metadata_passthrough: None,
                    id: None,
                },
                ResponseItem::FunctionCall {
                    encrypted_content: None,
                    status: None,
                    id: None,
                    name: "shell".to_string(),
                    namespace: None,
                    arguments: "{\"cmd\":\"printf two\"}".to_string(),
                    encrypted_function_args: None,
                    call_id: "call-dup".to_string(),
                    internal_chat_message_metadata_passthrough: None,
                },
                ResponseItem::FunctionCallOutput {
                    call_id: Some("call-dup".to_string()),
                    name: None,
                    namespace: None,
                    output: FunctionCallOutputPayload::from_text("two".to_string()),
                    internal_chat_message_metadata_passthrough: None,
                    id: None,
                },
            ],
            Vec::new(),
        ));

        assert_eq!(
            body["messages"],
            json!([
                {"role": "system", "content": "system prompt"},
                {
                    "role": "assistant",
                    "content": "",
                    "tool_calls": [{
                        "id": "call-dup",
                        "type": "function",
                        "function": {
                            "name": "shell",
                            "arguments": "{\"cmd\":\"printf one\"}"
                        }
                    }]
                },
                {"role": "tool", "tool_call_id": "call-dup", "content": "one"},
                {
                    "role": "assistant",
                    "content": "",
                    "tool_calls": [{
                        "id": "call-dup",
                        "type": "function",
                        "function": {
                            "name": "shell",
                            "arguments": "{\"cmd\":\"printf two\"}"
                        }
                    }]
                },
                {"role": "tool", "tool_call_id": "call-dup", "content": "two"},
            ])
        );
    }

    #[test]
    fn rejects_duplicate_tool_call_ids_within_one_batch() {
        let message = chat_body_error(vec![
            ResponseItem::FunctionCall {
                encrypted_content: None,
                status: None,
                id: None,
                name: "shell".to_string(),
                namespace: None,
                arguments: "{\"cmd\":\"printf one\"}".to_string(),
                encrypted_function_args: None,
                call_id: "call-dup".to_string(),
                internal_chat_message_metadata_passthrough: None,
            },
            ResponseItem::FunctionCall {
                encrypted_content: None,
                status: None,
                id: None,
                name: "shell".to_string(),
                namespace: None,
                arguments: "{\"cmd\":\"printf two\"}".to_string(),
                encrypted_function_args: None,
                call_id: "call-dup".to_string(),
                internal_chat_message_metadata_passthrough: None,
            },
            ResponseItem::FunctionCallOutput {
                call_id: Some("call-dup".to_string()),
                name: None,
                namespace: None,
                output: FunctionCallOutputPayload::from_text("one".to_string()),
                internal_chat_message_metadata_passthrough: None,
                id: None,
            },
        ]);

        assert_eq!(
            message,
            "invalid chat tool call history: duplicate assistant tool call id 'call-dup' at message index 1"
        );
    }

    #[test]
    fn rejects_tool_calls_without_outputs() {
        let message = chat_body_error(vec![ResponseItem::FunctionCall {
            encrypted_content: None,
            status: None,
            id: None,
            name: "shell".to_string(),
            namespace: None,
            arguments: "{\"cmd\":\"ls\"}".to_string(),
            encrypted_function_args: None,
            call_id: "call-pending".to_string(),
            internal_chat_message_metadata_passthrough: None,
        }]);

        assert_eq!(
            message,
            "invalid chat tool call history: assistant message at index 1 has tool calls without matching tool outputs"
        );
    }

    #[test]
    fn preserves_custom_tool_call_history() {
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
                    call_id: "call-custom".to_string(),
                    name: Some("apply_patch".to_string()),
                    output: FunctionCallOutputPayload::from_text("ok".to_string()),
                    internal_chat_message_metadata_passthrough: None,
                    id: None,
                },
            ],
            Vec::new(),
        ));

        assert_eq!(
            body["messages"],
            json!([
                {"role": "system", "content": "system prompt"},
                {
                    "role": "assistant",
                    "content": "",
                    "tool_calls": [{
                        "id": "call-custom",
                        "type": "function",
                        "function": {
                            "name": "apply_patch",
                            "arguments": "{\"input\":\"*** Begin Patch\\n*** End Patch\"}"
                        }
                    }]
                },
                {"role": "tool", "tool_call_id": "call-custom", "content": "ok"},
            ])
        );
    }

    #[test]
    fn converts_custom_tools_to_function_tools() {
        let body = body_from(request(
            Vec::new(),
            vec![json!({
                "type": "custom",
                "name": "apply_patch",
                "description": "patch",
                "format": {"type": "grammar", "syntax": "lark", "definition": "start: /x/"}
            })],
        ));

        assert_eq!(
            body["tools"],
            json!([{
                "type": "function",
                "function": {
                    "name": "apply_patch",
                    "description": "patch",
                    "parameters": {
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
                    "strict": true
                }
            }])
        );
    }

    #[test]
    fn converts_compaction_items_to_system_messages() {
        let body = body_from(request(
            vec![
                ResponseItem::Compaction {
                    encrypted_content: "compact summary".to_string(),
                    internal_chat_message_metadata_passthrough: None,
                    id: None,
                },
                ResponseItem::ContextCompaction {
                    encrypted_content: Some("context compact summary".to_string()),
                    internal_chat_message_metadata_passthrough: None,
                    id: None,
                },
                ResponseItem::ContextCompaction {
                    encrypted_content: None,
                    internal_chat_message_metadata_passthrough: None,
                    id: None,
                },
            ],
            Vec::new(),
        ));

        assert_eq!(
            body["messages"],
            json!([
                {"role": "system", "content": "system prompt"},
                {"role": "system", "content": "compact summary"},
                {"role": "system", "content": "context compact summary"},
            ])
        );
    }

    fn request_with_effort(effort: ReasoningEffort) -> ResponsesApiRequest {
        let mut request = request(Vec::new(), Vec::new());
        request.reasoning = Some(Reasoning {
            effort: Some(effort),
            summary: None,
            context: None,
        });
        request
    }

    #[test]
    fn chat_body_carries_only_an_effort_providers_can_read() {
        let body = body_from(request_with_effort(ReasoningEffort::XHigh));
        assert_eq!(body[chat_body::REASONING_EFFORT_KEY], json!("high"));

        let body = body_from(request_with_effort(ReasoningEffort::None));
        assert!(
            body.get(chat_body::REASONING_EFFORT_KEY).is_none(),
            "an effort with no chat meaning must be omitted, not sent: {body}"
        );

        let body = body_from(request(Vec::new(), Vec::new()));
        assert!(body.get(chat_body::REASONING_EFFORT_KEY).is_none());
    }

    #[test]
    fn a_catalog_effort_wins_over_the_projected_one() {
        // Runs the same sequence `stream_request` does: build the body, then finalize it
        // with both `extra_body` layers.
        let mut request = request_with_effort(ReasoningEffort::High);
        request.extra_body =
            HashMap::from([(chat_body::REASONING_EFFORT_KEY.to_string(), json!("xhigh"))]);
        let mut request_body = chat_body_from_responses_request(request, None).unwrap();

        chat_body::finalize_chat_body(
            &mut request_body.body,
            &HashMap::new(),
            &request_body.extra_body,
        )
        .unwrap();

        assert_eq!(
            request_body.body[chat_body::REASONING_EFFORT_KEY],
            json!("xhigh"),
            "a catalog that declares the exact wire value keeps its fidelity"
        );
    }

    #[test]
    fn a_catalog_thinking_budget_drops_the_projected_effort() {
        let mut request = request_with_effort(ReasoningEffort::High);
        request.extra_body =
            HashMap::from([(chat_body::THINKING_BUDGET_KEY.to_string(), json!(262_144))]);
        let mut request_body = chat_body_from_responses_request(request, None).unwrap();

        chat_body::finalize_chat_body(
            &mut request_body.body,
            &HashMap::new(),
            &request_body.extra_body,
        )
        .unwrap();

        assert!(
            request_body
                .body
                .get(chat_body::REASONING_EFFORT_KEY)
                .is_none(),
            "the combination Qwen3.8 rejects must not reach the provider: {}",
            request_body.body
        );
        assert_eq!(
            request_body.body[chat_body::THINKING_BUDGET_KEY],
            json!(262_144)
        );
    }

    fn reasoning_item(_id: &str, text: &str) -> ResponseItem {
        ResponseItem::Reasoning {
            id: None,
            summary: Vec::new(),
            content: Some(vec![
                codex_protocol::models::ReasoningItemContent::ReasoningText {
                    text: text.to_string(),
                },
            ]),
            encrypted_content: None,
            internal_chat_message_metadata_passthrough: None,
        }
    }

    fn reasoning_item_none_content(_id: &str) -> ResponseItem {
        ResponseItem::Reasoning {
            id: None,
            summary: Vec::new(),
            content: None,
            encrypted_content: None,
            internal_chat_message_metadata_passthrough: None,
        }
    }

    #[test]
    fn omits_reasoning_content_when_none() {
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
                ResponseItem::Message {
                    encrypted_content: None,
                    status: None,
                    id: None,
                    role: "assistant".to_string(),
                    content: vec![ContentItem::OutputText {
                        annotations: None,
                        logprobs: None,
                        text: "hi".to_string(),
                    }],
                    phase: None,
                    internal_chat_message_metadata_passthrough: None,
                },
            ],
            Vec::new(),
        ));

        let assistant = &body["messages"][2];
        assert_eq!(assistant["role"], "assistant");
        assert_eq!(assistant["content"], "hi");
        assert!(
            assistant.get("reasoning_content").is_none(),
            "reasoning_content should be absent when no reasoning items present"
        );
    }

    #[test]
    fn attaches_reasoning_to_assistant_message_without_tool_calls() {
        let body = body_from(request(
            vec![
                ResponseItem::Message {
                    encrypted_content: None,
                    status: None,
                    id: None,
                    role: "user".to_string(),
                    content: vec![ContentItem::InputText {
                        text: "what is 2+2?".to_string(),
                    }],
                    phase: None,
                    internal_chat_message_metadata_passthrough: None,
                },
                reasoning_item("r1", "Let me think... 2+2=4"),
                ResponseItem::Message {
                    encrypted_content: None,
                    status: None,
                    id: None,
                    role: "assistant".to_string(),
                    content: vec![ContentItem::OutputText {
                        annotations: None,
                        logprobs: None,
                        text: "The answer is 4".to_string(),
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
                {"role": "system", "content": "system prompt"},
                {"role": "user", "content": "what is 2+2?"},
                {
                    "role": "assistant",
                    "content": "The answer is 4",
                    "reasoning_content": "Let me think... 2+2=4"
                }
            ])
        );
    }

    #[test]
    fn attaches_reasoning_to_assistant_with_tool_calls() {
        let body = body_from(request(
            vec![
                ResponseItem::Message {
                    encrypted_content: None,
                    status: None,
                    id: None,
                    role: "user".to_string(),
                    content: vec![ContentItem::InputText {
                        text: "check weather".to_string(),
                    }],
                    phase: None,
                    internal_chat_message_metadata_passthrough: None,
                },
                reasoning_item("r1", "I need to call the weather API"),
                ResponseItem::FunctionCall {
                    encrypted_content: None,
                    status: None,
                    id: None,
                    name: "get_weather".to_string(),
                    namespace: None,
                    arguments: "{\"city\":\"Beijing\"}".to_string(),
                    encrypted_function_args: None,
                    call_id: "call-1".to_string(),
                    internal_chat_message_metadata_passthrough: None,
                },
                ResponseItem::FunctionCallOutput {
                    call_id: Some("call-1".to_string()),
                    name: None,
                    namespace: None,
                    output: FunctionCallOutputPayload::from_text("Sunny 25°C".to_string()),
                    internal_chat_message_metadata_passthrough: None,
                    id: None,
                },
            ],
            Vec::new(),
        ));

        assert_eq!(
            body["messages"],
            json!([
                {"role": "system", "content": "system prompt"},
                {"role": "user", "content": "check weather"},
                {
                    "role": "assistant",
                    "content": "",
                    "reasoning_content": "I need to call the weather API",
                    "tool_calls": [{
                        "id": "call-1",
                        "type": "function",
                        "function": {
                            "name": "get_weather",
                            "arguments": "{\"city\":\"Beijing\"}"
                        }
                    }]
                },
                {"role": "tool", "tool_call_id": "call-1", "content": "Sunny 25°C"}
            ])
        );
    }

    #[test]
    fn concatenates_multiple_reasoning_items() {
        let body = body_from(request(
            vec![
                ResponseItem::Message {
                    encrypted_content: None,
                    status: None,
                    id: None,
                    role: "user".to_string(),
                    content: vec![ContentItem::InputText {
                        text: "solve".to_string(),
                    }],
                    phase: None,
                    internal_chat_message_metadata_passthrough: None,
                },
                reasoning_item("r1", "Step 1: analyze. "),
                reasoning_item("r2", "Step 2: compute."),
                ResponseItem::Message {
                    encrypted_content: None,
                    status: None,
                    id: None,
                    role: "assistant".to_string(),
                    content: vec![ContentItem::OutputText {
                        annotations: None,
                        logprobs: None,
                        text: "Done".to_string(),
                    }],
                    phase: None,
                    internal_chat_message_metadata_passthrough: None,
                },
            ],
            Vec::new(),
        ));

        assert_eq!(
            body["messages"][2]["reasoning_content"],
            "Step 1: analyze. Step 2: compute."
        );
    }

    #[test]
    fn ignores_reasoning_with_none_content() {
        let body = body_from(request(
            vec![
                ResponseItem::Message {
                    encrypted_content: None,
                    status: None,
                    id: None,
                    role: "user".to_string(),
                    content: vec![ContentItem::InputText {
                        text: "hi".to_string(),
                    }],
                    phase: None,
                    internal_chat_message_metadata_passthrough: None,
                },
                reasoning_item_none_content("r1"),
                ResponseItem::Message {
                    encrypted_content: None,
                    status: None,
                    id: None,
                    role: "assistant".to_string(),
                    content: vec![ContentItem::OutputText {
                        annotations: None,
                        logprobs: None,
                        text: "hello".to_string(),
                    }],
                    phase: None,
                    internal_chat_message_metadata_passthrough: None,
                },
            ],
            Vec::new(),
        ));

        let assistant = &body["messages"][2];
        assert!(
            assistant.get("reasoning_content").is_none(),
            "reasoning_content should be absent when reasoning has None content"
        );
    }

    #[test]
    fn ignores_reasoning_with_empty_content_vec() {
        let body = body_from(request(
            vec![
                ResponseItem::Message {
                    encrypted_content: None,
                    status: None,
                    id: None,
                    role: "user".to_string(),
                    content: vec![ContentItem::InputText {
                        text: "hi".to_string(),
                    }],
                    phase: None,
                    internal_chat_message_metadata_passthrough: None,
                },
                ResponseItem::Reasoning {
                    id: None,
                    summary: Vec::new(),
                    content: Some(Vec::new()),
                    encrypted_content: None,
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
                        text: "hello".to_string(),
                    }],
                    phase: None,
                    internal_chat_message_metadata_passthrough: None,
                },
            ],
            Vec::new(),
        ));

        let assistant = &body["messages"][2];
        assert!(
            assistant.get("reasoning_content").is_none(),
            "reasoning_content should be absent when reasoning has empty content"
        );
    }

    #[test]
    fn multi_turn_reasoning_with_tool_calls_deepseek_pattern() {
        let body = body_from(request(
            vec![
                ResponseItem::Message {
                    encrypted_content: None,
                    status: None,
                    id: None,
                    role: "user".to_string(),
                    content: vec![ContentItem::InputText {
                        text: "what's the weather in Beijing and Shanghai?".to_string(),
                    }],
                    phase: None,
                    internal_chat_message_metadata_passthrough: None,
                },
                // Turn 1.1: reasoning → tool call → tool result
                reasoning_item("r1", "Need to check Beijing weather first"),
                ResponseItem::FunctionCall {
                    encrypted_content: None,
                    status: None,
                    id: None,
                    name: "get_weather".to_string(),
                    namespace: None,
                    arguments: "{\"city\":\"Beijing\"}".to_string(),
                    encrypted_function_args: None,
                    call_id: "call-1".to_string(),
                    internal_chat_message_metadata_passthrough: None,
                },
                ResponseItem::FunctionCallOutput {
                    call_id: Some("call-1".to_string()),
                    name: None,
                    namespace: None,
                    output: FunctionCallOutputPayload::from_text("Sunny 25°C".to_string()),
                    internal_chat_message_metadata_passthrough: None,
                    id: None,
                },
                // Turn 1.2: reasoning → tool call → tool result
                reasoning_item("r2", "Now check Shanghai"),
                ResponseItem::FunctionCall {
                    encrypted_content: None,
                    status: None,
                    id: None,
                    name: "get_weather".to_string(),
                    namespace: None,
                    arguments: "{\"city\":\"Shanghai\"}".to_string(),
                    encrypted_function_args: None,
                    call_id: "call-2".to_string(),
                    internal_chat_message_metadata_passthrough: None,
                },
                ResponseItem::FunctionCallOutput {
                    call_id: Some("call-2".to_string()),
                    name: None,
                    namespace: None,
                    output: FunctionCallOutputPayload::from_text("Cloudy 22°C".to_string()),
                    internal_chat_message_metadata_passthrough: None,
                    id: None,
                },
                // Final answer
                reasoning_item("r3", "Both results are in, let me summarize"),
                ResponseItem::Message {
                    encrypted_content: None,
                    status: None,
                    id: None,
                    role: "assistant".to_string(),
                    content: vec![ContentItem::OutputText {
                        annotations: None,
                        logprobs: None,
                        text: "Beijing: Sunny 25°C, Shanghai: Cloudy 22°C".to_string(),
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
                {"role": "system", "content": "system prompt"},
                {"role": "user", "content": "what's the weather in Beijing and Shanghai?"},
                {
                    "role": "assistant",
                    "content": "",
                    "reasoning_content": "Need to check Beijing weather first",
                    "tool_calls": [{
                        "id": "call-1",
                        "type": "function",
                        "function": {
                            "name": "get_weather",
                            "arguments": "{\"city\":\"Beijing\"}"
                        }
                    }]
                },
                {"role": "tool", "tool_call_id": "call-1", "content": "Sunny 25°C"},
                {
                    "role": "assistant",
                    "content": "",
                    "reasoning_content": "Now check Shanghai",
                    "tool_calls": [{
                        "id": "call-2",
                        "type": "function",
                        "function": {
                            "name": "get_weather",
                            "arguments": "{\"city\":\"Shanghai\"}"
                        }
                    }]
                },
                {"role": "tool", "tool_call_id": "call-2", "content": "Cloudy 22°C"},
                {
                    "role": "assistant",
                    "content": "Beijing: Sunny 25°C, Shanghai: Cloudy 22°C",
                    "reasoning_content": "Both results are in, let me summarize"
                }
            ])
        );
    }

    #[test]
    fn reasoning_flushed_before_user_message() {
        let body = body_from(request(
            vec![
                reasoning_item("r1", "thinking about this"),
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

        assert_eq!(
            body["messages"],
            json!([
                {"role": "system", "content": "system prompt"},
                {
                    "role": "assistant",
                    "content": "",
                    "reasoning_content": "thinking about this"
                },
                {"role": "user", "content": "hello"}
            ])
        );
    }

    #[test]
    fn reasoning_with_text_variant() {
        let body = body_from(request(
            vec![
                ResponseItem::Message {
                    encrypted_content: None,
                    status: None,
                    id: None,
                    role: "user".to_string(),
                    content: vec![ContentItem::InputText {
                        text: "hi".to_string(),
                    }],
                    phase: None,
                    internal_chat_message_metadata_passthrough: None,
                },
                ResponseItem::Reasoning {
                    id: None,
                    summary: Vec::new(),
                    content: Some(vec![codex_protocol::models::ReasoningItemContent::Text {
                        text: "text variant reasoning".to_string(),
                    }]),
                    encrypted_content: None,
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
                        text: "answer".to_string(),
                    }],
                    phase: None,
                    internal_chat_message_metadata_passthrough: None,
                },
            ],
            Vec::new(),
        ));

        assert_eq!(
            body["messages"][2]["reasoning_content"],
            "text variant reasoning"
        );
    }

    #[test]
    fn reasoning_between_tool_calls_and_final_answer() {
        let body = body_from(request(
            vec![
                ResponseItem::Message {
                    encrypted_content: None,
                    status: None,
                    id: None,
                    role: "user".to_string(),
                    content: vec![ContentItem::InputText {
                        text: "run ls".to_string(),
                    }],
                    phase: None,
                    internal_chat_message_metadata_passthrough: None,
                },
                reasoning_item("r1", "I'll run ls"),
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
                    output: FunctionCallOutputPayload::from_text("file1\nfile2".to_string()),
                    internal_chat_message_metadata_passthrough: None,
                    id: None,
                },
                reasoning_item("r2", "Got the file listing, time to answer"),
                ResponseItem::Message {
                    encrypted_content: None,
                    status: None,
                    id: None,
                    role: "assistant".to_string(),
                    content: vec![ContentItem::OutputText {
                        annotations: None,
                        logprobs: None,
                        text: "There are 2 files".to_string(),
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
                {"role": "system", "content": "system prompt"},
                {"role": "user", "content": "run ls"},
                {
                    "role": "assistant",
                    "content": "",
                    "reasoning_content": "I'll run ls",
                    "tool_calls": [{
                        "id": "call-1",
                        "type": "function",
                        "function": {
                            "name": "shell",
                            "arguments": "{\"cmd\":\"ls\"}"
                        }
                    }]
                },
                {"role": "tool", "tool_call_id": "call-1", "content": "file1\nfile2"},
                {
                    "role": "assistant",
                    "content": "There are 2 files",
                    "reasoning_content": "Got the file listing, time to answer"
                }
            ])
        );
    }

    #[test]
    fn trailing_reasoning_produces_assistant_with_reasoning_only() {
        let body = body_from(request(
            vec![
                ResponseItem::Message {
                    encrypted_content: None,
                    status: None,
                    id: None,
                    role: "user".to_string(),
                    content: vec![ContentItem::InputText {
                        text: "think about this".to_string(),
                    }],
                    phase: None,
                    internal_chat_message_metadata_passthrough: None,
                },
                reasoning_item("r1", "I am thinking deeply about this"),
            ],
            Vec::new(),
        ));

        assert_eq!(
            body["messages"],
            json!([
                {"role": "system", "content": "system prompt"},
                {"role": "user", "content": "think about this"},
                {
                    "role": "assistant",
                    "content": "",
                    "reasoning_content": "I am thinking deeply about this"
                }
            ])
        );
    }

    #[test]
    fn consecutive_assistant_messages_are_not_merged() {
        let body = body_from(request(
            vec![
                ResponseItem::Message {
                    encrypted_content: None,
                    status: None,
                    id: None,
                    role: "user".to_string(),
                    content: vec![ContentItem::InputText {
                        text: "hi".to_string(),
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
                        text: "first reply".to_string(),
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
                        text: "second reply".to_string(),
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
                {"role": "system", "content": "system prompt"},
                {"role": "user", "content": "hi"},
                {"role": "assistant", "content": "first reply"},
                {"role": "assistant", "content": "second reply"}
            ])
        );
    }

    #[test]
    fn reasoning_followed_by_custom_tool_call() {
        let body = body_from(request(
            vec![
                ResponseItem::Message {
                    encrypted_content: None,
                    status: None,
                    id: None,
                    role: "user".to_string(),
                    content: vec![ContentItem::InputText {
                        text: "apply a patch".to_string(),
                    }],
                    phase: None,
                    internal_chat_message_metadata_passthrough: None,
                },
                reasoning_item("r1", "I should apply a patch"),
                ResponseItem::CustomToolCall {
                    encrypted_content: None,
                    id: None,
                    status: None,
                    call_id: "call-custom-1".to_string(),
                    name: "apply_patch".to_string(),
                    input: "*** Begin Patch\n*** End Patch".to_string(),
                    internal_chat_message_metadata_passthrough: None,
                    namespace: None,
                },
                ResponseItem::CustomToolCallOutput {
                    call_id: "call-custom-1".to_string(),
                    name: Some("apply_patch".to_string()),
                    output: FunctionCallOutputPayload::from_text("patched".to_string()),
                    internal_chat_message_metadata_passthrough: None,
                    id: None,
                },
            ],
            Vec::new(),
        ));

        assert_eq!(
            body["messages"],
            json!([
                {"role": "system", "content": "system prompt"},
                {"role": "user", "content": "apply a patch"},
                {
                    "role": "assistant",
                    "content": "",
                    "reasoning_content": "I should apply a patch",
                    "tool_calls": [{
                        "id": "call-custom-1",
                        "type": "function",
                        "function": {
                            "name": "apply_patch",
                            "arguments": "{\"input\":\"*** Begin Patch\\n*** End Patch\"}"
                        }
                    }]
                },
                {"role": "tool", "tool_call_id": "call-custom-1", "content": "patched"}
            ])
        );
    }

    #[test]
    fn reasoning_flushed_before_compaction() {
        let body = body_from(request(
            vec![
                ResponseItem::Message {
                    encrypted_content: None,
                    status: None,
                    id: None,
                    role: "user".to_string(),
                    content: vec![ContentItem::InputText {
                        text: "do something".to_string(),
                    }],
                    phase: None,
                    internal_chat_message_metadata_passthrough: None,
                },
                reasoning_item("r1", "thinking before compaction"),
                ResponseItem::Compaction {
                    encrypted_content: "compact summary".to_string(),
                    internal_chat_message_metadata_passthrough: None,
                    id: None,
                },
            ],
            Vec::new(),
        ));

        assert_eq!(
            body["messages"],
            json!([
                {"role": "system", "content": "system prompt"},
                {"role": "user", "content": "do something"},
                {
                    "role": "assistant",
                    "content": "",
                    "reasoning_content": "thinking before compaction"
                },
                {"role": "system", "content": "compact summary"}
            ])
        );
    }

    #[test]
    fn reasoning_flushed_before_context_compaction() {
        let body = body_from(request(
            vec![
                ResponseItem::Message {
                    encrypted_content: None,
                    status: None,
                    id: None,
                    role: "user".to_string(),
                    content: vec![ContentItem::InputText {
                        text: "do something".to_string(),
                    }],
                    phase: None,
                    internal_chat_message_metadata_passthrough: None,
                },
                reasoning_item("r1", "thinking before context compaction"),
                ResponseItem::ContextCompaction {
                    encrypted_content: Some("context compact".to_string()),
                    internal_chat_message_metadata_passthrough: None,
                    id: None,
                },
            ],
            Vec::new(),
        ));

        assert_eq!(
            body["messages"],
            json!([
                {"role": "system", "content": "system prompt"},
                {"role": "user", "content": "do something"},
                {
                    "role": "assistant",
                    "content": "",
                    "reasoning_content": "thinking before context compaction"
                },
                {"role": "system", "content": "context compact"}
            ])
        );
    }

    #[test]
    fn empty_string_assistant_content_serializes_as_empty_string() {
        let body = body_from(request(
            vec![
                ResponseItem::Message {
                    encrypted_content: None,
                    status: None,
                    id: None,
                    role: "user".to_string(),
                    content: vec![ContentItem::InputText {
                        text: "hi".to_string(),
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
                        text: String::new(),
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
                    output: FunctionCallOutputPayload::from_text("output".to_string()),
                    internal_chat_message_metadata_passthrough: None,
                    id: None,
                },
            ],
            Vec::new(),
        ));

        let assistant = &body["messages"][2];
        assert_eq!(assistant["role"], "assistant");
        assert_eq!(
            assistant["content"], "",
            "empty string content should serialize as \"\" not null"
        );
        assert!(assistant.get("tool_calls").is_some());
    }

    #[test]
    fn accepts_repaired_call_output_before_user_context() {
        // The core history normalize moves a delayed tool output directly after its call;
        // the chat history must then lay out assistant(tool_calls) -> tool -> user.
        let body = body_from(request(
            vec![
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
                {"role": "system", "content": "system prompt"},
                {
                    "role": "assistant",
                    "content": "",
                    "tool_calls": [{
                        "id": "call-1",
                        "type": "function",
                        "function": {"name": "shell", "arguments": "{\"cmd\":\"ls\"}"}
                    }]
                },
                {"role": "tool", "tool_call_id": "call-1", "content": "ok"},
                {"role": "user", "content": "steer"},
            ])
        );
    }

    #[test]
    fn accepts_repaired_parallel_outputs_before_user_context() {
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

        let messages = body["messages"].as_array().expect("messages array");
        assert_eq!(messages.len(), 5, "system, assistant, tool a, tool b, user");
        assert_eq!(messages[2]["role"], "tool");
        assert_eq!(messages[2]["tool_call_id"], "call-a");
        assert_eq!(messages[3]["role"], "tool");
        assert_eq!(messages[3]["tool_call_id"], "call-b");
        assert_eq!(messages[4]["role"], "user");
    }

    #[test]
    fn keeps_assistant_text_with_pending_tool_calls_in_one_message() {
        // A text message recorded while a tool call awaits its output must ride in the same
        // assistant message as the call: the wire rejects a tool result that does not directly
        // follow the assistant tool_calls message.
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
                    call_id: "call-1".to_string(),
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
                        text: "working on it".to_string(),
                    }],
                    phase: None,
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
            body["messages"],
            json!([
                {"role": "system", "content": "system prompt"},
                {
                    "role": "assistant",
                    "content": "working on it",
                    "tool_calls": [{
                        "id": "call-1",
                        "type": "function",
                        "function": {"name": "shell", "arguments": "{}"}
                    }]
                },
                {"role": "tool", "tool_call_id": "call-1", "content": "ok"},
            ])
        );
    }

    #[test]
    fn converts_raw_tool_search_spec_into_chat_function_tool() {
        let body = body_from(request(
            Vec::new(),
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
                "type": "function",
                "function": {
                    "name": "tool_search",
                    "description": "Search deferred tools.",
                    "parameters": {
                        "type": "object",
                        "properties": {
                            "query": {"type": "string"}
                        },
                        "required": ["query"],
                        "additionalProperties": false
                    }
                }
            }])
        );
    }

    #[test]
    fn max_output_tokens_option_overrides_default_chat_cap() {
        let body = chat_body_from_responses_request(request(Vec::new(), Vec::new()), Some(8192))
            .expect("chat body should convert")
            .body;
        assert_eq!(body["max_completion_tokens"], 8192);
    }

    #[test]
    fn flushes_tool_output_images_before_next_reasoning_and_tool_call() {
        let body = body_from(request(
            vec![
                function_call("call-1", "view_image"),
                function_call_output_with_image("call-1"),
                ResponseItem::Reasoning {
                    id: None,
                    summary: Vec::new(),
                    content: Some(vec![
                        codex_protocol::models::ReasoningItemContent::ReasoningText {
                            text: "inspecting image".to_string(),
                        },
                    ]),
                    encrypted_content: None,
                    internal_chat_message_metadata_passthrough: None,
                },
                function_call("call-2", "shell"),
                function_call_output("call-2"),
            ],
            Vec::new(),
        ));

        let messages = body["messages"].as_array().expect("messages");
        assert_eq!(messages[1]["role"], "assistant");
        assert_eq!(messages[2]["role"], "tool");
        assert_eq!(messages[3]["role"], "user");
        assert_eq!(messages[4]["role"], "assistant");
        assert_eq!(messages[4]["reasoning_content"], "inspecting image");
        assert_eq!(messages[5]["role"], "tool");
    }

    #[test]
    fn replays_gemini_extra_content_on_tool_calls_and_assistant_messages() {
        let fn_extra = json!({
            "google": {
                "thought_signature": "sig-fn-1"
            }
        });
        let custom_extra = json!({
            "google": {
                "thought_signature": "sig-custom-2"
            }
        });
        let msg_extra = json!({
            "google": {
                "thought_signature": "sig-msg-3"
            }
        });

        let body = body_from(request(
            vec![
                ResponseItem::FunctionCall {
                    encrypted_content: encode_chat_extra_content(&fn_extra),
                    status: None,
                    id: None,
                    name: "exec_command".to_string(),
                    namespace: None,
                    arguments: "{\"cmd\":\"ls\"}".to_string(),
                    encrypted_function_args: None,
                    call_id: "call-fn".to_string(),
                    internal_chat_message_metadata_passthrough: None,
                },
                ResponseItem::CustomToolCall {
                    encrypted_content: encode_chat_extra_content(&custom_extra),
                    id: None,
                    status: None,
                    call_id: "call-custom".to_string(),
                    name: "apply_patch".to_string(),
                    namespace: None,
                    input: "*** Begin Patch\n*** End Patch".to_string(),
                    internal_chat_message_metadata_passthrough: None,
                },
                ResponseItem::FunctionCall {
                    encrypted_content: Some("openai-ciphertext-not-chat-extra".to_string()),
                    status: None,
                    id: None,
                    name: "exec_command".to_string(),
                    namespace: None,
                    arguments: "{\"cmd\":\"pwd\"}".to_string(),
                    encrypted_function_args: None,
                    call_id: "call-openai".to_string(),
                    internal_chat_message_metadata_passthrough: None,
                },
                ResponseItem::FunctionCallOutput {
                    id: None,
                    call_id: Some("call-fn".to_string()),
                    name: None,
                    namespace: None,
                    output: FunctionCallOutputPayload::from_text("file1".to_string()),
                    internal_chat_message_metadata_passthrough: None,
                },
                ResponseItem::CustomToolCallOutput {
                    id: None,
                    call_id: "call-custom".to_string(),
                    name: None,
                    output: FunctionCallOutputPayload::from_text("patched".to_string()),
                    internal_chat_message_metadata_passthrough: None,
                },
                ResponseItem::FunctionCallOutput {
                    id: None,
                    call_id: Some("call-openai".to_string()),
                    name: None,
                    namespace: None,
                    output: FunctionCallOutputPayload::from_text("/tmp".to_string()),
                    internal_chat_message_metadata_passthrough: None,
                },
                ResponseItem::Message {
                    encrypted_content: encode_chat_extra_content(&msg_extra),
                    status: None,
                    id: None,
                    role: "assistant".to_string(),
                    content: vec![ContentItem::OutputText {
                        text: "Done.".to_string(),
                        annotations: None,
                        logprobs: None,
                    }],
                    phase: None,
                    internal_chat_message_metadata_passthrough: None,
                },
            ],
            Vec::new(),
        ));

        let messages = body["messages"].as_array().expect("messages array");
        let assistant_calls = &messages[1]["tool_calls"];
        assert_eq!(assistant_calls[0]["extra_content"], fn_extra);
        assert_eq!(assistant_calls[1]["extra_content"], custom_extra);
        assert!(assistant_calls[2].get("extra_content").is_none());
        assert_eq!(messages[5]["extra_content"], msg_extra);
    }

    #[test]
    fn supports_namespaced_custom_tools_and_skips_server_tool_search() {
        let request_body = chat_body_from_responses_request(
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
        )
        .expect("chat body should convert");

        assert_eq!(
            request_body.tool_names.get("mcp__fs__apply_patch"),
            Some(&ChatToolName {
                namespace: Some("mcp__fs__".to_string()),
                name: "apply_patch".to_string(),
                custom: true,
            })
        );
        assert_eq!(
            request_body.body["messages"][1]["tool_calls"][0]["function"]["name"],
            "mcp__fs__apply_patch"
        );
    }

    #[test]
    fn maps_post_assistant_developer_messages_to_user_and_keeps_prefix_stable() {
        let developer_item = |text: &str| ResponseItem::Message {
            encrypted_content: None,
            status: None,
            id: None,
            role: "developer".to_string(),
            content: vec![ContentItem::InputText {
                text: text.to_string(),
            }],
            phase: None,
            internal_chat_message_metadata_passthrough: None,
        };
        let assistant_item = |text: &str| ResponseItem::Message {
            encrypted_content: None,
            status: None,
            id: None,
            role: "assistant".to_string(),
            content: vec![ContentItem::OutputText {
                text: text.to_string(),
                annotations: None,
                logprobs: None,
            }],
            phase: None,
            internal_chat_message_metadata_passthrough: None,
        };
        let user_item = |text: &str| ResponseItem::Message {
            encrypted_content: None,
            status: None,
            id: None,
            role: "user".to_string(),
            content: vec![ContentItem::InputText {
                text: text.to_string(),
            }],
            phase: None,
            internal_chat_message_metadata_passthrough: None,
        };

        let mut turn1_items = vec![
            developer_item("initial developer guidance"),
            user_item("run tests"),
            function_call("call-1", "exec_command"),
            function_call_output("call-1"),
            developer_item("<command_sessions>running 87758</command_sessions>"),
            assistant_item("Waiting for background task."),
            developer_item("<command_sessions>exited; poll to collect 87758</command_sessions>"),
            developer_item("<background_task_notification>exit 101</background_task_notification>"),
        ];
        let turn1_body = body_from(request(turn1_items.clone(), Vec::new()));
        let expected_turn1_messages = json!([
            {"role": "system", "content": "system prompt"},
            {"role": "system", "content": "initial developer guidance"},
            {"role": "user", "content": "run tests"},
            {
                "role": "assistant",
                "content": "",
                "tool_calls": [{
                    "id": "call-1",
                    "type": "function",
                    "function": {"name": "exec_command", "arguments": "{}"}
                }]
            },
            {"role": "tool", "tool_call_id": "call-1", "content": "ok"},
            {"role": "system", "content": "<command_sessions>running 87758</command_sessions>"},
            {"role": "assistant", "content": "Waiting for background task."},
            {"role": "user", "content": "<command_sessions>exited; poll to collect 87758</command_sessions>"},
            {"role": "user", "content": "<background_task_notification>exit 101</background_task_notification>"}
        ]);
        assert_eq!(turn1_body["messages"], expected_turn1_messages);

        turn1_items.push(assistant_item("Checking the test failure."));
        turn1_items.push(user_item("thanks"));
        turn1_items.push(developer_item("post-user developer note"));
        let turn2_body = body_from(request(turn1_items, Vec::new()));
        let turn2_messages = turn2_body["messages"].as_array().expect("messages array");
        assert_eq!(
            &turn2_messages[..expected_turn1_messages.as_array().unwrap().len()],
            expected_turn1_messages.as_array().unwrap().as_slice()
        );
        assert_eq!(
            turn2_messages[9..],
            [
                json!({"role": "assistant", "content": "Checking the test failure."}),
                json!({"role": "user", "content": "thanks"}),
                json!({"role": "system", "content": "post-user developer note"}),
            ]
        );
    }

    #[test]
    fn maps_developer_after_reasoning_only_assistant_to_user() {
        let body = body_from(request(
            vec![
                ResponseItem::Message {
                    encrypted_content: None,
                    status: None,
                    id: None,
                    role: "user".to_string(),
                    content: vec![ContentItem::InputText {
                        text: "start".to_string(),
                    }],
                    phase: None,
                    internal_chat_message_metadata_passthrough: None,
                },
                reasoning_item("r1", "waiting"),
                ResponseItem::Message {
                    encrypted_content: None,
                    status: None,
                    id: None,
                    role: "developer".to_string(),
                    content: vec![ContentItem::InputText {
                        text: "<background_task_notification>done</background_task_notification>"
                            .to_string(),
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
                {"role": "system", "content": "system prompt"},
                {"role": "user", "content": "start"},
                {"role": "assistant", "content": "", "reasoning_content": "waiting"},
                {"role": "user", "content": "<background_task_notification>done</background_task_notification>"}
            ])
        );
    }
}
