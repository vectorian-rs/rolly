//! Capture `tracing` spans and events as OTLP traces and logs for rolly.
//!
//! [`build_layer`] returns a `tracing-subscriber` layer that encodes spans and
//! events with `rolly` and hands them to a [`rolly::TelemetrySink`], such as
//! `rolly_tokio::TokioExporter`. It also lets metric exemplars find the
//! current span. `rolly_tokio::init` builds and installs it for you; use this
//! crate directly to compose rolly's layer with your own subscriber.
//!
//! The core does not depend on this crate or on `tracing`.

#![warn(missing_docs)]

mod config;
mod exemplars;
pub(crate) mod otlp_layer;
mod propagation;
mod stderr;
mod subscriber;

pub use config::LayerConfig;
pub use propagation::{current_trace_context, with_remote_parent};
pub use rolly::{LogLevel, TraceContext};
pub use subscriber::build_layer;

// ── Bench internals ─────────────────────────────────────────────────────

#[cfg(feature = "_bench")]
#[doc(hidden)]
pub mod bench {
    pub use crate::otlp_layer::{OtlpLayer, OtlpLayerConfig};
}
