use crate::common::ResponseEvent;
use crate::common::ResponseStream;
use crate::endpoint::anthropic::AnthropicToolNameMap;
use crate::endpoint::anthropic::parse_anthropic_tool_arguments;
use crate::error::ApiError;
use crate::rate_limits::parse_all_rate_limits;
use crate::telemetry::SseTelemetry;
use codex_client::ByteStream;
use codex_client::StreamResponse;
use codex_protocol::ResponseItemId;
use codex_protocol::error::InvalidToolArgumentsError;
use codex_protocol::models::ContentItem;
use codex_protocol::models::ReasoningItemContent;
use codex_protocol::models::ResponseItem;
use codex_protocol::protocol::TokenUsage;
use eventsource_stream::Eventsource;
use futures::StreamExt;
use serde::Deserialize;
use serde_json::Value;
use std::collections::BTreeMap;
use std::sync::Arc;
use std::sync::OnceLock;
use std::time::Duration;
use tokio::sync::mpsc;
use tokio::time::Instant;
use tokio::time::timeout;
use tracing::debug;
use tracing::trace;

const REQUEST_ID_HEADER: &str = "request-id";

pub fn spawn_anthropic_response_stream(
    stream_response: StreamResponse,
    idle_timeout: Duration,
    telemetry: Option<Arc<dyn SseTelemetry>>,
    turn_state: Option<Arc<OnceLock<String>>>,
    tool_names: AnthropicToolNameMap,
) -> ResponseStream {
    let rate_limit_snapshots = parse_all_rate_limits(&stream_response.headers);
    let upstream_request_id = stream_response
        .headers
        .get(REQUEST_ID_HEADER)
        .and_then(|value| value.to_str().ok())
        .map(str::to_string);
    if let Some(turn_state) = turn_state.as_ref()
        && let Some(header_value) = stream_response
            .headers
            .get("x-codex-turn-state")
            .and_then(|v| v.to_str().ok())
    {
        let _ = turn_state.set(header_value.to_string());
    }
    let (tx_event, rx_event) = mpsc::channel::<Result<ResponseEvent, ApiError>>(1600);
    tokio::spawn(async move {
        for snapshot in rate_limit_snapshots {
            let _ = tx_event.send(Ok(ResponseEvent::RateLimits(snapshot))).await;
        }
        process_anthropic_sse(
            stream_response.bytes,
            tx_event,
            idle_timeout,
            telemetry,
            tool_names,
        )
        .await;
    });

    ResponseStream {
        routing_affinity: None,
        rx_event,
        upstream_request_id,
        interrupt: None,
    }
}

#[derive(Debug, Deserialize)]
#[serde(tag = "type", rename_all = "snake_case")]
enum AnthropicStreamEvent {
    MessageStart {
        message: AnthropicMessageStart,
    },
    ContentBlockStart {
        index: usize,
        content_block: AnthropicContentBlockStart,
    },
    ContentBlockDelta {
        index: usize,
        delta: AnthropicContentBlockDelta,
    },
    ContentBlockStop {
        index: usize,
    },
    MessageDelta {
        delta: AnthropicMessageDelta,
        usage: Option<AnthropicUsage>,
    },
    MessageStop,
    Ping,
    Error {
        error: AnthropicError,
    },
}

#[derive(Debug, Deserialize)]
struct AnthropicMessageStart {
    id: String,
    usage: Option<AnthropicUsage>,
}

#[derive(Debug, Deserialize)]
#[serde(tag = "type", rename_all = "snake_case")]
enum AnthropicContentBlockStart {
    Text {
        text: Option<String>,
    },
    ToolUse {
        id: String,
        name: String,
        input: Option<Value>,
    },
    RedactedThinking {
        data: String,
    },
    #[serde(other)]
    Unknown,
}

#[derive(Debug, Deserialize)]
#[serde(tag = "type", rename_all = "snake_case")]
enum AnthropicContentBlockDelta {
    TextDelta {
        text: String,
    },
    InputJsonDelta {
        partial_json: String,
    },
    ThinkingDelta {
        thinking: String,
    },
    SignatureDelta {
        signature: String,
    },
    #[serde(other)]
    Unknown,
}

#[derive(Debug, Deserialize)]
struct AnthropicMessageDelta {
    stop_reason: Option<String>,
}

#[derive(Debug, Deserialize)]
struct AnthropicUsage {
    input_tokens: Option<i64>,
    output_tokens: Option<i64>,
    cache_creation_input_tokens: Option<i64>,
    cache_read_input_tokens: Option<i64>,
}

#[derive(Debug, Deserialize)]
struct AnthropicError {
    message: String,
}

#[derive(Default)]
struct AnthropicStreamState {
    response_id: Option<String>,
    tool_names: AnthropicToolNameMap,
    content: String,
    content_started: bool,
    content_id: Option<ResponseItemId>,
    content_block_index: Option<usize>,
    tool_calls: BTreeMap<usize, ToolCallState>,
    reasoning: String,
    reasoning_signature: String,
    redacted_reasoning: Option<String>,
    reasoning_started: bool,
    reasoning_id: Option<ResponseItemId>,
    reasoning_block_index: Option<usize>,
    completed_tool_calls: bool,
    token_usage: TokenUsage,
    raw_input_tokens: i64,
    cache_creation_input_tokens: i64,
    seen_usage: bool,
    stop_reason: Option<String>,
}

#[derive(Default)]
struct ToolCallState {
    id: Option<String>,
    namespace: Option<String>,
    name: Option<String>,
    custom: bool,
    arguments: String,
    emitted_argument_bytes: usize,
    started: bool,
}

