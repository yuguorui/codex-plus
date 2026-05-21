use crate::common::ResponseEvent;
use crate::common::ResponseStream;
use crate::endpoint::chat::ChatToolNameMap;
use crate::endpoint::chat::encode_chat_extra_content;
use crate::endpoint::chat::merge_chat_extra_content;
use crate::error::ApiError;
use crate::rate_limits::parse_all_rate_limits;
use crate::telemetry::SseTelemetry;
use codex_client::ByteStream;
use codex_client::StreamResponse;
use codex_protocol::ResponseItemId;
use codex_protocol::models::ContentItem;
use codex_protocol::models::ReasoningItemContent;
use codex_protocol::models::ResponseItem;
use codex_protocol::protocol::TokenUsage;
use eventsource_stream::Eventsource;
use futures::StreamExt;
use serde::Deserialize;
use std::collections::BTreeMap;
use std::sync::Arc;
use std::sync::OnceLock;
use std::time::Duration;
use tokio::sync::mpsc;
use tokio::time::Instant;
use tokio::time::timeout;
use tracing::debug;
use tracing::trace;

const OPENAI_MODEL_HEADER: &str = "openai-model";
const REQUEST_ID_HEADER: &str = "x-request-id";

pub fn spawn_chat_response_stream(
    stream_response: StreamResponse,
    idle_timeout: Duration,
    telemetry: Option<Arc<dyn SseTelemetry>>,
    turn_state: Option<Arc<OnceLock<String>>>,
    tool_names: ChatToolNameMap,
) -> ResponseStream {
    let rate_limit_snapshots = parse_all_rate_limits(&stream_response.headers);
    let server_model = stream_response
        .headers
        .get(OPENAI_MODEL_HEADER)
        .and_then(|v| v.to_str().ok())
        .map(ToString::to_string);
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
        if let Some(model) = server_model {
            let _ = tx_event.send(Ok(ResponseEvent::ServerModel(model))).await;
        }
        for snapshot in rate_limit_snapshots {
            let _ = tx_event.send(Ok(ResponseEvent::RateLimits(snapshot))).await;
        }
        process_chat_sse(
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
struct ChatChunk {
    id: Option<String>,
    #[serde(default)]
    choices: Option<Vec<ChatChoice>>,
    usage: Option<ChatUsage>,
}

#[derive(Debug, Deserialize)]
struct ChatErrorEvent {
    error: ChatError,
}

#[derive(Debug, Deserialize)]
struct ChatError {
    message: String,
}

#[derive(Debug, Deserialize)]
struct ChatChoice {
    #[serde(default)]
    delta: Option<ChatDelta>,
    finish_reason: Option<String>,
}

#[derive(Debug, Deserialize, Default)]
struct ChatDelta {
    content: Option<String>,
    reasoning_content: Option<String>,
    tool_calls: Option<Vec<ChatToolCallDelta>>,
    #[serde(default)]
    extra_content: Option<serde_json::Value>,
}

#[derive(Debug, Deserialize)]
struct ChatToolCallDelta {
    #[serde(default)]
    index: Option<usize>,
    id: Option<String>,
    function: Option<ChatFunctionDelta>,
    #[serde(default)]
    extra_content: Option<serde_json::Value>,
}

#[derive(Debug, Deserialize)]
struct ChatFunctionDelta {
    name: Option<String>,
    arguments: Option<String>,
}

#[derive(Debug, Deserialize)]
struct ChatUsage {
    #[serde(default)]
    prompt_tokens: i64,
    #[serde(default)]
    completion_tokens: i64,
    #[serde(default)]
    total_tokens: Option<i64>,
    prompt_tokens_details: Option<PromptTokensDetails>,
    completion_tokens_details: Option<CompletionTokensDetails>,
}

#[derive(Debug, Deserialize)]
struct PromptTokensDetails {
    cached_tokens: Option<i64>,
}

#[derive(Debug, Deserialize)]
struct CompletionTokensDetails {
    reasoning_tokens: Option<i64>,
}

impl From<ChatUsage> for TokenUsage {
    fn from(value: ChatUsage) -> Self {
        Self {
            input_tokens: value.prompt_tokens,
            cached_input_tokens: value
                .prompt_tokens_details
                .and_then(|details| details.cached_tokens)
                .unwrap_or_default(),
            cache_creation_input_tokens: 0,
            cache_write_input_tokens: 0,
            output_tokens: value.completion_tokens,
            reasoning_output_tokens: value
                .completion_tokens_details
                .and_then(|details| details.reasoning_tokens)
                .unwrap_or_default(),
            total_tokens: value
                .total_tokens
                .unwrap_or_else(|| value.prompt_tokens.saturating_add(value.completion_tokens)),
            codex_rollout_budget_units: None,
        }
    }
}

#[derive(Default)]
struct ChatStreamState {
    response_id: Option<String>,
    tool_names: ChatToolNameMap,
    content: TextAccumulator,
    reasoning: ReasoningAccumulator,
    tool_calls: BTreeMap<usize, ToolCallAccumulator>,
    last_tool_call_index: Option<usize>,
    pending_extra_content: Option<serde_json::Value>,
    finished: bool,
    token_usage: Option<TokenUsage>,
}

#[derive(Clone, Copy, Default, PartialEq, Eq)]
enum StreamItemState {
    #[default]
    Pending,
    Streaming,
}

impl StreamItemState {
    fn start(&mut self) -> bool {
        if *self == Self::Streaming {
            return false;
        }
        *self = Self::Streaming;
        true
    }
}

#[derive(Default)]
struct TextAccumulator {
    text: String,
    id: Option<ResponseItemId>,
    extra_content: Option<serde_json::Value>,
    state: StreamItemState,
}

#[derive(Default)]
struct ReasoningAccumulator {
    text: String,
    id: Option<ResponseItemId>,
    state: StreamItemState,
}

enum ToolCallAccumulator {
    Pending(PendingToolCall),
    Started(StartedToolCall),
}

impl Default for ToolCallAccumulator {
    fn default() -> Self {
        Self::Pending(PendingToolCall::default())
    }
}

#[derive(Default)]
struct PendingToolCall {
    id: String,
    raw_name: String,
    arguments: String,
    extra_content: Option<serde_json::Value>,
}

struct StartedToolCall {
    id: String,
    synthetic_id: bool,
    namespace: Option<String>,
    name: String,
    custom: bool,
    arguments: String,
    emitted_argument_bytes: usize,
    extra_content: Option<serde_json::Value>,
}

impl TextAccumulator {
    async fn push(
        &mut self,
        content: String,
        tx_event: &mpsc::Sender<Result<ResponseEvent, ApiError>>,
    ) {
        let id = self
            .id
            .get_or_insert_with(|| ResponseItemId::with_suffix("msg", uuid::Uuid::new_v4()))
            .clone();
        if self.state.start() {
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
        self.text.push_str(&content);
        let _ = tx_event
            .send(Ok(ResponseEvent::OutputTextDelta(content)))
            .await;
    }

    async fn finish(&mut self, tx_event: &mpsc::Sender<Result<ResponseEvent, ApiError>>) {
        if self.text.is_empty() {
            return;
        }
        let encrypted_content = self
            .extra_content
            .take()
            .as_ref()
            .and_then(encode_chat_extra_content);
        let _ = tx_event
            .send(Ok(ResponseEvent::OutputItemDone(ResponseItem::Message {
                encrypted_content,
                status: None,
                id: self.id.take(),
                role: "assistant".to_string(),
                content: vec![ContentItem::OutputText {
                    text: std::mem::take(&mut self.text),
                    annotations: None,
                    logprobs: None,
                }],
                phase: None,
                internal_chat_message_metadata_passthrough: None,
            })))
            .await;
        self.state = StreamItemState::Pending;
    }
}

impl ReasoningAccumulator {
    async fn push(
        &mut self,
        reasoning_content: String,
        tx_event: &mpsc::Sender<Result<ResponseEvent, ApiError>>,
    ) {
        let id = self
            .id
            .get_or_insert_with(|| ResponseItemId::with_suffix("rs", uuid::Uuid::new_v4()))
            .clone();
        if self.state.start() {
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
        self.text.push_str(&reasoning_content);
        let _ = tx_event
            .send(Ok(ResponseEvent::ReasoningContentDelta {
                delta: reasoning_content,
                content_index: 0,
            }))
            .await;
    }

    async fn finish(&mut self, tx_event: &mpsc::Sender<Result<ResponseEvent, ApiError>>) {
        if self.state != StreamItemState::Streaming {
            return;
        }
        let _ = tx_event
            .send(Ok(ResponseEvent::OutputItemDone(ResponseItem::Reasoning {
                id: self.id.take(),
                summary: Vec::new(),
                content: Some(vec![ReasoningItemContent::ReasoningText {
                    text: std::mem::take(&mut self.text),
                }]),
                encrypted_content: None,
                internal_chat_message_metadata_passthrough: None,
            })))
            .await;
        self.state = StreamItemState::Pending;
    }
}

impl ToolCallAccumulator {
    fn id(&self) -> Option<&str> {
        let id = match self {
            ToolCallAccumulator::Pending(pending) => pending.id.as_str(),
            ToolCallAccumulator::Started(started) if !started.synthetic_id => started.id.as_str(),
            ToolCallAccumulator::Started(_) => "",
        };
        (!id.is_empty()).then_some(id)
    }

    fn is_awaiting_name(&self) -> bool {
        matches!(self, ToolCallAccumulator::Pending(pending) if pending.raw_name.is_empty())
    }

    fn has_extra_content(&self) -> bool {
        match self {
            ToolCallAccumulator::Pending(pending) => pending.extra_content.is_some(),
            ToolCallAccumulator::Started(started) => started.extra_content.is_some(),
        }
    }

    fn merge_extra_content(&mut self, incoming: Option<serde_json::Value>) {
        match self {
            ToolCallAccumulator::Pending(pending) => {
                merge_chat_extra_content(&mut pending.extra_content, incoming);
            }
            ToolCallAccumulator::Started(started) => {
                merge_chat_extra_content(&mut started.extra_content, incoming);
            }
        }
    }

    async fn push_delta(
        &mut self,
        index: usize,
        delta: ChatToolCallDelta,
        tool_names: &ChatToolNameMap,
        tx_event: &mpsc::Sender<Result<ResponseEvent, ApiError>>,
    ) {
        match self {
            ToolCallAccumulator::Pending(pending) => {
                pending.append_delta_fields(delta);
                let Some(mut started_tool_call) = pending.start(index, tool_names) else {
                    return;
                };
                started_tool_call.emit_start(tx_event).await;
                started_tool_call.emit_new_arguments(index, tx_event).await;
                *self = ToolCallAccumulator::Started(started_tool_call);
            }
            ToolCallAccumulator::Started(started) => {
                started.append_delta_fields(delta);
                started.emit_new_arguments(index, tx_event).await;
            }
        }
    }

    async fn finish(
        self,
        tx_event: &mpsc::Sender<Result<ResponseEvent, ApiError>>,
    ) -> Result<(), ApiError> {
        match self {
            ToolCallAccumulator::Pending(_) => Err(ApiError::Stream(
                "chat tool call missing function name".to_string(),
            )),
            ToolCallAccumulator::Started(started) => started.finish(tx_event).await,
        }
    }
}

impl PendingToolCall {
    fn append_delta_fields(&mut self, delta: ChatToolCallDelta) {
        if self.id.is_empty()
            && let Some(id) = non_empty(delta.id)
        {
            self.id = id;
        }
        if let Some(function_delta) = delta.function {
            append_non_empty(&mut self.raw_name, function_delta.name);
            append_non_empty(&mut self.arguments, function_delta.arguments);
        }
        merge_chat_extra_content(&mut self.extra_content, delta.extra_content);
    }

    fn start(&self, index: usize, tool_names: &ChatToolNameMap) -> Option<StartedToolCall> {
        if self.raw_name.is_empty() {
            return None;
        }
        let (namespace, name, custom) = match tool_names.get(&self.raw_name) {
            Some(tool_name) => (
                tool_name.namespace.clone(),
                tool_name.name.clone(),
                tool_name.custom,
            ),
            None => (None, self.raw_name.clone(), false),
        };
        // Some OpenAI-compatible providers omit tool_call.id. The rest of Codex requires a
        // non-empty, stable id to match outputs, so synthesize one from the stream index.
        let (id, synthetic_id) = if self.id.is_empty() {
            (format!("call_{index}"), true)
        } else {
            (self.id.clone(), false)
        };
        Some(StartedToolCall {
            id,
            synthetic_id,
            namespace,
            name,
            custom,
            arguments: self.arguments.clone(),
            emitted_argument_bytes: 0,
            extra_content: self.extra_content.clone(),
        })
    }
}

impl StartedToolCall {
    fn append_delta_fields(&mut self, delta: ChatToolCallDelta) {
        if !self.synthetic_id
            && self.id.is_empty()
            && let Some(id) = non_empty(delta.id)
        {
            self.id = id;
        }
        if let Some(function_delta) = delta.function {
            append_non_empty(&mut self.arguments, function_delta.arguments);
        }
        merge_chat_extra_content(&mut self.extra_content, delta.extra_content);
    }

    async fn emit_start(&self, tx_event: &mpsc::Sender<Result<ResponseEvent, ApiError>>) {
        let item = if self.custom {
            ResponseItem::CustomToolCall {
                encrypted_content: None,
                id: None,
                status: None,
                call_id: self.id.clone(),
                name: self.name.clone(),
                namespace: self.namespace.clone(),
                input: String::new(),
                internal_chat_message_metadata_passthrough: None,
            }
        } else {
            ResponseItem::FunctionCall {
                encrypted_content: None,
                status: None,
                id: None,
                name: self.name.clone(),
                namespace: self.namespace.clone(),
                arguments: String::new(),
                encrypted_function_args: None,
                call_id: self.id.clone(),
                internal_chat_message_metadata_passthrough: None,
            }
        };
        let _ = tx_event
            .send(Ok(ResponseEvent::OutputItemAdded(item)))
            .await;
    }

    async fn emit_new_arguments(
        &mut self,
        index: usize,
        tx_event: &mpsc::Sender<Result<ResponseEvent, ApiError>>,
    ) {
        if self.emitted_argument_bytes == self.arguments.len() {
            return;
        }
        let delta = self.arguments[self.emitted_argument_bytes..].to_string();
        self.emitted_argument_bytes = self.arguments.len();
        let item_id = if self.id.is_empty() {
            format!("chat_tool_{index}")
        } else {
            self.id.clone()
        };
        let _ = tx_event
            .send(Ok(ResponseEvent::ToolCallInputDelta {
                item_id,
                call_id: Some(self.id.clone()),
                delta,
            }))
            .await;
    }

    async fn finish(
        self,
        tx_event: &mpsc::Sender<Result<ResponseEvent, ApiError>>,
    ) -> Result<(), ApiError> {
        let encrypted_content = self
            .extra_content
            .as_ref()
            .and_then(encode_chat_extra_content);
        let item = if self.custom {
            ResponseItem::CustomToolCall {
                encrypted_content,
                id: None,
                status: None,
                call_id: self.id,
                name: self.name,
                namespace: self.namespace,
                input: custom_tool_input_from_arguments(&self.arguments),
                internal_chat_message_metadata_passthrough: None,
            }
        } else {
            ResponseItem::FunctionCall {
                encrypted_content,
                status: None,
                id: None,
                name: self.name,
                namespace: self.namespace,
                arguments: self.arguments,
                encrypted_function_args: None,
                call_id: self.id,
                internal_chat_message_metadata_passthrough: None,
            }
        };
        let _ = tx_event.send(Ok(ResponseEvent::OutputItemDone(item))).await;
        Ok(())
    }
}

fn custom_tool_input_from_arguments(arguments: &str) -> String {
    match serde_json::from_str::<serde_json::Value>(arguments) {
        Ok(serde_json::Value::Object(mut object)) => match object.remove("input") {
            Some(serde_json::Value::String(input)) => input,
            _ => arguments.to_string(),
        },
        Ok(serde_json::Value::String(input)) => input,
        _ => arguments.to_string(),
    }
}

impl ChatStreamState {
    async fn apply_chunk(
        &mut self,
        chunk: ChatChunk,
        tx_event: &mpsc::Sender<Result<ResponseEvent, ApiError>>,
    ) -> Result<bool, ApiError> {
        if let Some(id) = chunk.id {
            self.response_id = Some(id);
        }
        if let Some(usage) = chunk.usage {
            self.token_usage = Some(usage.into());
        }

        let mut completed = false;
        for choice in chunk.choices.unwrap_or_default() {
            if let Some(delta) = choice.delta {
                self.apply_delta(delta, tx_event).await;
            }
            if let Some(finish_reason) = choice.finish_reason {
                match finish_reason.as_str() {
                    "stop" | "tool_calls" | "function_call" => {}
                    "length" | "content_filter" => {
                        return Err(ApiError::Stream(format!(
                            "chat completion finished with {finish_reason}"
                        )));
                    }
                    _ => {
                        return Err(ApiError::Stream(format!(
                            "chat completion finished with unknown finish reason {finish_reason}"
                        )));
                    }
                }
                let has_tool_calls = !self.tool_calls.is_empty();
                self.finished = true;
                self.finish_items(tx_event).await?;
                completed = !matches!(finish_reason.as_str(), "tool_calls" | "function_call")
                    && !has_tool_calls;
            }
        }
        Ok(completed && self.token_usage.is_some())
    }

    fn resolve_tool_call_index(&mut self, delta: &ChatToolCallDelta) -> usize {
        let index = if let Some(index) = delta.index {
            index
        } else if let Some(id) = delta.id.as_deref().filter(|id| !id.is_empty()) {
            self.tool_calls
                .iter()
                .find_map(|(&existing_index, acc)| (acc.id() == Some(id)).then_some(existing_index))
                .unwrap_or_else(|| self.next_tool_call_index())
        } else if delta
            .function
            .as_ref()
            .and_then(|function| function.name.as_deref())
            .is_some_and(|name| !name.is_empty())
        {
            self.last_tool_call_index
                .filter(|index| {
                    self.tool_calls
                        .get(index)
                        .is_some_and(ToolCallAccumulator::is_awaiting_name)
                })
                .unwrap_or_else(|| self.next_tool_call_index())
        } else {
            self.last_tool_call_index.unwrap_or(0)
        };
        self.last_tool_call_index = Some(index);
        index
    }

    fn next_tool_call_index(&self) -> usize {
        self.tool_calls
            .keys()
            .copied()
            .max()
            .map_or(0, |max| max.saturating_add(1))
    }

    async fn apply_delta(
        &mut self,
        delta: ChatDelta,
        tx_event: &mpsc::Sender<Result<ResponseEvent, ApiError>>,
    ) {
        let ChatDelta {
            content,
            reasoning_content,
            tool_calls,
            extra_content,
        } = delta;

        if let Some(reasoning_content) = non_empty(reasoning_content) {
            self.reasoning.push(reasoning_content, tx_event).await;
        }

        // Chat Completions can carry reasoning and the answer in the same assistant
        // turn. `reasoning_content` arrives first, but the finish chunk closes both
        // items. Emit the reasoning completion before the first answer delta:
        //
        //   Reasoning Added -> Reasoning Done -> Message Added -> Text Deltas -> Message Done
        //
        // If Reasoning Done arrives after Message Added, core's active-item tracking
        // consumes the Message item. The final Message Done then gets a different item
        // id, so the TUI cannot consolidate the partial streamed answer with the
        // completed message; the already-flushed first line is rendered twice.
        let has_answer_output = content.as_ref().is_some_and(|content| !content.is_empty())
            || tool_calls
                .as_ref()
                .is_some_and(|tool_calls| !tool_calls.is_empty());
        if has_answer_output {
            self.reasoning.finish(tx_event).await;
        }

        if let Some(content) = non_empty(content) {
            self.content.push(content, tx_event).await;
        }
        merge_chat_extra_content(&mut self.pending_extra_content, extra_content);

        for tool_call in tool_calls.unwrap_or_default() {
            let index = self.resolve_tool_call_index(&tool_call);
            self.tool_calls
                .entry(index)
                .or_default()
                .push_delta(index, tool_call, &self.tool_names, tx_event)
                .await;
        }
    }

    async fn finish_items(
        &mut self,
        tx_event: &mpsc::Sender<Result<ResponseEvent, ApiError>>,
    ) -> Result<(), ApiError> {
        self.reasoning.finish(tx_event).await;
        if let Some(extra_content) = self.pending_extra_content.take() {
            if !self.content.text.is_empty() {
                merge_chat_extra_content(&mut self.content.extra_content, Some(extra_content));
            } else if let Some((_, first_tool_call)) = self.tool_calls.iter_mut().next()
                && !first_tool_call.has_extra_content()
            {
                first_tool_call.merge_extra_content(Some(extra_content));
            }
        }
        self.content.finish(tx_event).await;
        self.last_tool_call_index = None;

        for (_, tool_call) in std::mem::take(&mut self.tool_calls) {
            tool_call.finish(tx_event).await?;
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
                    .unwrap_or_else(|| "chatcmpl".to_string()),
                cyber_access_program: None,
                engine_timing: None,
                token_usage: self.token_usage.take(),
                usage_metadata: None,
                reasoning_removals: None,
                end_turn: None,
            }))
            .await;
    }

    async fn finish_from_done(
        &mut self,
        tx_event: &mpsc::Sender<Result<ResponseEvent, ApiError>>,
    ) -> Result<(), ApiError> {
        if self.finished {
            return Ok(());
        }
        self.finished = true;
        self.finish_items(tx_event).await
    }
}

pub async fn process_chat_sse(
    stream: ByteStream,
    tx_event: mpsc::Sender<Result<ResponseEvent, ApiError>>,
    idle_timeout: Duration,
    telemetry: Option<Arc<dyn SseTelemetry>>,
    tool_names: ChatToolNameMap,
) {
    let mut stream = stream.eventsource();
    let mut state = ChatStreamState {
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
                debug!("SSE Error: {e:#}");
                let _ = tx_event.send(Err(ApiError::Stream(e.to_string()))).await;
                return;
            }
            Ok(None) => {
                if state.finished {
                    state.complete(&tx_event).await;
                } else {
                    let _ = tx_event
                        .send(Err(ApiError::Stream(
                            "stream closed before chat completion finished".into(),
                        )))
                        .await;
                }
                return;
            }
            Err(_) => {
                let _ = tx_event
                    .send(Err(ApiError::Stream("idle timeout waiting for SSE".into())))
                    .await;
                return;
            }
        };

        trace!("SSE event: {}", &sse.data);
        if sse.data.trim() == "[DONE]" {
            match state.finish_from_done(&tx_event).await {
                Ok(()) => state.complete(&tx_event).await,
                Err(err) => {
                    let _ = tx_event.send(Err(err)).await;
                }
            }
            return;
        }

        let chunk = match serde_json::from_str::<ChatChunk>(&sse.data) {
            Ok(chunk) => chunk,
            Err(e) => {
                if let Ok(error_event) = serde_json::from_str::<ChatErrorEvent>(&sse.data) {
                    let _ = tx_event
                        .send(Err(ApiError::Stream(error_event.error.message)))
                        .await;
                    return;
                }
                debug!("Failed to parse chat SSE event: {e}, data: {}", &sse.data);
                continue;
            }
        };

        match state.apply_chunk(chunk, &tx_event).await {
            Ok(true) => {
                state.complete(&tx_event).await;
                return;
            }
            Ok(false) => {}
            Err(err) => {
                let _ = tx_event.send(Err(err)).await;
                return;
            }
        }
    }
}

