//! HTTP streaming paths for non-Responses wire APIs.

use super::*;
use tracing::instrument;

const CHAT_COMPLETIONS_ENDPOINT: &str = "/chat/completions";
const ANTHROPIC_MESSAGES_ENDPOINT: &str = "/messages";

#[allow(clippy::too_many_arguments)]
#[instrument(
    name = "model_client.stream_chat_api",
    level = "info",
    skip_all,
    fields(
        model = %model_info.slug,
        wire_api = %session.client.state.provider.info().wire_api,
        transport = "chat_http",
        http.method = "POST",
        api.path = "chat/completions",
        turn.has_metadata_header = responses_metadata.has_turn_metadata()
    )
)]
pub(super) async fn stream_chat_api(
    session: &ModelClientSession,
    prompt: &Arc<Prompt>,
    model_info: &ModelInfo,
    session_telemetry: &SessionTelemetry,
    effort: Option<ReasoningEffortConfig>,
    summary: ReasoningSummaryConfig,
    service_tier: Option<String>,
    responses_metadata: &CodexResponsesMetadata,
    inference_trace: &InferenceTraceContext,
    retry_notifier: Option<RequestRetryNotifier>,
) -> Result<OpenedModelResponse> {
    let auth_manager = session.client.state.provider.auth_manager();
    let mut auth_recovery = auth_manager
        .as_ref()
        .map(AuthManager::unauthorized_recovery);
    let mut pending_retry = PendingUnauthorizedRetry::default();
    let mut provider_auth_recovery_attempted = false;
    loop {
        let client_setup = session
            .client
            .current_client_setup(ClientRouting::ConfiguredProvider)
            .await?;
        let transport = client_setup.http_transport(CHAT_COMPLETIONS_ENDPOINT)?;
        let request_auth_context = AuthRequestTelemetryContext::new(
            client_setup.auth.as_ref().map(CodexAuth::auth_mode),
            client_setup.api_auth.as_ref(),
            client_setup.agent_identity_telemetry.clone(),
            pending_retry,
        )
        .map_err(|error| session.client.state.provider.map_api_error(error))?;
        let (request_telemetry, sse_telemetry) = ModelClientSession::build_streaming_telemetry(
            session_telemetry,
            request_auth_context,
            RequestRouteTelemetry::for_endpoint(CHAT_COMPLETIONS_ENDPOINT),
            session.client.state.auth_env_telemetry.clone(),
            retry_notifier.clone(),
        );
        let executor = ResponsesHttpExecutor::new(&session.client);
        let compression = executor.responses_request_compression(client_setup.auth.as_ref());
        let responses_options = executor
            .build_responses_options(
                &session.turn_state.token,
                responses_metadata,
                compression,
                model_info.use_responses_lite,
            )
            .await;

        let mut request = session.client.build_responses_request(
            prompt,
            model_info,
            effort.clone(),
            summary,
            service_tier.clone(),
            responses_metadata,
            session
                .client
                .state
                .provider
                .include_internal_metadata(&client_setup.api_provider),
        )?;
        let interceptors = crate::model_request::prepare(
            &session.client.request_contributors,
            &session.client.state.thread_id.to_string(),
            &model_info.slug,
            codex_extension_api::ModelRequestKind::Generation,
            &mut request.client_metadata,
        );
        let inference_trace_attempt = inference_trace.start_attempt();
        let mut options = ApiChatOptions {
            session_id: responses_options.session_id,
            thread_id: responses_options.thread_id,
            session_source: responses_options.session_source,
            extra_headers: responses_options.extra_headers,
            compression: responses_options.compression,
            turn_state: responses_options.turn_state,
            max_output_tokens: session.client.state.provider.info().max_output_tokens(),
        };
        inference_trace_attempt.add_request_headers(&mut options.extra_headers);
        let stripped_tool_output_ids = inference_trace.stripped_output_ids(&request.input);
        inference_trace_attempt.record_started(
            serde_json::to_vec(&request)?,
            Arc::clone(prompt),
            stripped_tool_output_ids,
            || Ok(None),
        );
        let client =
            ApiChatClient::new(transport, client_setup.api_provider, client_setup.api_auth)
                .with_telemetry(Some(request_telemetry), Some(sse_telemetry));
        let stream_result = client.stream_request(request, options).await;

        match stream_result {
            Ok(stream) => {
                return Ok(OpenedModelResponse {
                    stream,
                    wait_for_output: false,
                    telemetry: session_telemetry.clone(),
                    trace: inference_trace_attempt,
                    client: Arc::clone(&session.client.state),
                    interceptors,
                    continuation: None,
                    http_completed: None,
                });
            }
            Err(ApiError::Transport(
                unauthorized_transport @ TransportError::Http { status, .. },
            )) if status == StatusCode::UNAUTHORIZED => {
                let response_debug_context =
                    extract_response_debug_context(&unauthorized_transport);
                inference_trace_attempt.record_failed(
                    &unauthorized_transport,
                    response_debug_context.request_id.as_deref(),
                    /*output_items*/ &[],
                );
                pending_retry = PendingUnauthorizedRetry::from_recovery(
                    handle_unauthorized(
                        unauthorized_transport,
                        &mut auth_recovery,
                        &mut provider_auth_recovery_attempted,
                        session_telemetry,
                        &session.client.state.provider,
                        session.client.event_sender.as_ref(),
                        responses_metadata.turn_id.as_deref(),
                    )
                    .await?,
                );
            }
            Err(err) => {
                let response_debug_context = extract_response_debug_context_from_api_error(&err);
                let err = session.client.state.provider.map_api_error(err);
                inference_trace_attempt.record_failed(
                    &err,
                    response_debug_context.request_id.as_deref(),
                    /*output_items*/ &[],
                );
                return Err(err);
            }
        }
    }
}

