//! Send an HTTP request with W3C context and retry once on HTTP 503.
//! With the README's local Collector running, pass a local HTTP server URL:
//! `cargo run --locked -p rolly-tokio --example async_propagation -- http://127.0.0.1:8080/`

use reqwest::{
    header::{HeaderMap, HeaderName, HeaderValue},
    Client, Request, Response, StatusCode,
};
use rolly_tokio::{
    current_trace_context, init, with_remote_parent, OtlpEndpoint, TelemetryConfig, TraceContext,
};
use tracing::{info_span, Instrument};

fn parse_parent(inbound: &HeaderMap) -> Option<TraceContext> {
    let mut parents = inbound.get_all("traceparent").iter();
    let parent = parents.next()?.to_str().ok()?;
    if parents.next().is_some() {
        return None;
    }
    let state = joined_state(inbound);
    // Invalid state doesn't invalidate a valid parent.
    TraceContext::extract(parent, state.as_deref())
}

fn joined_state(headers: &HeaderMap) -> Option<String> {
    const MAX_STATE_BYTES: usize = 512;
    let mut values = headers.get_all("tracestate").iter();
    let first = values.next()?.to_str().ok()?;
    if first.len() > MAX_STATE_BYTES {
        return None;
    }
    let mut joined = first.to_owned();
    for value in values {
        let value = value.to_str().ok()?;
        if joined.len() + 1 + value.len() > MAX_STATE_BYTES {
            return None;
        }
        joined.push(',');
        joined.push_str(value);
    }
    Some(joined)
}

async fn send_attempt(
    client: &Client,
    mut request: Request,
    attempt: u8,
) -> Result<Response, reqwest::Error> {
    async {
        let headers = request.headers_mut();
        // Clear stale headers even when there is no Rolly context to inject.
        headers.remove("traceparent");
        headers.remove("tracestate");
        if let Some(context) = current_trace_context() {
            context.inject(|name, value| {
                headers.insert(
                    HeaderName::from_static(name),
                    HeaderValue::from_str(value).expect("validated W3C header value"),
                );
            });
        }
        client.execute(request).await
    }
    .instrument(info_span!("payment_attempt", otel.kind = "client", attempt))
    .await
}

async fn checkout(
    client: &Client,
    payments_url: &str,
    inbound: &HeaderMap,
    trusted: bool,
) -> Result<Response, reqwest::Error> {
    let remote = if trusted { parse_parent(inbound) } else { None };
    let request = with_remote_parent(
        remote,
        || info_span!(parent: None, "checkout", otel.kind = "server"),
    );
    async {
        let first = send_attempt(client, client.get(payments_url).build()?, 1).await?;
        if first.status() != StatusCode::SERVICE_UNAVAILABLE {
            return Ok(first);
        }
        // Release the response body before opening the retry.
        drop(first);
        send_attempt(client, client.get(payments_url).build()?, 2).await
    }
    .instrument(request)
    .await
}

#[tokio::main]
async fn main() -> Result<(), Box<dyn std::error::Error>> {
    let payments_url = std::env::args().nth(1).ok_or("provide a local HTTP URL")?;
    let client = Client::builder()
        .redirect(reqwest::redirect::Policy::none())
        .timeout(std::time::Duration::from_secs(5))
        .build()?;
    let mut config = TelemetryConfig::default();
    config.service_name = "checkout".into();
    config.otlp_traces_endpoint = Some(OtlpEndpoint::try_base("http://127.0.0.1:14318")?);
    let guard = init(config).await?;

    // Simulate input from a trusted upstream. Real applications decide trust at ingress.
    let mut inbound = HeaderMap::new();
    inbound.insert(
        "traceparent",
        HeaderValue::from_static("00-4bf92f3577b34da6a3ce929d0e0e4736-00f067aa0ba902b7-01"),
    );
    let response = checkout(&client, &payments_url, &inbound, true).await;
    guard.shutdown().await;
    println!(
        "payment response: {}",
        response?.error_for_status()?.status()
    );
    Ok(())
}
