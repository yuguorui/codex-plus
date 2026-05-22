use codex_http_client::Request;
#[cfg(test)]
use codex_http_client::RetryAfter;
use codex_http_client::TransportError;
use rand::Rng;
use std::future::Future;
use std::time::Duration;

#[derive(Debug, Clone)]
pub struct RetryPolicy {
    pub max_attempts: u64,
    pub base_delay: Duration,
    pub max_delay: Duration,
    pub retry_on: RetryOn,
}

#[derive(Debug, Clone)]
pub struct RetryOn {
    pub retry_429: bool,
    pub retry_5xx: bool,
    pub retry_transport: bool,
}

impl RetryOn {
    pub fn should_retry(&self, err: &TransportError, attempt: u64, max_attempts: u64) -> bool {
        if attempt >= max_attempts {
            return false;
        }
        match err {
            TransportError::Http { status, body, .. } => {
                (self.retry_429
                    && status.as_u16() == 429
                    && !is_terminal_rate_limit_body(body.as_deref()))
                    || (self.retry_5xx && status.is_server_error())
            }
            TransportError::Timeout
            | TransportError::Connection(_)
            | TransportError::Network(_) => self.retry_transport,
            TransportError::Build(_)
            | TransportError::RetryLimit
            | TransportError::Policy(_)
            | TransportError::ResponseTooLarge { .. } => false,
        }
    }
}

fn is_terminal_rate_limit_body(body: Option<&str>) -> bool {
    let Some(body) = body else {
        return false;
    };
    let Ok(parsed) = serde_json::from_str::<serde_json::Value>(body) else {
        return false;
    };
    let Some(error) = parsed.get("error") else {
        return false;
    };
    let error_type = error.get("type").and_then(serde_json::Value::as_str);
    let code = error.get("code").and_then(serde_json::Value::as_str);
    matches!(
        error_type,
        Some("usage_limit_reached" | "usage_not_included" | "insufficient_quota")
    ) || matches!(
        code,
        Some(
            "spend_limit_reached"
                | "insufficient_quota"
                | "credit_balance_exhausted"
                | "organization_usage_limit_exceeded"
                | "api_key_spend_limit_exceeded"
                | "project_spend_limit_exceeded"
                | "organization_spend_limit_exceeded"
        )
    )
}

pub fn backoff(base: Duration, attempt: u64) -> Duration {
    if attempt == 0 {
        return base;
    }
    let exp = 2u64.saturating_pow(attempt as u32 - 1);
    let millis = base.as_millis() as u64;
    let raw = millis.saturating_mul(exp);
    let jitter: f64 = rand::rng().random_range(0.9..1.1);
    Duration::from_millis((raw as f64 * jitter) as u64)
}

pub fn capped_backoff(base: Duration, attempt: u64, max_delay: Duration) -> Duration {
    backoff(base, attempt).min(max_delay)
}

/// Identifies a retry path and its associated trace-event layer.
#[derive(Debug, Clone, Copy)]
pub enum RetryOperation {
    HttpRequest,
    Sampling,
    LocalCompaction,
    RemoteCompactionV2,
}

/// Emits retry telemetry at the caller's source location without adding it to normal OTEL logs.
#[macro_export]
macro_rules! record_retry {
    ($attempt:expr, $delay:expr, $operation:expr $(,)?) => {{
        let (layer, operation) = match $operation {
            $crate::RetryOperation::HttpRequest => ("http", "request"),
            $crate::RetryOperation::Sampling => ("stream", "sampling"),
            $crate::RetryOperation::LocalCompaction => ("stream", "local_compaction"),
            $crate::RetryOperation::RemoteCompactionV2 => ("stream", "remote_compaction_v2"),
        };

        ::tracing::event!(
            target: "codex_otel.trace_safe",
            ::tracing::Level::TRACE,
            event.name = "codex.retry",
            retry.attempt = $attempt,
            retry.delay_ms = ($delay).as_millis() as u64,
            retry.layer = layer,
            retry.operation = operation,
        );
    }};
}

pub async fn run_with_retry<T, F, Fut>(
    policy: RetryPolicy,
    make_req: impl FnMut() -> Request,
    op: F,
) -> Result<T, TransportError>
where
    F: Fn(Request, u64) -> Fut,
    Fut: Future<Output = Result<T, TransportError>>,
{
    run_with_retry_with_hook(policy, make_req, op, |_, _, _| {}).await
}