impl AnthropicStreamState {
    async fn apply_event(
        &mut self,
        event: AnthropicStreamEvent,
        tx_event: &mpsc::Sender<Result<ResponseEvent, ApiError>>,
    ) -> Result<bool, ApiError> {
        match event {
            AnthropicStreamEvent::MessageStart { message } => {
                self.response_id = Some(message.id);
                if let Some(usage) = message.usage {
                    self.apply_usage(usage);
                }
            }
            AnthropicStreamEvent::ContentBlockStart {
                index,
                content_block,
            } => {
                self.apply_content_block_start(index, content_block, tx_event)
                    .await
            }
            AnthropicStreamEvent::ContentBlockDelta { index, delta } => {
                self.apply_content_block_delta(index, delta, tx_event).await
            }
            AnthropicStreamEvent::ContentBlockStop { index } => {
                if self.reasoning_block_index == Some(index) {
                    self.finish_reasoning(tx_event).await;
                }
                if self.content_block_index == Some(index) {
                    self.finish_content(tx_event).await;
                }
            }
            AnthropicStreamEvent::MessageDelta { delta, usage } => {
                if let Some(usage) = usage {
                    self.apply_usage(usage);
                }
                self.stop_reason = delta.stop_reason;
            }
            AnthropicStreamEvent::MessageStop => {
                self.finish_items(tx_event).await?;
                if let Some(reason @ ("max_tokens" | "refusal")) = self.stop_reason.as_deref() {
                    return Err(ApiError::Stream(format!(
                        "Anthropic message stopped with {reason}"
                    )));
                }
                self.complete(tx_event).await;
                return Ok(true);
            }
            AnthropicStreamEvent::Ping => {}
            AnthropicStreamEvent::Error { error } => {
                return Err(ApiError::Stream(error.message));
            }
        }
        Ok(false)
    }

    fn apply_usage(&mut self, usage: AnthropicUsage) {
        if let Some(input_tokens) = usage.input_tokens {
            self.raw_input_tokens = input_tokens;
        }
        if let Some(output_tokens) = usage.output_tokens {
            self.token_usage.output_tokens = output_tokens;
        }
        if let Some(cache_creation_input_tokens) = usage.cache_creation_input_tokens {
            self.cache_creation_input_tokens = cache_creation_input_tokens;
            self.token_usage.cache_creation_input_tokens = cache_creation_input_tokens;
            self.token_usage.cache_write_input_tokens = cache_creation_input_tokens;
        }
        if let Some(cached_input_tokens) = usage.cache_read_input_tokens {
            self.token_usage.cached_input_tokens = cached_input_tokens;
        }
        self.token_usage.input_tokens = self.raw_input_tokens
            + self.cache_creation_input_tokens
            + self.token_usage.cached_input_tokens;
        self.token_usage.total_tokens =
            self.token_usage.input_tokens + self.token_usage.output_tokens;
        self.seen_usage = true;
    }

    async fn apply_content_block_start(
        &mut self,
        index: usize,
        content_block: AnthropicContentBlockStart,
        tx_event: &mpsc::Sender<Result<ResponseEvent, ApiError>>,
    ) {
        match content_block {
            AnthropicContentBlockStart::Text { text } => {
                self.finish_reasoning(tx_event).await;
                if self.content_started && self.content_block_index != Some(index) {
                    self.finish_content(tx_event).await;
                }
                self.content_block_index = Some(index);
                if let Some(text) = text
                    && !text.is_empty()
                {
                    self.emit_text_delta(index, text, tx_event).await;
                }
            }
            AnthropicContentBlockStart::ToolUse { id, name, input } => {
                self.finish_reasoning(tx_event).await;
                let state = self.tool_calls.entry(index).or_default();
                state.id = Some(id);
                if let Some(tool_name) = self.tool_names.get(&name) {
                    state.namespace = tool_name.namespace.clone();
                    state.name = Some(tool_name.name.clone());
                    state.custom = tool_name.custom;
                } else {
                    state.namespace = None;
                    state.name = Some(name);
                    state.custom = false;
                }
                if let Some(input) = input
                    && input != Value::Object(Default::default())
                {
                    state.arguments.push_str(&input.to_string());
                }
                self.start_tool_call(index, tx_event).await;
            }
            AnthropicContentBlockStart::RedactedThinking { data } => {
                self.emit_redacted_reasoning(index, data, tx_event).await;
            }
            AnthropicContentBlockStart::Unknown => {}
        }
    }

    async fn apply_content_block_delta(
        &mut self,
        index: usize,
        delta: AnthropicContentBlockDelta,
        tx_event: &mpsc::Sender<Result<ResponseEvent, ApiError>>,
    ) {
        match delta {
            AnthropicContentBlockDelta::TextDelta { text } => {
                if !text.is_empty() {
                    self.emit_text_delta(index, text, tx_event).await;
                }
            }
            AnthropicContentBlockDelta::InputJsonDelta { partial_json } => {
                if partial_json.is_empty() {
                    return;
                }
                let state = self.tool_calls.entry(index).or_default();
                state.arguments.push_str(&partial_json);
                self.start_tool_call(index, tx_event).await;
                self.emit_tool_delta(index, tx_event).await;
            }
            AnthropicContentBlockDelta::ThinkingDelta { thinking } => {
                if !thinking.is_empty() {
                    self.emit_reasoning_delta(index, thinking, tx_event).await;
                }
            }
            AnthropicContentBlockDelta::SignatureDelta { signature } => {
                self.start_reasoning(index, tx_event).await;
                self.reasoning_signature.push_str(&signature);
            }
            AnthropicContentBlockDelta::Unknown => {}
        }
    }

    async fn start_reasoning(
        &mut self,
        index: usize,
        tx_event: &mpsc::Sender<Result<ResponseEvent, ApiError>>,
    ) {
        self.finish_content(tx_event).await;
        if self.reasoning_started && self.reasoning_block_index != Some(index) {
            self.finish_reasoning(tx_event).await;
        }
        if self.reasoning_started {
            return;
        }
        self.reasoning_started = true;
        self.reasoning_block_index = Some(index);
        let id = self
            .reasoning_id
            .get_or_insert_with(|| ResponseItemId::with_suffix("rs", uuid::Uuid::new_v4()))
            .clone();
        let _ = tx_event
            .send(Ok(ResponseEvent::OutputItemAdded(
                ResponseItem::Reasoning {
                    id: Some(id),
                    summary: Vec::new(),
                    content: Some(Vec::new()),
                    encrypted_content: None,
                    internal_chat_message_metadata_passthrough: None,
                },
            )))
            .await;
    }