fn non_empty(value: Option<String>) -> Option<String> {
    value.filter(|value| !value.is_empty())
}

fn append_non_empty(target: &mut String, value: Option<String>) {
    if let Some(value) = non_empty(value) {
        target.push_str(&value);
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::endpoint::chat::ChatToolName;
    use assert_matches::assert_matches;
    use bytes::Bytes;
    use codex_client::TransportError;
    use futures::stream;
    use serde_json::Value;
    use serde_json::json;

    async fn run_chat_sse_results(events: Vec<Value>) -> Vec<Result<ResponseEvent, ApiError>> {
        run_chat_sse_results_with_tool_names(events, ChatToolNameMap::new()).await
    }

    async fn run_chat_sse_results_with_tool_names(
        events: Vec<Value>,
        tool_names: ChatToolNameMap,
    ) -> Vec<Result<ResponseEvent, ApiError>> {
        let mut body = String::new();
        for event in events {
            body.push_str(&format!("data: {event}\n\n"));
        }
        body.push_str("data: [DONE]\n\n");

        let stream = stream::iter(vec![Ok::<Bytes, TransportError>(Bytes::from(body))]);
        let (tx, mut rx) = mpsc::channel::<Result<ResponseEvent, ApiError>>(16);
        tokio::spawn(process_chat_sse(
            Box::pin(stream),
            tx,
            Duration::from_millis(1000),
            /*telemetry*/ None,
            tool_names,
        ));

        let mut out = Vec::new();
        while let Some(event) = rx.recv().await {
            out.push(event);
        }
        out
    }

    async fn run_chat_sse(events: Vec<Value>) -> Vec<ResponseEvent> {
        run_chat_sse_results(events)
            .await
            .into_iter()
            .map(|event| event.expect("event should parse"))
            .collect()
    }

    #[tokio::test]
    async fn parses_text_delta_and_usage() {
        let events = run_chat_sse(vec![
            json!({
                "id": "chatcmpl-1",
                "choices": [{"delta": {"content": "hel"}, "finish_reason": null}],
            }),
            json!({
                "id": "chatcmpl-1",
                "choices": [{"delta": {"content": "lo"}, "finish_reason": "stop"}],
                "usage": {
                    "prompt_tokens": 3,
                    "completion_tokens": 2,
                    "total_tokens": 5,
                    "prompt_tokens_details": {"cached_tokens": 1},
                    "completion_tokens_details": {"reasoning_tokens": 0}
                }
            }),
        ])
        .await;

        assert_matches!(events[0], ResponseEvent::Created { .. });
        assert_matches!(
            events[1],
            ResponseEvent::OutputItemAdded(ResponseItem::Message { .. })
        );
        assert_matches!(&events[2], ResponseEvent::OutputTextDelta(delta) if delta == "hel");
        assert_matches!(&events[3], ResponseEvent::OutputTextDelta(delta) if delta == "lo");
        assert_matches!(
            &events[4],
            ResponseEvent::OutputItemDone(ResponseItem::Message { role, content, .. })
                if role == "assistant"
                    && content == &vec![ContentItem::OutputText { annotations: None, logprobs: None, text: "hello".to_string() }]
        );
        assert_matches!(
            &events[5],
            ResponseEvent::Completed {
                response_id,
                token_usage: Some(TokenUsage {
                    input_tokens: 3,
                    cached_input_tokens: 1,
                    cache_creation_input_tokens: 0,
                    cache_write_input_tokens: 0,
                    output_tokens: 2,
                    reasoning_output_tokens: 0,
                    total_tokens: 5,
                    codex_rollout_budget_units: _,
                }),
                ..
            } if response_id == "chatcmpl-1"
        );
    }

    #[tokio::test]
    async fn parses_reasoning_delta() {
        let events = run_chat_sse(vec![json!({
            "id": "chatcmpl-1",
            "choices": [{
                "delta": {"reasoning_content": "think"},
                "finish_reason": "stop"
            }],
        })])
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
            ResponseEvent::OutputItemDone(ResponseItem::Reasoning { content: Some(content), .. })
                if content == &vec![ReasoningItemContent::ReasoningText {
                    text: "think".to_string()
                }]
        );
    }

    #[tokio::test]
    async fn finishes_reasoning_before_answer_content() {
        let events = run_chat_sse(vec![
            json!({
                "id": "chatcmpl-1",
                "choices": [{
                    "delta": {"reasoning_content": "think"},
                    "finish_reason": null
                }],
            }),
            json!({
                "id": "chatcmpl-1",
                "choices": [{
                    "delta": {"content": "hello"},
                    "finish_reason": null
                }],
            }),
            json!({
                "id": "chatcmpl-1",
                "choices": [{
                    "delta": {},
                    "finish_reason": "stop"
                }],
            }),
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
            ResponseEvent::OutputItemDone(ResponseItem::Reasoning { content: Some(content), .. })
                if content == &vec![ReasoningItemContent::ReasoningText {
                    text: "think".to_string()
                }]
        );
        assert_matches!(
            events[4],
            ResponseEvent::OutputItemAdded(ResponseItem::Message { .. })
        );
        assert_matches!(&events[5], ResponseEvent::OutputTextDelta(delta) if delta == "hello");
        assert_matches!(
            &events[6],
            ResponseEvent::OutputItemDone(ResponseItem::Message { role, content, .. })
                if role == "assistant"
                    && content == &vec![ContentItem::OutputText {
                        annotations: None,
                        logprobs: None,
                        text: "hello".to_string()
                    }]
        );
    }

    #[tokio::test]
    async fn parses_streaming_tool_call() {
        let events = run_chat_sse(vec![
            json!({
                "id": "chatcmpl-1",
                "choices": [{
                    "delta": {
                        "tool_calls": [{
                            "index": 0,
                            "id": "call-1",
                            "function": {"name": "shell", "arguments": "{\"cmd\":\""}
                        }]
                    },
                    "finish_reason": null
                }]
            }),
            json!({
                "id": "chatcmpl-1",
                "choices": [{
                    "delta": {
                        "tool_calls": [{
                            "index": 0,
                            "function": {"arguments": "ls\"}"}
                        }]
                    },
                    "finish_reason": "tool_calls"
                }]
            }),
        ])
        .await;

        assert_matches!(
            events[1],
            ResponseEvent::OutputItemAdded(ResponseItem::FunctionCall { .. })
        );
        assert_matches!(
            &events[2],
            ResponseEvent::ToolCallInputDelta { item_id, call_id: Some(call_id), delta }
                if item_id == "call-1" && call_id == "call-1" && delta == "{\"cmd\":\""
        );
        assert_matches!(
            &events[3],
            ResponseEvent::ToolCallInputDelta { item_id, call_id: Some(call_id), delta }
                if item_id == "call-1" && call_id == "call-1" && delta == "ls\"}"
        );
        assert_matches!(
            &events[4],
            ResponseEvent::OutputItemDone(ResponseItem::FunctionCall {
                name,
                arguments,
                call_id,
                ..
            }) if name == "shell" && arguments == "{\"cmd\":\"ls\"}" && call_id == "call-1"
        );
    }

    #[tokio::test]
    async fn empty_tool_call_id_delta_does_not_clear_existing_id() {
        let events = run_chat_sse(vec![
            json!({
                "id": "chatcmpl-1",
                "choices": [{
                    "delta": {
                        "tool_calls": [{
                            "index": 0,
                            "id": "call-1",
                            "function": {"name": "shell", "arguments": "{\"cmd\":\""}
                        }]
                    },
                    "finish_reason": null
                }]
            }),
            json!({
                "id": "chatcmpl-1",
                "choices": [{
                    "delta": {
                        "tool_calls": [{
                            "index": 0,
                            "id": "",
                            "function": {"arguments": "ls\"}"}
                        }]
                    },
                    "finish_reason": "tool_calls"
                }]
            }),
        ])
        .await;

        assert_matches!(
            &events[3],
            ResponseEvent::ToolCallInputDelta { item_id, call_id: Some(call_id), delta }
                if item_id == "call-1" && call_id == "call-1" && delta == "ls\"}"
        );
        assert_matches!(
            &events[4],
            ResponseEvent::OutputItemDone(ResponseItem::FunctionCall {
                name,
                arguments,
                call_id,
                ..
            }) if name == "shell" && arguments == "{\"cmd\":\"ls\"}" && call_id == "call-1"
        );
    }

    #[tokio::test]
    async fn missing_tool_call_id_gets_a_stable_synthetic_id() {
        let events = run_chat_sse(vec![json!({
            "id": "chatcmpl-1",
            "choices": [{
                "delta": {
                    "tool_calls": [{
                        "index": 0,
                        "function": {"name": "shell", "arguments": "{\"cmd\":\"ls\"}"}
                    }]
                },
                "finish_reason": "tool_calls"
            }]
        })])
        .await;

        assert_matches!(
            &events[2],
            ResponseEvent::ToolCallInputDelta { call_id: Some(call_id), .. }
                if call_id == "call_0"
        );
        assert_matches!(
            &events[3],
            ResponseEvent::OutputItemDone(ResponseItem::FunctionCall {
                call_id, ..
            }) if call_id == "call_0"
        );
    }

    #[tokio::test]
    async fn buffers_tool_call_arguments_until_name_arrives() {
        let events = run_chat_sse(vec![
            json!({
                "id": "chatcmpl-1",
                "choices": [{
                    "delta": {
                        "tool_calls": [{
                            "index": 0,
                            "id": "call-1",
                            "function": {"arguments": "{\"cmd\":\""}
                        }]
                    },
                    "finish_reason": null
                }]
            }),
            json!({
                "id": "chatcmpl-1",
                "choices": [{
                    "delta": {
                        "tool_calls": [{
                            "index": 0,
                            "function": {"name": "shell", "arguments": "ls\"}"}
                        }]
                    },
                    "finish_reason": "tool_calls"
                }]
            }),
        ])
        .await;

        assert_matches!(
            events[1],
            ResponseEvent::OutputItemAdded(ResponseItem::FunctionCall { .. })
        );
        assert_matches!(
            &events[2],
            ResponseEvent::ToolCallInputDelta { item_id, call_id: Some(call_id), delta }
                if item_id == "call-1" && call_id == "call-1" && delta == "{\"cmd\":\"ls\"}"
        );
        assert_matches!(
            &events[3],
            ResponseEvent::OutputItemDone(ResponseItem::FunctionCall {
                name,
                arguments,
                call_id,
                ..
            }) if name == "shell" && arguments == "{\"cmd\":\"ls\"}" && call_id == "call-1"
        );
    }

    #[tokio::test]
    async fn missing_tool_call_name_errors() {
        let events = run_chat_sse_results(vec![json!({
            "id": "chatcmpl-1",
            "choices": [{
                "delta": {
                    "tool_calls": [{
                        "index": 0,
                        "id": "call-1",
                        "function": {"arguments": "{\"cmd\":\"ls\"}"}
                    }]
                },
                "finish_reason": "tool_calls"
            }]
        })])
        .await;

        assert_matches!(
            events.last(),
            Some(Err(ApiError::Stream(message)))
                if message == "chat tool call missing function name"
        );
    }

    #[tokio::test]
    async fn parses_namespaced_streaming_tool_call() {
        let events = run_chat_sse_results_with_tool_names(
            vec![json!({
                "id": "chatcmpl-1",
                "choices": [{
                    "delta": {
                        "tool_calls": [{
                            "index": 0,
                            "id": "call-1",
                            "function": {
                                "name": "mcp__calendar__lookup_order",
                                "arguments": "{\"id\":\"ord_123\"}"
                            }
                        }]
                    },
                    "finish_reason": "tool_calls"
                }]
            })],
            ChatToolNameMap::from([(
                "mcp__calendar__lookup_order".to_string(),
                ChatToolName {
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
                && call_id == "call-1"
        );
    }

    #[tokio::test]
    async fn custom_tools_finish_as_custom_tool_calls() {
        let events = run_chat_sse_results_with_tool_names(
            vec![json!({
                "id": "chatcmpl-1",
                "choices": [{
                    "delta": {
                        "tool_calls": [{
                            "index": 0,
                            "id": "call-custom",
                            "function": {
                                "name": "apply_patch",
                                "arguments": "{\"input\":\"*** Begin Patch\\n*** End Patch\"}"
                            }
                        }]
                    },
                    "finish_reason": "tool_calls"
                }]
            })],
            ChatToolNameMap::from([(
                "apply_patch".to_string(),
                ChatToolName {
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

        let done = events.iter().find_map(|event| match event {
            ResponseEvent::OutputItemDone(ResponseItem::CustomToolCall {
                name,
                input,
                call_id,
                ..
            }) => Some((name.clone(), input.clone(), call_id.clone())),
            _ => None,
        });
        assert_eq!(
            done,
            Some((
                "apply_patch".to_string(),
                "*** Begin Patch\n*** End Patch".to_string(),
                "call-custom".to_string(),
            ))
        );
    }

    #[tokio::test]
    async fn parses_parallel_streaming_tool_calls() {
        let events = run_chat_sse(vec![json!({
            "id": "chatcmpl-1",
            "choices": [{
                "delta": {
                    "tool_calls": [
                        {
                            "index": 0,
                            "id": "call-alpha",
                            "function": {"name": "shell", "arguments": "{\"cmd\":\"printf alpha\"}"}
                        },
                        {
                            "index": 1,
                            "id": "call-beta",
                            "function": {"name": "shell", "arguments": "{\"cmd\":\"printf beta\"}"}
                        }
                    ]
                },
                "finish_reason": "tool_calls"
            }]
        })])
        .await;

        assert_matches!(
            &events[2],
            ResponseEvent::ToolCallInputDelta { item_id, call_id: Some(call_id), delta }
                if item_id == "call-alpha" && call_id == "call-alpha" && delta == "{\"cmd\":\"printf alpha\"}"
        );
        assert_matches!(
            &events[4],
            ResponseEvent::ToolCallInputDelta { item_id, call_id: Some(call_id), delta }
                if item_id == "call-beta" && call_id == "call-beta" && delta == "{\"cmd\":\"printf beta\"}"
        );
        assert_matches!(
            &events[5],
            ResponseEvent::OutputItemDone(ResponseItem::FunctionCall {
                name,
                arguments,
                call_id,
                ..
            }) if name == "shell"
                && arguments == "{\"cmd\":\"printf alpha\"}"
                && call_id == "call-alpha"
        );
        assert_matches!(
            &events[6],
            ResponseEvent::OutputItemDone(ResponseItem::FunctionCall {
                name,
                arguments,
                call_id,
                ..
            }) if name == "shell"
                && arguments == "{\"cmd\":\"printf beta\"}"
                && call_id == "call-beta"
        );
    }

    #[tokio::test]
    async fn parses_usage_only_final_chunk_details() {
        let events = run_chat_sse(vec![
            json!({
                "id": "chatcmpl-1",
                "choices": [{
                    "delta": {"content": "done"},
                    "finish_reason": "stop"
                }]
            }),
            json!({
                "id": "chatcmpl-1",
                "choices": [],
                "usage": {
                    "prompt_tokens": 11,
                    "completion_tokens": 7,
                    "total_tokens": 18,
                    "prompt_tokens_details": {"cached_tokens": 4},
                    "completion_tokens_details": {"reasoning_tokens": 3}
                }
            }),
        ])
        .await;

        assert_matches!(
            events.last(),
            Some(ResponseEvent::Completed {
                token_usage: Some(TokenUsage {
                    input_tokens: 11,
                    cached_input_tokens: 4,
                    cache_creation_input_tokens: 0,
                    cache_write_input_tokens: 0,
                    output_tokens: 7,
                    reasoning_output_tokens: 3,
                    total_tokens: 18,
                    codex_rollout_budget_units: _,
                }),
                ..
            })
        );
    }

    #[tokio::test]
    async fn done_without_finish_reason_flushes_text_item() {
        let events = run_chat_sse(vec![json!({
            "id": "chatcmpl-1",
            "choices": [{
                "delta": {"content": "done"},
                "finish_reason": null
            }]
        })])
        .await;

        assert_matches!(
            &events[3],
            ResponseEvent::OutputItemDone(ResponseItem::Message { content, .. })
                if content == &vec![ContentItem::OutputText { annotations: None, logprobs: None,
                    text: "done".to_string()
                }]
        );
        assert_matches!(&events[4], ResponseEvent::Completed { .. });
    }

    #[tokio::test]
    async fn done_without_finish_reason_flushes_tool_call() {
        let events = run_chat_sse(vec![json!({
            "id": "chatcmpl-1",
            "choices": [{
                "delta": {
                    "tool_calls": [{
                        "index": 0,
                        "id": "call-1",
                        "function": {"name": "shell", "arguments": "{\"cmd\":\"ls\"}"}
                    }]
                },
                "finish_reason": null
            }]
        })])
        .await;

        assert_matches!(
            &events[3],
            ResponseEvent::OutputItemDone(ResponseItem::FunctionCall {
                name,
                arguments,
                call_id,
                ..
            }) if name == "shell" && arguments == "{\"cmd\":\"ls\"}" && call_id == "call-1"
        );
        assert_matches!(&events[4], ResponseEvent::Completed { .. });
    }

    #[tokio::test]
    async fn length_finish_reason_errors() {
        let events = run_chat_sse_results(vec![json!({
            "id": "chatcmpl-1",
            "choices": [{
                "delta": {"content": "partial"},
                "finish_reason": "length"
            }]
        })])
        .await;

        assert_matches!(
            events.last(),
            Some(Err(ApiError::Stream(message)))
                if message == "chat completion finished with length"
        );
    }

    #[tokio::test]
    async fn content_filter_finish_reason_errors() {
        let events = run_chat_sse_results(vec![json!({
            "id": "chatcmpl-1",
            "choices": [{
                "delta": {"content": "partial"},
                "finish_reason": "content_filter"
            }]
        })])
        .await;

        assert_matches!(
            events.last(),
            Some(Err(ApiError::Stream(message)))
                if message == "chat completion finished with content_filter"
        );
    }

    #[tokio::test]
    async fn unknown_finish_reason_errors() {
        let events = run_chat_sse_results(vec![json!({
            "id": "chatcmpl-1",
            "choices": [{
                "delta": {},
                "finish_reason": "new_reason"
            }]
        })])
        .await;

        assert_matches!(
            events.last(),
            Some(Err(ApiError::Stream(message)))
                if message == "chat completion finished with unknown finish reason new_reason"
        );
    }

    #[tokio::test]
    async fn message_id_is_stable_when_tool_calls_follow_content() {
        let events = run_chat_sse(vec![
            json!({
                "id": "chatcmpl-1",
                "choices": [{
                    "delta": {"content": "preamble"},
                    "finish_reason": null
                }]
            }),
            json!({
                "id": "chatcmpl-1",
                "choices": [{
                    "delta": {
                        "tool_calls": [{
                            "index": 0,
                            "id": "call-1",
                            "function": {"name": "shell", "arguments": "{\"cmd\":\"ls\"}"}
                        }]
                    },
                    "finish_reason": "tool_calls"
                }]
            }),
        ])
        .await;

        let added_id = events.iter().find_map(|event| match event {
            ResponseEvent::OutputItemAdded(ResponseItem::Message { id, .. }) => Some(id.clone()),
            _ => None,
        });
        let done_id = events.iter().find_map(|event| match event {
            ResponseEvent::OutputItemDone(ResponseItem::Message { id, .. }) => Some(id.clone()),
            _ => None,
        });
        assert_matches!(added_id.as_ref(), Some(Some(id)) if id.as_str().starts_with("msg_"));
        assert_eq!(added_id, done_id);
        assert!(events.iter().any(|event| matches!(
            event,
            ResponseEvent::OutputItemDone(ResponseItem::FunctionCall { call_id, .. })
                if call_id == "call-1"
        )));
    }

    #[tokio::test]
    async fn reasoning_content_and_tool_calls_keep_order_and_stable_message_id() {
        let events = run_chat_sse(vec![
            json!({
                "id": "chatcmpl-1",
                "choices": [{
                    "delta": {"reasoning_content": "think"},
                    "finish_reason": null
                }]
            }),
            json!({
                "id": "chatcmpl-1",
                "choices": [{
                    "delta": {"content": "preamble"},
                    "finish_reason": null
                }]
            }),
            json!({
                "id": "chatcmpl-1",
                "choices": [{
                    "delta": {
                        "tool_calls": [{
                            "index": 0,
                            "id": "call-1",
                            "function": {"name": "shell", "arguments": "{\"cmd\":\"ls\"}"}
                        }]
                    },
                    "finish_reason": "tool_calls"
                }]
            }),
        ])
        .await;

        assert_matches!(
            events[3],
            ResponseEvent::OutputItemDone(ResponseItem::Reasoning { .. })
        );
        let added_id = assert_matches!(
            &events[4],
            ResponseEvent::OutputItemAdded(ResponseItem::Message { id, .. }) => id.clone()
        );
        assert_matches!(&events[5], ResponseEvent::OutputTextDelta(delta) if delta == "preamble");
        assert_matches!(
            events[6],
            ResponseEvent::OutputItemAdded(ResponseItem::FunctionCall { .. })
        );
        let done_id = assert_matches!(
            &events[8],
            ResponseEvent::OutputItemDone(ResponseItem::Message { id, .. }) => id.clone()
        );
        assert_matches!(added_id.as_ref(), Some(id) if id.as_str().starts_with("msg_"));
        assert_eq!(added_id, done_id);
        assert_matches!(
            &events[9],
            ResponseEvent::OutputItemDone(ResponseItem::FunctionCall { call_id, .. })
                if call_id == "call-1"
        );
    }

    #[tokio::test]
    async fn separate_messages_get_distinct_ids() {
        let (tx, mut rx) = mpsc::channel::<Result<ResponseEvent, ApiError>>(16);
        let mut accumulator = TextAccumulator::default();
        accumulator.push("first".to_string(), &tx).await;
        accumulator.finish(&tx).await;
        accumulator.push("second".to_string(), &tx).await;
        accumulator.finish(&tx).await;
        drop(tx);

        let mut added_ids = Vec::new();
        let mut done_ids = Vec::new();
        while let Some(event) = rx.recv().await {
            match event.expect("event should parse") {
                ResponseEvent::OutputItemAdded(ResponseItem::Message { id, .. }) => {
                    added_ids.push(id);
                }
                ResponseEvent::OutputItemDone(ResponseItem::Message { id, .. }) => {
                    done_ids.push(id);
                }
                _ => {}
            }
        }
        assert_eq!(added_ids.len(), 2);
        assert_eq!(added_ids, done_ids);
        assert!(done_ids.iter().all(Option::is_some));
        assert_ne!(done_ids[0], done_ids[1]);
    }

    #[tokio::test]
    async fn separate_reasoning_items_get_distinct_ids() {
        let (tx, mut rx) = mpsc::channel::<Result<ResponseEvent, ApiError>>(16);
        let mut accumulator = ReasoningAccumulator::default();
        accumulator.push("first".to_string(), &tx).await;
        accumulator.finish(&tx).await;
        accumulator.push("second".to_string(), &tx).await;
        accumulator.finish(&tx).await;
        drop(tx);

        let mut added_ids = Vec::new();
        let mut done_ids = Vec::new();
        while let Some(event) = rx.recv().await {
            match event.expect("event should parse") {
                ResponseEvent::OutputItemAdded(ResponseItem::Reasoning { id, .. }) => {
                    added_ids.push(id);
                }
                ResponseEvent::OutputItemDone(ResponseItem::Reasoning { id, .. }) => {
                    done_ids.push(id);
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
    }

    #[tokio::test]
    async fn repeated_tool_call_id_deltas_are_not_concatenated() {
        let events = run_chat_sse_results(vec![
            json!({
                "id": "chatcmpl-1",
                "choices": [{
                    "delta": {
                        "tool_calls": [{
                            "index": 0,
                            "id": "call_abc",
                            "function": {"name": "shell", "arguments": "{\"cmd\":"}
                        }]
                    },
                    "finish_reason": null
                }]
            }),
            json!({
                "id": "chatcmpl-1",
                "choices": [{
                    "delta": {
                        "tool_calls": [{
                            "index": 0,
                            "id": "call_abc",
                            "function": {"arguments": "\"ls\"}"}
                        }]
                    },
                    "finish_reason": "tool_calls"
                }]
            }),
        ])
        .await
        .into_iter()
        .map(Result::unwrap)
        .collect::<Vec<_>>();

        let added_call_id = events.iter().find_map(|event| match event {
            ResponseEvent::OutputItemAdded(ResponseItem::FunctionCall { call_id, .. }) => {
                Some(call_id.as_str())
            }
            _ => None,
        });
        let done_call_id = events.iter().find_map(|event| match event {
            ResponseEvent::OutputItemDone(ResponseItem::FunctionCall { call_id, .. }) => {
                Some(call_id.as_str())
            }
            _ => None,
        });
        assert_eq!(added_call_id, Some("call_abc"));
        assert_eq!(done_call_id, Some("call_abc"));
    }

    #[tokio::test]
    async fn finish_reason_stop_still_emits_streamed_tool_calls() {
        let events = run_chat_sse_results(vec![json!({
            "id": "chatcmpl-2",
            "choices": [{
                "delta": {
                    "tool_calls": [{
                        "index": 0,
                        "id": "call_1",
                        "function": {"name": "shell", "arguments": "{\"cmd\":\"pwd\"}"}
                    }]
                },
                "finish_reason": "stop"
            }]
        })])
        .await
        .into_iter()
        .map(Result::unwrap)
        .collect::<Vec<_>>();

        assert!(events.iter().any(|event| matches!(
            event,
            ResponseEvent::OutputItemDone(ResponseItem::FunctionCall { call_id, name, arguments, .. })
                if call_id == "call_1" && name == "shell" && arguments == "{\"cmd\":\"pwd\"}"
        )));
    }

    #[tokio::test]
    async fn gemini_tool_calls_without_index_finish_on_stop_and_preserve_thought_signature() {
        let extra = json!({
            "google": {
                "thought_signature": "sig_xyz_123"
            }
        });
        let events = run_chat_sse(vec![
            json!({
                "id": "chatcmpl-gemini-1",
                "choices": [{
                    "index": 0,
                    "delta": {
                        "role": "assistant",
                        "tool_calls": [{
                            "id": "call_gem_1",
                            "type": "function",
                            "function": {
                                "name": "exec_command",
                                "arguments": "{\"cmd\":\"ls -la\"}"
                            },
                            "extra_content": extra
                        }]
                    }
                }]
            }),
            json!({
                "id": "chatcmpl-gemini-1",
                "choices": [{
                    "index": 0,
                    "delta": {"role": "assistant"},
                    "finish_reason": "stop"
                }],
                "usage": {
                    "prompt_tokens": 27350,
                    "completion_tokens": 40,
                    "total_tokens": 27390
                }
            }),
        ])
        .await;

        let done_call = events.iter().find_map(|event| match event {
            ResponseEvent::OutputItemDone(ResponseItem::FunctionCall {
                call_id,
                name,
                arguments,
                encrypted_content,
                ..
            }) => Some((
                call_id.clone(),
                name.clone(),
                arguments.clone(),
                encrypted_content.clone(),
            )),
            _ => None,
        });
        let (call_id, name, arguments, encrypted_content) =
            done_call.expect("expected completed Gemini function call");
        assert_eq!(call_id, "call_gem_1");
        assert_eq!(name, "exec_command");
        assert_eq!(arguments, "{\"cmd\":\"ls -la\"}");
        assert_eq!(
            encrypted_content
                .as_deref()
                .and_then(crate::endpoint::chat::decode_chat_extra_content),
            Some(extra)
        );
        assert_matches!(
            events.last(),
            Some(ResponseEvent::Completed {
                token_usage: Some(TokenUsage {
                    input_tokens: 27350,
                    output_tokens: 40,
                    total_tokens: 27390,
                    ..
                }),
                ..
            })
        );
    }

    #[tokio::test]
    async fn parallel_tool_calls_without_index_get_distinct_slots_and_keep_extra_content() {
        let extra = json!({"google": {"thought_signature": "sig_parallel"}});
        let events = run_chat_sse(vec![
            json!({
                "id": "chatcmpl-gemini-2",
                "choices": [{
                    "index": 0,
                    "delta": {
                        "tool_calls": [
                            {
                                "id": "call_a",
                                "type": "function",
                                "function": {"name": "exec_command", "arguments": "{\"cmd\":\"pwd\"}"},
                                "extra_content": extra
                            },
                            {
                                "id": "call_b",
                                "type": "function",
                                "function": {"name": "exec_command", "arguments": "{\"cmd\":\"ls\"}"}
                            }
                        ]
                    }
                }]
            }),
            json!({
                "id": "chatcmpl-gemini-2",
                "choices": [{
                    "index": 0,
                    "delta": {"role": "assistant"},
                    "finish_reason": "stop"
                }]
            }),
        ])
        .await;

        let calls: Vec<_> = events
            .iter()
            .filter_map(|event| match event {
                ResponseEvent::OutputItemDone(ResponseItem::FunctionCall {
                    call_id,
                    arguments,
                    encrypted_content,
                    ..
                }) => Some((
                    call_id.as_str(),
                    arguments.as_str(),
                    encrypted_content
                        .as_deref()
                        .and_then(crate::endpoint::chat::decode_chat_extra_content),
                )),
                _ => None,
            })
            .collect();
        assert_eq!(
            calls,
            vec![
                ("call_a", "{\"cmd\":\"pwd\"}", Some(extra)),
                ("call_b", "{\"cmd\":\"ls\"}", None),
            ]
        );
    }

    #[tokio::test]
    async fn tool_call_streaming_arguments_without_index_appends_to_active_call() {
        let extra = json!({"google": {"thought_signature": "late_sig"}});
        let events = run_chat_sse(vec![
            json!({
                "id": "chatcmpl-gemini-3",
                "choices": [{
                    "index": 0,
                    "delta": {
                        "tool_calls": [{
                            "id": "call_stream",
                            "function": {"name": "exec_command", "arguments": "{\"cmd\":"}
                        }]
                    }
                }]
            }),
            json!({
                "id": "chatcmpl-gemini-3",
                "choices": [{
                    "index": 0,
                    "delta": {
                        "tool_calls": [{
                            "function": {"arguments": "\"pwd\"}"},
                            "extra_content": extra
                        }]
                    },
                    "finish_reason": "stop"
                }]
            }),
        ])
        .await;

        let done = events.iter().find_map(|event| match event {
            ResponseEvent::OutputItemDone(ResponseItem::FunctionCall {
                call_id,
                name,
                arguments,
                encrypted_content,
                ..
            }) => Some((
                call_id.as_str(),
                name.as_str(),
                arguments.as_str(),
                encrypted_content
                    .as_deref()
                    .and_then(crate::endpoint::chat::decode_chat_extra_content),
            )),
            _ => None,
        });
        assert_eq!(
            done,
            Some((
                "call_stream",
                "exec_command",
                "{\"cmd\":\"pwd\"}",
                Some(extra)
            ))
        );
    }
}