/// Same as [`run_with_retry`], but invokes `on_retry(next_attempt, error, delay)`
/// after the retry delay is computed and before the loop sleeps.
pub async fn run_with_retry_with_hook<T, F, Fut>(
    policy: RetryPolicy,
    mut make_req: impl FnMut() -> Request,
    op: F,
    mut on_retry: impl FnMut(u64, &TransportError, Duration),
) -> Result<T, TransportError>
where
    F: Fn(Request, u64) -> Fut,
    Fut: Future<Output = Result<T, TransportError>>,
{
    for attempt in 0..=policy.max_attempts {
        let req = make_req();
        match op(req, attempt).await {
            Ok(resp) => return Ok(resp),
            Err(err)
                if policy
                    .retry_on
                    .should_retry(&err, attempt, policy.max_attempts) =>
            {
                let retry_attempt = attempt + 1;
                let retry_after = err.retry_after();
                let (delay, sleep_until_deadline) = match retry_after {
                    Some(retry_after) => {
                        let remaining = retry_after.remaining_delay();
                        if remaining > policy.max_delay {
                            (policy.max_delay, None)
                        } else {
                            (remaining, Some(retry_after.deadline()))
                        }
                    }
                    None => (
                        capped_backoff(policy.base_delay, retry_attempt, policy.max_delay),
                        None,
                    ),
                };
                crate::record_retry!(retry_attempt, delay, RetryOperation::HttpRequest);
                on_retry(retry_attempt, &err, delay);
                if let Some(deadline) = sleep_until_deadline {
                    tokio::time::sleep_until(deadline).await;
                } else {
                    tokio::time::sleep(delay).await;
                }
            }
            Err(err) => return Err(err),
        }
    }
    Err(TransportError::RetryLimit)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn capped_backoff_limits_large_exponential_delay() {
        let delay = capped_backoff(
            Duration::from_millis(200),
            20,
            Duration::from_millis(10_000),
        );

        assert_eq!(delay, Duration::from_millis(10_000));
    }

    #[test]
    fn should_retry_skips_terminal_429_quota_and_spend_errors() {
        let retry_on = RetryOn {
            retry_429: true,
            retry_5xx: true,
            retry_transport: true,
        };
        let http_429 = |body: Option<&str>| TransportError::Http {
            status: http::StatusCode::TOO_MANY_REQUESTS,
            url: None,
            headers: None,
            body: body.map(str::to_string),
            retry_after: None,
        };

        assert!(retry_on.should_retry(&http_429(None), 0, 4));
        assert!(retry_on.should_retry(
            &http_429(Some(
                r#"{"error":{"type":"rate_limit_error","code":"rate_limit_exceeded"}}"#
            )),
            0,
            4
        ));

        for terminal_body in [
            r#"{"error":{"type":"usage_limit_reached"}}"#,
            r#"{"error":{"type":"usage_not_included"}}"#,
            r#"{"error":{"type":"insufficient_quota"}}"#,
            r#"{"error":{"code":"spend_limit_reached"}}"#,
            r#"{"error":{"code":"insufficient_quota"}}"#,
            r#"{"error":{"code":"credit_balance_exhausted"}}"#,
            r#"{"error":{"code":"organization_usage_limit_exceeded"}}"#,
        ] {
            assert!(
                !retry_on.should_retry(&http_429(Some(terminal_body)), 0, 4),
                "expected no retry for terminal 429 body: {terminal_body}"
            );
        }
    }

    #[tokio::test]
    async fn run_with_retry_caps_retry_after_at_policy_max_delay() {
        let policy = RetryPolicy {
            max_attempts: 1,
            base_delay: Duration::from_millis(200),
            max_delay: Duration::from_millis(5),
            retry_on: RetryOn {
                retry_429: true,
                retry_5xx: true,
                retry_transport: true,
            },
        };
        let mut observed_delays = Vec::new();
        let start = tokio::time::Instant::now();
        let result = run_with_retry_with_hook(
            policy,
            || Request::new(http::Method::GET, "https://example.test".to_string()),
            |_req, attempt| async move {
                if attempt == 0 {
                    Err(TransportError::Http {
                        status: http::StatusCode::TOO_MANY_REQUESTS,
                        url: None,
                        headers: None,
                        body: None,
                        retry_after: RetryAfter::from_delay(Duration::from_secs(600)),
                    })
                } else {
                    Ok("ok")
                }
            },
            |_attempt, _err, delay| observed_delays.push(delay),
        )
        .await;

        assert_eq!(result.expect("second attempt should succeed"), "ok");
        assert_eq!(observed_delays, vec![Duration::from_millis(5)]);
        assert!(start.elapsed() < Duration::from_secs(1));
    }
}
