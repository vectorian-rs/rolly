# Rolly documentation

[Rolly 1.0.0](https://github.com/vectorian-rs/rolly/releases/tag/v1.0.0) was published on December 16, 2026. All three crates require Rust 1.99.1 or newer.

- **Start here:** [Tokio quick start](../README.md#quick-start-tokio) · [Metrics without Tokio](../README.md#cli--no-runtime) · [Runnable examples](../examples/README.md)
- **API reference:** [rolly](https://docs.rs/rolly/1.0.0/rolly/) · [rolly-tracing](https://docs.rs/rolly-tracing/1.0.0/rolly_tracing/) · [rolly-tokio](https://docs.rs/rolly-tokio/1.0.0/rolly_tokio/)
- **Upgrading:** [Migration from 0.16](migration-1.0.md) · [API stability](migration-1.0.md#stability) · [Changelog](../CHANGELOG.md)

## Current guidance

- [Project README](../README.md): supported crates, setup examples, metrics, and Tokio delivery/disk-buffer semantics.
- [Distributed tracing](../README.md#tracing-across-services): W3C context, parent relationships and application responsibilities.
- [Rolly vs OpenTelemetry SDK](benchmarks/otel-comparison.md): matched counters, gauges and histograms, raw samples and reproducible commands.
- [Fixed attribute order](benchmarks/fixed-attributes.md) and [contended counters](benchmarks/binding-paths.md): what to optimize, measurements and tradeoffs.
- [Verification gaps and optional release checks](verification-gaps.md): warmed allocation regression check, staging gate, Vector runbook, and current exporter model scope.
- [Benchmark methodology](benchmark-methodology.md): benchmark targets, reproducibility, and interpreting committed results.
- [Source layout](source-layout-plan.md): module responsibilities and conventions for new code.

The supported workspace ships three crates at one version: `rolly` (core), `rolly-tracing` (capture), and `rolly-tokio` (transport and setup). `rolly-monoio` is no longer in the repository (its 0.16 source remains at the `v0.16.0` tag); it is not built, tested, or released with these crates. The runtime-agnostic core does not imply a supported transport for every runtime.

## Historical material

- [1.0 scope](prds/prd-rolly-v3.md), [distributed tracing criteria](trace-context-1.0.md) and [candidate findings](1.0-release-findings.md) record the requirements and review history leading up to 1.0. They are not the current release checklist.

- [v1 PRD](prds/prd-rolly-v1.md) and [v2 PRD](prds/prd-rolly-v2.md) preserve earlier designs. Their APIs, release plans, dependency counts, and platform assumptions are not current guidance.
- [Optimization article](article.md) records the pre-0.9 metrics work. Code snippets and performance claims describe that snapshot, not the current release.
- `benchmarks/` contains recorded measurements and generated profiling images. `illustration/performance.svg`, `allocation-scaling.svg`, and `verification-coverage.svg` are snapshots, not continuously regenerated guarantees. `signals-and-architecture.svg` depicts the historical 0.9 design; `architecture.svg` is an example deployment, not a required backend topology.

Preserve historical measurements rather than relabeling them as current. A new performance claim needs a fresh run with the commit, toolchain, hardware, feature flags, and workload recorded.