    async fn emit_reasoning_delta(
        &mut self,
        index: usize,
        thinking: String,
        tx_event: &mpsc::Sender<Result<ResponseEvent, ApiError>>,
    ) {
        self.start_reasoning(index, tx_event).await;
        self.reasoning.push_str(&thinking);
        let _ = tx_event
            .send(Ok(ResponseEvent::ReasoningContentDelta {
                delta: thinking,
                content_index: 0,
            }))
            .await;
    }

    async fn emit_redacted_reasoning(
        &mut self,
        index: usize,
        data: String,
        tx_event: &mpsc::Sender<Result<ResponseEvent, ApiError>>,
    ) {
        if data.is_empty() {
            return;
        }
        self.start_reasoning(index, tx_event).await;
        self.redacted_reasoning = Some(data);
    }

    async fn finish_reasoning(&mut self, tx_event: &mpsc::Sender<Result<ResponseEvent, ApiError>>) {
        if !self.reasoning_started {
            return;
        }
        let redacted_reasoning = self.redacted_reasoning.take();
        let content = redacted_reasoning.is_none().then(|| {
            vec![ReasoningItemContent::ReasoningText {
                text: std::mem::take(&mut self.reasoning),
            }]
        });
        let encrypted_content = redacted_reasoning.or_else(|| {
            (!self.reasoning_signature.is_empty())
                .then(|| std::mem::take(&mut self.reasoning_signature))
        });
        let _ = tx_event
            .send(Ok(ResponseEvent::OutputItemDone(ResponseItem::Reasoning {
                id: self.reasoning_id.take(),
                summary: Vec::new(),
                content,
                encrypted_content,
                internal_chat_message_metadata_passthrough: None,
            })))
            .await;
        self.reasoning_started = false;
        self.reasoning_block_index = None;
    }

    async fn emit_text_delta(
        &mut self,
        index: usize,
        text: String,
        tx_event: &mpsc::Sender<Result<ResponseEvent, ApiError>>,
    ) {
        self.finish_reasoning(tx_event).await;
        if self.content_started && self.content_block_index != Some(index) {
            self.finish_content(tx_event).await;
        }
        self.content_block_index = Some(index);
        let id = self
            .content_id
            .get_or_insert_with(|| ResponseItemId::with_suffix("msg", uuid::Uuid::new_v4()))
            .clone();
        if !self.content_started {
            self.content_started = true;
            let _ = tx_event
                .send(Ok(ResponseEvent::OutputItemAdded(ResponseItem::Message {
                    encrypted_content: None,
                    status: None,
                    id: Some(id),
                    role: "assistant".to_string(),
                    content: Vec::new(),
                    phase: None,
                    internal_chat_message_metadata_passthrough: None,
                })))
                .await;
        }
        self.content.push_str(&text);
        let _ = tx_event
            .send(Ok(ResponseEvent::OutputTextDelta(text)))
            .await;
    }

    async fn finish_content(&mut self, tx_event: &mpsc::Sender<Result<ResponseEvent, ApiError>>) {
        if !self.content_started {
            self.content_block_index = None;
            return;
        }
        let _ = tx_event
            .send(Ok(ResponseEvent::OutputItemDone(ResponseItem::Message {
                encrypted_content: None,
                status: None,
                id: self.content_id.take(),
                role: "assistant".to_string(),
                content: vec![ContentItem::OutputText {
                    text: std::mem::take(&mut self.content),
                    annotations: None,
                    logprobs: None,
                }],
                phase: None,
                internal_chat_message_metadata_passthrough: None,
            })))
            .await;
        self.content_started = false;
        self.content_block_index = None;
    }

    async fn start_tool_call(
        &mut self,
        index: usize,
        tx_event: &mpsc::Sender<Result<ResponseEvent, ApiError>>,
    ) {
        self.finish_reasoning(tx_event).await;
        let Some(state) = self.tool_calls.get_mut(&index) else {
            return;
        };
        if state.started {
            return;
        }
        let Some(name) = state.name.clone() else {
            return;
        };
        state.started = true;
        let call_id = state.id.clone().unwrap_or_default();
        let item = if state.custom {
            ResponseItem::CustomToolCall {
                encrypted_content: None,
                status: None,
                id: None,
                call_id,
                name,
                namespace: state.namespace.clone(),
                input: String::new(),
                internal_chat_message_metadata_passthrough: None,
            }
        } else {
            ResponseItem::FunctionCall {
                encrypted_content: None,
                status: None,
                id: None,
                name,
                namespace: state.namespace.clone(),
                arguments: String::new(),
                encrypted_function_args: None,
                call_id,
                internal_chat_message_metadata_passthrough: None,
            }
        };
        let _ = tx_event
            .send(Ok(ResponseEvent::OutputItemAdded(item)))
            .await;
    }

    async fn emit_tool_delta(
        &mut self,
        index: usize,
        tx_event: &mpsc::Sender<Result<ResponseEvent, ApiError>>,
    ) {
        let Some(state) = self.tool_calls.get_mut(&index) else {
            return;
        };
        if !state.started || state.emitted_argument_bytes >= state.arguments.len() {
            return;
        }
        let call_id = state.id.clone();
        let item_id = call_id
            .clone()
            .unwrap_or_else(|| format!("anthropic_tool_{index}"));
        let delta = state.arguments[state.emitted_argument_bytes..].to_string();
        state.emitted_argument_bytes = state.arguments.len();
        let _ = tx_event
            .send(Ok(ResponseEvent::ToolCallInputDelta {
                item_id,
                call_id,
                delta,
            }))
            .await;
    }