#[allow(clippy::too_many_arguments)]
#[instrument(
    name = "model_client.stream_anthropic_api",
    level = "info",
    skip_all,
    fields(
        model = %model_info.slug,
        wire_api = %session.client.state.provider.info().wire_api,
        transport = "anthropic_http",
        http.method = "POST",
        api.path = "messages",
        turn.has_metadata_header = responses_metadata.has_turn_metadata()
    )
)]
pub(super) async fn stream_anthropic_api(
    session: &ModelClientSession,
    prompt: &Arc<Prompt>,
    model_info: &ModelInfo,
    session_telemetry: &SessionTelemetry,
    effort: Option<ReasoningEffortConfig>,
    summary: ReasoningSummaryConfig,
    service_tier: Option<String>,
    responses_metadata: &CodexResponsesMetadata,
    inference_trace: &InferenceTraceContext,
    retry_notifier: Option<RequestRetryNotifier>,
) -> Result<OpenedModelResponse> {
    let auth_manager = session.client.state.provider.auth_manager();
    let mut auth_recovery = auth_manager
        .as_ref()
        .map(AuthManager::unauthorized_recovery);
    let mut pending_retry = PendingUnauthorizedRetry::default();
    let mut provider_auth_recovery_attempted = false;
    loop {
        let client_setup = session
            .client
            .current_client_setup(ClientRouting::ConfiguredProvider)
            .await?;
        let transport = client_setup.http_transport(ANTHROPIC_MESSAGES_ENDPOINT)?;
        let request_auth_context = AuthRequestTelemetryContext::new(
            client_setup.auth.as_ref().map(CodexAuth::auth_mode),
            client_setup.api_auth.as_ref(),
            client_setup.agent_identity_telemetry.clone(),
            pending_retry,
        )
        .map_err(|error| session.client.state.provider.map_api_error(error))?;
        let (request_telemetry, sse_telemetry) = ModelClientSession::build_streaming_telemetry(
            session_telemetry,
            request_auth_context,
            RequestRouteTelemetry::for_endpoint(ANTHROPIC_MESSAGES_ENDPOINT),
            session.client.state.auth_env_telemetry.clone(),
            retry_notifier.clone(),
        );
        let executor = ResponsesHttpExecutor::new(&session.client);
        let compression = executor.responses_request_compression(client_setup.auth.as_ref());
        let responses_options = executor
            .build_responses_options(
                &session.turn_state.token,
                responses_metadata,
                compression,
                model_info.use_responses_lite,
            )
            .await;

        let mut request = session.client.build_responses_request(
            prompt,
            model_info,
            effort.clone(),
            summary,
            service_tier.clone(),
            responses_metadata,
            session
                .client
                .state
                .provider
                .include_internal_metadata(&client_setup.api_provider),
        )?;
        let interceptors = crate::model_request::prepare(
            &session.client.request_contributors,
            &session.client.state.thread_id.to_string(),
            &model_info.slug,
            codex_extension_api::ModelRequestKind::Generation,
            &mut request.client_metadata,
        );
        let inference_trace_attempt = inference_trace.start_attempt();
        let mut options = ApiAnthropicOptions {
            session_id: responses_options.session_id,
            thread_id: responses_options.thread_id,
            session_source: responses_options.session_source,
            extra_headers: responses_options.extra_headers,
            compression: responses_options.compression,
            turn_state: responses_options.turn_state,
            max_output_tokens: session.client.state.provider.info().max_output_tokens(),
        };
        inference_trace_attempt.add_request_headers(&mut options.extra_headers);
        let stripped_tool_output_ids = inference_trace.stripped_output_ids(&request.input);
        inference_trace_attempt.record_started(
            serde_json::to_vec(&request)?,
            Arc::clone(prompt),
            stripped_tool_output_ids,
            || Ok(None),
        );
        let client =
            ApiAnthropicClient::new(transport, client_setup.api_provider, client_setup.api_auth)
                .with_telemetry(Some(request_telemetry), Some(sse_telemetry));
        let stream_result = client.stream_request(request, options).await;

        match stream_result {
            Ok(stream) => {
                return Ok(OpenedModelResponse {
                    stream,
                    wait_for_output: false,
                    telemetry: session_telemetry.clone(),
                    trace: inference_trace_attempt,
                    client: Arc::clone(&session.client.state),
                    interceptors,
                    continuation: None,
                    http_completed: None,
                });
            }
            Err(ApiError::Transport(
                unauthorized_transport @ TransportError::Http { status, .. },
            )) if status == StatusCode::UNAUTHORIZED => {
                let response_debug_context =
                    extract_response_debug_context(&unauthorized_transport);
                inference_trace_attempt.record_failed(
                    &unauthorized_transport,
                    response_debug_context.request_id.as_deref(),
                    /*output_items*/ &[],
                );
                pending_retry = PendingUnauthorizedRetry::from_recovery(
                    handle_unauthorized(
                        unauthorized_transport,
                        &mut auth_recovery,
                        &mut provider_auth_recovery_attempted,
                        session_telemetry,
                        &session.client.state.provider,
                        session.client.event_sender.as_ref(),
                        responses_metadata.turn_id.as_deref(),
                    )
                    .await?,
                );
            }
            Err(err) => {
                let response_debug_context = extract_response_debug_context_from_api_error(&err);
                let err = session.client.state.provider.map_api_error(err);
                inference_trace_attempt.record_failed(
                    &err,
                    response_debug_context.request_id.as_deref(),
                    /*output_items*/ &[],
                );
                return Err(err);
            }
        }
    }
}
