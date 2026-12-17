//! HTTP request construction, compression and bounded acknowledgment reads.

use std::io::Write;

use bytes::Bytes;
use reqwest::header::{HeaderMap, HeaderName, HeaderValue, CONTENT_ENCODING};
use rolly::__private::{parse_ack, Ack, MAX_RESPONSE_BYTES};
use rolly::OtlpHeaders;
use tracing::dispatcher::{self, Dispatch};
use tracing::instrument::WithSubscriber;

/// An OTLP export request with `body`, already gzipped when `gzipped`.
pub(crate) fn export_request(
    client: &reqwest::Client,
    url: impl reqwest::IntoUrl,
    body: Bytes,
    gzipped: bool,
) -> reqwest::RequestBuilder {
    let request = client
        .post(url)
        .header("Content-Type", "application/x-protobuf")
        .body(body);
    if gzipped {
        request.header(CONTENT_ENCODING, "gzip")
    } else {
        request
    }
}

/// Validate configured headers with [`OtlpHeaders::validate`] and build the
/// client's header map. Values are marked sensitive so the HTTP stack never
/// indexes or prints them. Errors never include a value.
pub(crate) fn headers(headers: &OtlpHeaders) -> Result<HeaderMap, &'static str> {
    headers.validate().map_err(|error| error.as_str())?;
    let mut map = HeaderMap::new();
    for (name, value) in headers.iter() {
        // Cannot fail after validation; the HTTP crate's rules are the same.
        let invalid = "invalid OTLP header";
        let name = HeaderName::from_bytes(name.as_bytes()).map_err(|_| invalid)?;
        let mut value = HeaderValue::from_bytes(value.as_bytes()).map_err(|_| invalid)?;
        value.set_sensitive(true);
        map.append(name, value);
    }
    Ok(map)
}

/// An HTTP client that sends `headers` with every request.
pub(crate) fn client(headers: HeaderMap) -> Result<reqwest::Client, reqwest::Error> {
    dispatcher::with_default(&Dispatch::none(), || {
        reqwest::Client::builder()
            .default_headers(headers)
            .redirect(reqwest::redirect::Policy::none())
            .retry(reqwest::retry::never())
            .build()
            .map_err(reqwest::Error::without_url)
    })
}

/// Silence the HTTP stack while polling Rolly-owned work. Reqwest can spawn
/// detached connection tasks, so the OTLP layer also excludes transport targets.
pub(crate) async fn without_transport_telemetry<F: std::future::Future>(future: F) -> F::Output {
    future.with_subscriber(Dispatch::none()).await
}

/// Gzip `data` on the blocking pool, since a large batch would stall a
/// runtime worker. Falls back to the current thread if the pool is gone.
pub(super) async fn gzip(data: Bytes) -> Bytes {
    let input = data.clone();
    tokio::task::spawn_blocking(move || gzip_now(&input))
        .await
        .unwrap_or_else(|_| gzip_now(&data))
}

/// Level 1: telemetry protobuf is repetitive, so the fastest level keeps
/// most of the savings at a fraction of the CPU.
pub(crate) fn gzip_now(data: &[u8]) -> Bytes {
    let mut encoder = flate2::write::GzEncoder::new(
        Vec::with_capacity(data.len() / 4 + 32),
        flate2::Compression::fast(),
    );
    // Writing to a Vec cannot fail.
    encoder.write_all(data).expect("gzip into memory");
    Bytes::from(encoder.finish().expect("gzip into memory"))
}

/// Read a 200 body of at most 64 KiB. A truncated or oversized body is an
/// invalid acknowledgment.
pub(super) async fn read_acknowledgment(mut response: reqwest::Response) -> Ack {
    let mut body = Vec::new();
    loop {
        match response.chunk().await {
            Ok(Some(chunk)) if chunk.len() <= MAX_RESPONSE_BYTES - body.len() => {
                body.extend_from_slice(&chunk);
            }
            Ok(None) => return parse_ack(&body),
            _ => return Ack::Invalid,
        }
    }
}