    async fn finish_items(
        &mut self,
        tx_event: &mpsc::Sender<Result<ResponseEvent, ApiError>>,
    ) -> Result<(), ApiError> {
        self.finish_reasoning(tx_event).await;
        self.finish_content(tx_event).await;

        let tool_calls = std::mem::take(&mut self.tool_calls);
        self.completed_tool_calls = !tool_calls.is_empty();
        let mut completed_tool_calls = Vec::with_capacity(tool_calls.len());
        for (index, tool_call) in tool_calls {
            let Some(name) = tool_call.name else {
                return Err(ApiError::Stream(
                    "Anthropic tool call missing function name".to_string(),
                ));
            };
            let call_id = tool_call.id.unwrap_or_default();
            let arguments = if tool_call.arguments.is_empty() {
                "{}".to_string()
            } else {
                tool_call.arguments
            };
            if let Err(message) = parse_anthropic_tool_arguments(&arguments) {
                let error_call_id = if call_id.is_empty() {
                    format!("anthropic_tool_{index}")
                } else {
                    call_id
                };
                return Err(ApiError::InvalidToolArguments(Box::new(
                    InvalidToolArgumentsError {
                        tool_name: name,
                        namespace: tool_call.namespace,
                        call_id: error_call_id,
                        argument_bytes: arguments.len(),
                        message,
                    },
                )));
            }
            completed_tool_calls.push((
                name,
                tool_call.namespace,
                tool_call.custom,
                call_id,
                arguments,
            ));
        }
        for (name, namespace, custom, call_id, arguments) in completed_tool_calls {
            let item = if custom {
                ResponseItem::CustomToolCall {
                    encrypted_content: None,
                    status: None,
                    id: None,
                    call_id,
                    name,
                    namespace,
                    input: custom_tool_input_from_arguments(&arguments),
                    internal_chat_message_metadata_passthrough: None,
                }
            } else {
                ResponseItem::FunctionCall {
                    encrypted_content: None,
                    status: None,
                    id: None,
                    name,
                    namespace,
                    arguments,
                    encrypted_function_args: None,
                    call_id,
                    internal_chat_message_metadata_passthrough: None,
                }
            };
            let _ = tx_event.send(Ok(ResponseEvent::OutputItemDone(item))).await;
        }
        Ok(())
    }

    async fn complete(&mut self, tx_event: &mpsc::Sender<Result<ResponseEvent, ApiError>>) {
        let _ = tx_event
            .send(Ok(ResponseEvent::Completed {
                interrupted: false,
                response_id: self
                    .response_id
                    .clone()
                    .unwrap_or_else(|| "anthropic_msg".to_string()),
                cyber_access_program: None,
                engine_timing: None,
                token_usage: self.seen_usage.then(|| self.token_usage.clone()),
                usage_metadata: None,
                reasoning_removals: None,
                end_turn: Some(
                    !self.completed_tool_calls
                        && matches!(
                            self.stop_reason.as_deref(),
                            Some("end_turn" | "stop_sequence") | None
                        ),
                ),
            }))
            .await;
    }
}

fn custom_tool_input_from_arguments(arguments: &str) -> String {
    match serde_json::from_str::<Value>(arguments) {
        Ok(Value::Object(mut object)) => match object.remove("input") {
            Some(Value::String(input)) => input,
            _ => arguments.to_string(),
        },
        Ok(Value::String(input)) => input,
        _ => arguments.to_string(),
    }
}

pub async fn process_anthropic_sse(
    stream: ByteStream,
    tx_event: mpsc::Sender<Result<ResponseEvent, ApiError>>,
    idle_timeout: Duration,
    telemetry: Option<Arc<dyn SseTelemetry>>,
    tool_names: AnthropicToolNameMap,
) {
    let mut stream = stream.eventsource();
    let mut state = AnthropicStreamState {
        tool_names,
        ..Default::default()
    };
    let _ = tx_event
        .send(Ok(ResponseEvent::Created {
            response_id: None,
            cyber_access_program: None,
        }))
        .await;

    loop {
        let start = Instant::now();
        let response = timeout(idle_timeout, stream.next()).await;
        if let Some(t) = telemetry.as_ref() {
            t.on_sse_poll(&response, start.elapsed());
        }
        let sse = match response {
            Ok(Some(Ok(sse))) => sse,
            Ok(Some(Err(e))) => {
                debug!("Anthropic SSE Error: {e:#}");
                let _ = tx_event.send(Err(ApiError::Stream(e.to_string()))).await;
                return;
            }
            Ok(None) => {
                let _ = tx_event
                    .send(Err(ApiError::Stream(
                        "stream closed before Anthropic message_stop".into(),
                    )))
                    .await;
                return;
            }
            Err(_) => {
                let _ = tx_event
                    .send(Err(ApiError::Stream("idle timeout waiting for SSE".into())))
                    .await;
                return;
            }
        };

        trace!("Anthropic SSE event: {}", &sse.data);
        let event = match serde_json::from_str::<AnthropicStreamEvent>(&sse.data) {
            Ok(event) => event,
            Err(e) => {
                debug!(
                    "Failed to parse Anthropic SSE event: {e}, data: {}",
                    &sse.data
                );
                continue;
            }
        };

        match state.apply_event(event, &tx_event).await {
            Ok(true) => return,
            Ok(false) => {}
            Err(err) => {
                let _ = tx_event.send(Err(err)).await;
                return;
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use assert_matches::assert_matches;
    use bytes::Bytes;
    use codex_client::TransportError;
    use futures::stream;
    use serde_json::json;

    async fn run_anthropic_sse(events: Vec<Value>) -> Vec<ResponseEvent> {
        run_anthropic_sse_results(events, AnthropicToolNameMap::new())
            .await
            .into_iter()
            .map(Result::unwrap)
            .collect()
    }

    async fn run_anthropic_sse_results(
        events: Vec<Value>,
        tool_names: AnthropicToolNameMap,
    ) -> Vec<Result<ResponseEvent, ApiError>> {
        let mut body = String::new();
        for event in events {
            body.push_str(&format!("data: {event}\n\n"));
        }

        let stream = stream::iter(vec![Ok::<Bytes, TransportError>(Bytes::from(body))]);
        let (tx, mut rx) = mpsc::channel::<Result<ResponseEvent, ApiError>>(16);
        tokio::spawn(process_anthropic_sse(
            Box::pin(stream),
            tx,
            Duration::from_secs(5),
            None,
            tool_names,
        ));

        let mut events = Vec::new();
        while let Some(event) = rx.recv().await {
            events.push(event);
        }
        events
    }

    #[tokio::test]
    async fn parses_text_delta_and_usage() {
        let events = run_anthropic_sse(vec![
            json!({
                "type": "message_start",
                "message": {
                    "id": "msg-1",
                    "usage": {"input_tokens": 10, "output_tokens": 1}
                }
            }),
            json!({
                "type": "content_block_start",
                "index": 0,
                "content_block": {"type": "text", "text": ""}
            }),
            json!({
                "type": "content_block_delta",
                "index": 0,
                "delta": {"type": "text_delta", "text": "hello"}
            }),
            json!({
                "type": "message_delta",
                "delta": {"stop_reason": "end_turn"},
                "usage": {"output_tokens": 2}
            }),
            json!({"type": "message_stop"}),
        ])
        .await;

        assert_matches!(events[0], ResponseEvent::Created { .. });
        assert_matches!(
            events[1],
            ResponseEvent::OutputItemAdded(ResponseItem::Message { .. })
        );
        assert_matches!(
            &events[2],
            ResponseEvent::OutputTextDelta(text) if text == "hello"
        );
        assert_matches!(
            &events[3],
            ResponseEvent::OutputItemDone(ResponseItem::Message { content, .. })
                if content == &vec![ContentItem::OutputText { annotations: None, logprobs: None, text: "hello".to_string() }]
        );
        assert_matches!(
            &events[4],
            ResponseEvent::Completed { response_id, token_usage: Some(usage), end_turn, usage_metadata: _, reasoning_removals: _, engine_timing: _, interrupted: _, cyber_access_program: _ }
                if response_id == "msg-1"
                    && usage.input_tokens == 10
                    && usage.output_tokens == 2
                    && usage.total_tokens == 12
                    && end_turn == &Some(true)
        );
    }

    #[tokio::test]
    async fn usage_includes_cached_input_tokens_in_context_total() {
        let events = run_anthropic_sse(vec![
            json!({
                "type": "message_start",
                "message": {
                    "id": "msg-1",
                    "usage": {
                        "input_tokens": 10,
                        "cache_creation_input_tokens": 20,
                        "cache_read_input_tokens": 30,
                        "output_tokens": 1
                    }
                }
            }),
            json!({
                "type": "message_delta",
                "delta": {"stop_reason": "end_turn"},
                "usage": {"output_tokens": 2}
            }),
            json!({"type": "message_stop"}),
        ])
        .await;

        assert_matches!(
            events.last(),
            Some(ResponseEvent::Completed { token_usage: Some(usage), .. })
                if usage.input_tokens == 60
                    && usage.cached_input_tokens == 30
                    && usage.cache_creation_input_tokens == 20
                    && usage.cache_write_input_tokens == 20
                    && usage.output_tokens == 2
                    && usage.total_tokens == 62
        );
    }

    #[tokio::test]
    async fn parses_thinking_delta_as_reasoning() {
        let events = run_anthropic_sse(vec![
            json!({
                "type": "message_start",
                "message": {"id": "msg-1", "usage": {"input_tokens": 1, "output_tokens": 1}}
            }),
            json!({
                "type": "content_block_delta",
                "index": 0,
                "delta": {"type": "thinking_delta", "thinking": "think"}
            }),
            json!({
                "type": "content_block_delta",
                "index": 0,
                "delta": {"type": "signature_delta", "signature": "signature"}
            }),
            json!({
                "type": "message_delta",
                "delta": {"stop_reason": "end_turn"},
                "usage": {"output_tokens": 2}
            }),
            json!({"type": "message_stop"}),
        ])
        .await;

        assert_matches!(
            events[1],
            ResponseEvent::OutputItemAdded(ResponseItem::Reasoning { .. })
        );
        assert_matches!(
            &events[2],
            ResponseEvent::ReasoningContentDelta { delta, content_index: 0 }
                if delta == "think"
        );
        assert_matches!(
            &events[3],
            ResponseEvent::OutputItemDone(ResponseItem::Reasoning {
                content: Some(content),
                encrypted_content: Some(encrypted_content),
                ..
            }) if encrypted_content == "signature"
                && content == &vec![ReasoningItemContent::ReasoningText {
                    text: "think".to_string(),
                }]
        );
        assert_matches!(
            &events[4],
            ResponseEvent::Completed { response_id, end_turn, .. }
                if response_id == "msg-1" && end_turn == &Some(true)
        );
    }

    #[tokio::test]
    async fn parses_redacted_thinking_as_reasoning() {
        let events = run_anthropic_sse(vec![
            json!({
                "type": "message_start",
                "message": {"id": "msg-1", "usage": {"input_tokens": 1, "output_tokens": 1}}
            }),
            json!({
                "type": "content_block_start",
                "index": 0,
                "content_block": {"type": "redacted_thinking", "data": "redacted-data"}
            }),
            json!({
                "type": "message_delta",
                "delta": {"stop_reason": "end_turn"},
                "usage": {"output_tokens": 2}
            }),
            json!({"type": "message_stop"}),
        ])
        .await;

        assert_matches!(
            events[1],
            ResponseEvent::OutputItemAdded(ResponseItem::Reasoning { .. })
        );
        assert_matches!(
            &events[2],
            ResponseEvent::OutputItemDone(ResponseItem::Reasoning {
                content: None,
                encrypted_content: Some(encrypted_content),
                ..
            }) if encrypted_content == "redacted-data"
        );
    }

    #[tokio::test]
    async fn parses_streaming_tool_use() {
        let events = run_anthropic_sse_results(
            vec![
                json!({
                    "type": "message_start",
                    "message": {"id": "msg-1", "usage": {"input_tokens": 1, "output_tokens": 1}}
                }),
                json!({
                    "type": "content_block_start",
                    "index": 0,
                    "content_block": {
                        "type": "tool_use",
                        "id": "toolu-1",
                        "name": "mcp__calendar__lookup_order",
                        "input": {}
                    }
                }),
                json!({
                    "type": "content_block_delta",
                    "index": 0,
                    "delta": {"type": "input_json_delta", "partial_json": "{\"id\":\"ord_123\"}"}
                }),
                json!({
                    "type": "message_delta",
                    "delta": {"stop_reason": "tool_use"},
                    "usage": {"output_tokens": 5}
                }),
                json!({"type": "message_stop"}),
            ],
            AnthropicToolNameMap::from([(
                "mcp__calendar__lookup_order".to_string(),
                crate::endpoint::anthropic::AnthropicToolName {
                    namespace: Some("mcp__calendar__".to_string()),
                    name: "lookup_order".to_string(),
                    custom: false,
                },
            )]),
        )
        .await
        .into_iter()
        .map(Result::unwrap)
        .collect::<Vec<_>>();

        assert_matches!(
            events[1],
            ResponseEvent::OutputItemAdded(ResponseItem::FunctionCall { .. })
        );
        assert_matches!(
            &events[2],
            ResponseEvent::ToolCallInputDelta { item_id, call_id: Some(call_id), delta }
                if item_id == "toolu-1" && call_id == "toolu-1" && delta == "{\"id\":\"ord_123\"}"
        );
        assert_matches!(
            &events[3],
            ResponseEvent::OutputItemDone(ResponseItem::FunctionCall {
                namespace,
                name,
                arguments,
                call_id,
                ..
            }) if namespace.as_deref() == Some("mcp__calendar__")
                && name == "lookup_order"
                && arguments == "{\"id\":\"ord_123\"}"
                && call_id == "toolu-1"
        );
        assert_matches!(
            &events[4],
            ResponseEvent::Completed { end_turn, .. } if end_turn == &Some(false)
        );
    }

    #[tokio::test]
    async fn message_id_is_stable_when_tool_use_follows_text() {
        let events = run_anthropic_sse(vec![
            json!({
                "type": "message_start",
                "message": {"id": "msg-1", "usage": {"input_tokens": 1, "output_tokens": 1}}
            }),
            json!({
                "type": "content_block_start",
                "index": 0,
                "content_block": {"type": "text", "text": ""}
            }),
            json!({
                "type": "content_block_delta",
                "index": 0,
                "delta": {"type": "text_delta", "text": "preamble"}
            }),
            json!({
                "type": "content_block_start",
                "index": 1,
                "content_block": {
                    "type": "tool_use",
                    "id": "toolu-1",
                    "name": "shell",
                    "input": {"cmd": "ls"}
                }
            }),
            json!({
                "type": "message_delta",
                "delta": {"stop_reason": "tool_use"},
                "usage": {"output_tokens": 5}
            }),
            json!({"type": "message_stop"}),
        ])
        .await;

        let added_id = assert_matches!(
            &events[1],
            ResponseEvent::OutputItemAdded(ResponseItem::Message { id, .. }) => id.clone()
        );
        assert_matches!(
            &events[2],
            ResponseEvent::OutputTextDelta(text) if text == "preamble"
        );
        let done_id = assert_matches!(
            &events[4],
            ResponseEvent::OutputItemDone(ResponseItem::Message { id, .. }) => id.clone()
        );
        assert_matches!(added_id.as_ref(), Some(id) if id.as_str().starts_with("msg_"));
        assert_eq!(added_id, done_id);
        assert_matches!(
            &events[5],
            ResponseEvent::OutputItemDone(ResponseItem::FunctionCall { call_id, .. })
                if call_id == "toolu-1"
        );
    }

    #[tokio::test]
    async fn reports_truncated_tool_use_json_before_emitting_done_item() {
        let events = run_anthropic_sse_results(
            vec![
                json!({
                    "type": "message_start",
                    "message": {"id": "msg-1", "usage": {"input_tokens": 1, "output_tokens": 1}}
                }),
                json!({
                    "type": "content_block_start",
                    "index": 0,
                    "content_block": {
                        "type": "tool_use",
                        "id": "toolu-1",
                        "name": "get_weather",
                        "input": {}
                    }
                }),
                json!({
                    "type": "content_block_delta",
                    "index": 0,
                    "delta": {"type": "input_json_delta", "partial_json": "{\"city\":\"Hangzhou\",\"days\":["}
                }),
                json!({
                    "type": "message_delta",
                    "delta": {"stop_reason": "max_tokens"},
                    "usage": {"output_tokens": 64000}
                }),
                json!({"type": "message_stop"}),
            ],
            AnthropicToolNameMap::new(),
        )
        .await;

        let error = events
            .iter()
            .find_map(|event| match event {
                Err(ApiError::InvalidToolArguments(error)) => Some(error),
                _ => None,
            })
            .expect("truncated tool arguments should return a typed error");
        assert_eq!(error.tool_name, "get_weather");
        assert_eq!(error.call_id, "toolu-1");
        assert!(error.argument_bytes > 0);
        assert!(error.message.contains("invalid JSON arguments"));
        assert!(error.to_string().contains("toolu-1"));
        assert!(!events.iter().any(|event| matches!(
            event,
            Ok(ResponseEvent::OutputItemDone(
                ResponseItem::FunctionCall { .. }
            ))
        )));
        assert!(
            !events
                .iter()
                .any(|event| matches!(event, Ok(ResponseEvent::Completed { .. })))
        );
    }

    #[tokio::test]
    async fn reports_non_object_tool_use_json_before_emitting_done_item() {
        let events = run_anthropic_sse_results(
            vec![
                json!({
                    "type": "message_start",
                    "message": {"id": "msg-1", "usage": {"input_tokens": 1, "output_tokens": 1}}
                }),
                json!({
                    "type": "content_block_start",
                    "index": 0,
                    "content_block": {
                        "type": "tool_use",
                        "id": "toolu-1",
                        "name": "get_weather",
                        "input": {}
                    }
                }),
                json!({
                    "type": "content_block_delta",
                    "index": 0,
                    "delta": {"type": "input_json_delta", "partial_json": "[]"}
                }),
                json!({"type": "message_stop"}),
            ],
            AnthropicToolNameMap::new(),
        )
        .await;

        let error = events
            .iter()
            .find_map(|event| match event {
                Err(ApiError::InvalidToolArguments(error)) => Some(error),
                _ => None,
            })
            .expect("non-object tool arguments should return a typed error");
        assert_eq!(error.tool_name, "get_weather");
        assert_eq!(error.call_id, "toolu-1");
        assert!(
            error
                .message
                .contains("arguments must be a JSON object, got an array")
        );
        assert!(!events.iter().any(|event| matches!(
            event,
            Ok(ResponseEvent::OutputItemDone(
                ResponseItem::FunctionCall { .. }
            ))
        )));
    }

    #[tokio::test]
    async fn emits_empty_tool_use_arguments_as_empty_object() {
        let events = run_anthropic_sse(vec![
            json!({
                "type": "content_block_start",
                "index": 0,
                "content_block": {
                    "type": "tool_use",
                    "id": "toolu-1",
                    "name": "get_weather",
                    "input": {}
                }
            }),
            json!({"type": "message_stop"}),
        ])
        .await;

        assert_matches!(
            &events[2],
            ResponseEvent::OutputItemDone(ResponseItem::FunctionCall { arguments, .. })
                if arguments == "{}"
        );
    }

    #[tokio::test]
    async fn tool_use_forces_end_turn_false_even_when_stop_reason_is_end_turn() {
        let events = run_anthropic_sse(vec![
            json!({
                "type": "message_start",
                "message": {"id": "msg-1", "usage": {"input_tokens": 1, "output_tokens": 1}}
            }),
            json!({
                "type": "content_block_start",
                "index": 0,
                "content_block": {
                    "type": "tool_use",
                    "id": "toolu-1",
                    "name": "get_weather",
                    "input": {}
                }
            }),
            json!({
                "type": "content_block_delta",
                "index": 0,
                "delta": {"type": "input_json_delta", "partial_json": "{\"city\":\"Hangzhou\"}"}
            }),
            json!({
                "type": "message_delta",
                "delta": {"stop_reason": "end_turn"},
                "usage": {"output_tokens": 5}
            }),
            json!({"type": "message_stop"}),
        ])
        .await;

        assert_matches!(
            events.last(),
            Some(ResponseEvent::Completed { end_turn, .. }) if end_turn == &Some(false)
        );
    }

    #[tokio::test]
    async fn separate_reasoning_blocks_and_streams_get_distinct_ids() {
        let first_events = run_anthropic_sse(vec![
            json!({
                "type": "message_start",
                "message": {"id": "msg-1", "usage": {"input_tokens": 1, "output_tokens": 1}}
            }),
            json!({
                "type": "content_block_start",
                "index": 0,
                "content_block": {"type": "thinking", "thinking": ""}
            }),
            json!({
                "type": "content_block_delta",
                "index": 0,
                "delta": {"type": "thinking_delta", "thinking": "first thought"}
            }),
            json!({
                "type": "content_block_delta",
                "index": 0,
                "delta": {"type": "signature_delta", "signature": "sig-1"}
            }),
            json!({"type": "content_block_stop", "index": 0}),
            json!({
                "type": "content_block_start",
                "index": 1,
                "content_block": {"type": "redacted_thinking", "data": "redacted-1"}
            }),
            json!({"type": "content_block_stop", "index": 1}),
            json!({
                "type": "content_block_start",
                "index": 2,
                "content_block": {"type": "text", "text": ""}
            }),
            json!({
                "type": "content_block_delta",
                "index": 2,
                "delta": {"type": "text_delta", "text": "hello"}
            }),
            json!({"type": "content_block_stop", "index": 2}),
            json!({"type": "message_stop"}),
        ])
        .await;

        let mut added_ids = Vec::new();
        let mut done_ids = Vec::new();
        let mut first_message_added_pos = None;
        let mut last_reasoning_done_pos = None;
        for (pos, event) in first_events.iter().enumerate() {
            match event {
                ResponseEvent::OutputItemAdded(ResponseItem::Reasoning { id, .. }) => {
                    added_ids.push(id.clone());
                }
                ResponseEvent::OutputItemDone(ResponseItem::Reasoning { id, .. }) => {
                    done_ids.push(id.clone());
                    last_reasoning_done_pos = Some(pos);
                }
                ResponseEvent::OutputItemAdded(ResponseItem::Message { .. }) => {
                    first_message_added_pos = Some(pos);
                }
                _ => {}
            }
        }
        assert_eq!(added_ids.len(), 2);
        assert_eq!(added_ids, done_ids);
        assert!(
            done_ids
                .iter()
                .all(|id| id.as_deref().is_some_and(|id| id.starts_with("rs_")))
        );
        assert_ne!(done_ids[0], done_ids[1]);
        assert!(
            last_reasoning_done_pos < first_message_added_pos,
            "reasoning blocks must finish before assistant text starts"
        );

        let second_events = run_anthropic_sse(vec![
            json!({
                "type": "message_start",
                "message": {"id": "msg-2", "usage": {"input_tokens": 1, "output_tokens": 1}}
            }),
            json!({
                "type": "content_block_delta",
                "index": 0,
                "delta": {"type": "thinking_delta", "thinking": "second thought"}
            }),
            json!({"type": "message_stop"}),
        ])
        .await;
        let second_done_id = second_events.iter().find_map(|event| match event {
            ResponseEvent::OutputItemDone(ResponseItem::Reasoning { id, .. }) => id.clone(),
            _ => None,
        });
        assert!(
            second_done_id
                .as_deref()
                .is_some_and(|id| id.starts_with("rs_"))
        );
        assert_ne!(second_done_id, done_ids[0]);
        assert_ne!(second_done_id, done_ids[1]);
    }

    #[tokio::test]
    async fn stop_reason_max_tokens_and_refusal_error_while_stop_sequence_ends_turn() {
        for reason in ["max_tokens", "refusal"] {
            let results = run_anthropic_sse_results(
                vec![
                    json!({
                        "type": "message_start",
                        "message": {"id": "msg-1", "usage": {"input_tokens": 1, "output_tokens": 1}}
                    }),
                    json!({
                        "type": "content_block_start",
                        "index": 0,
                        "content_block": {"type": "text", "text": ""}
                    }),
                    json!({
                        "type": "content_block_delta",
                        "index": 0,
                        "delta": {"type": "text_delta", "text": "partial"}
                    }),
                    json!({
                        "type": "message_delta",
                        "delta": {"stop_reason": reason},
                        "usage": {"output_tokens": 5}
                    }),
                    json!({"type": "message_stop"}),
                ],
                AnthropicToolNameMap::new(),
            )
            .await;

            assert!(
                results.iter().any(|event| matches!(
                    event,
                    Err(ApiError::Stream(msg)) if msg.contains(reason)
                )),
                "expected stream error for stop_reason={reason}"
            );
            assert!(
                !results
                    .iter()
                    .any(|event| matches!(event, Ok(ResponseEvent::Completed { .. })))
            );
        }

        let events = run_anthropic_sse(vec![
            json!({
                "type": "message_start",
                "message": {"id": "msg-2", "usage": {"input_tokens": 1, "output_tokens": 1}}
            }),
            json!({
                "type": "content_block_delta",
                "index": 0,
                "delta": {"type": "text_delta", "text": "done"}
            }),
            json!({
                "type": "message_delta",
                "delta": {"stop_reason": "stop_sequence"},
                "usage": {"output_tokens": 2}
            }),
            json!({"type": "message_stop"}),
        ])
        .await;
        assert_matches!(
            events.last(),
            Some(ResponseEvent::Completed { end_turn, .. }) if end_turn == &Some(true)
        );
    }

    #[tokio::test]
    async fn parses_custom_tool_use_as_custom_tool_call() {
        let events = run_anthropic_sse_results(
            vec![
                json!({
                    "type": "message_start",
                    "message": {"id": "msg-1", "usage": {"input_tokens": 1, "output_tokens": 1}}
                }),
                json!({
                    "type": "content_block_start",
                    "index": 0,
                    "content_block": {
                        "type": "tool_use",
                        "id": "toolu-custom",
                        "name": "apply_patch",
                        "input": {}
                    }
                }),
                json!({
                    "type": "content_block_delta",
                    "index": 0,
                    "delta": {"type": "input_json_delta", "partial_json": "{\"input\":\"*** Begin Patch\\n*** End Patch\"}"}
                }),
                json!({
                    "type": "message_delta",
                    "delta": {"stop_reason": "tool_use"},
                    "usage": {"output_tokens": 5}
                }),
                json!({"type": "message_stop"}),
            ],
            AnthropicToolNameMap::from([(
                "apply_patch".to_string(),
                crate::endpoint::anthropic::AnthropicToolName {
                    namespace: None,
                    name: "apply_patch".to_string(),
                    custom: true,
                },
            )]),
        )
        .await
        .into_iter()
        .map(Result::unwrap)
        .collect::<Vec<_>>();

        assert_matches!(
            events[1],
            ResponseEvent::OutputItemAdded(ResponseItem::CustomToolCall { .. })
        );
        assert_matches!(
            &events[3],
            ResponseEvent::OutputItemDone(ResponseItem::CustomToolCall {
                call_id,
                name,
                input,
                ..
            }) if call_id == "toolu-custom"
                && name == "apply_patch"
                && input == "*** Begin Patch\n*** End Patch"
        );
    }

    #[tokio::test]
    async fn closes_text_message_before_interleaved_thinking_and_next_text_block() {
        let events = run_anthropic_sse(vec![
            json!({
                "type": "message_start",
                "message": {"id": "msg-1", "usage": {"input_tokens": 1, "output_tokens": 1}}
            }),
            json!({
                "type": "content_block_start",
                "index": 0,
                "content_block": {"type": "text", "text": ""}
            }),
            json!({
                "type": "content_block_delta",
                "index": 0,
                "delta": {"type": "text_delta", "text": "first"}
            }),
            json!({"type": "content_block_stop", "index": 0}),
            json!({
                "type": "content_block_delta",
                "index": 1,
                "delta": {"type": "thinking_delta", "thinking": "hmm"}
            }),
            json!({"type": "content_block_stop", "index": 1}),
            json!({
                "type": "content_block_start",
                "index": 2,
                "content_block": {"type": "text", "text": ""}
            }),
            json!({
                "type": "content_block_delta",
                "index": 2,
                "delta": {"type": "text_delta", "text": "second"}
            }),
            json!({"type": "content_block_stop", "index": 2}),
            json!({
                "type": "message_delta",
                "delta": {"stop_reason": "end_turn"},
                "usage": {"output_tokens": 5}
            }),
            json!({"type": "message_stop"}),
        ])
        .await;

        assert_matches!(
            events[1],
            ResponseEvent::OutputItemAdded(ResponseItem::Message { .. })
        );
        assert_matches!(events[2], ResponseEvent::OutputTextDelta(_));
        assert_matches!(
            events[3],
            ResponseEvent::OutputItemDone(ResponseItem::Message { .. })
        );
        assert_matches!(
            events[4],
            ResponseEvent::OutputItemAdded(ResponseItem::Reasoning { .. })
        );
        assert_matches!(events[5], ResponseEvent::ReasoningContentDelta { .. });
        assert_matches!(
            events[6],
            ResponseEvent::OutputItemDone(ResponseItem::Reasoning { .. })
        );
        assert_matches!(
            events[7],
            ResponseEvent::OutputItemAdded(ResponseItem::Message { .. })
        );
        assert_matches!(events[8], ResponseEvent::OutputTextDelta(_));
        assert_matches!(
            events[9],
            ResponseEvent::OutputItemDone(ResponseItem::Message { .. })
        );
    }
}
