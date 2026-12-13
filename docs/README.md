# Documentation

## Current guidance

- [Project README](../README.md): supported crates, setup examples, metrics, and Tokio delivery/disk-buffer semantics.
- [1.0 release findings](1.0-release-findings.md): reproduced failures, fixes and remaining gates.
- [Rolly vs OpenTelemetry SDK](benchmarks/otel-comparison.md): matched counters, gauges and histograms, raw samples and reproducible commands.
- [Fixed attribute order](benchmarks/fixed-attributes.md) and [contended counters](benchmarks/binding-paths.md): what to optimize, measurements and tradeoffs.
- [Current state and path to 1.0](prds/prd-rolly-v3.md): supported scope, architecture, and release gates.
- [Verification gaps and optional release checks](verification-gaps.md): warmed allocation regression check, staging gate, Vector runbook, and current exporter model scope.
- [Benchmark methodology](benchmark-methodology.md): benchmark targets, reproducibility, and interpreting committed results.
- [Source layout](source-layout-plan.md): module responsibilities and conventions for new code.

The supported workspace ships three crates at one version: `rolly` (core), `rolly-tracing` (capture), and `rolly-tokio` (transport and setup). `rolly-monoio` is no longer in the repository (its 0.16 source remains at the `v0.16.0` tag); it is not built, tested, or released with these crates. The runtime-agnostic core does not imply a supported transport for every runtime.

## Historical material

- [v1 PRD](prds/prd-rolly-v1.md) and [v2 PRD](prds/prd-rolly-v2.md) preserve earlier designs. Their APIs, release plans, dependency counts, and platform assumptions are not current guidance.
- [Optimization article](article.md) records the pre-0.9 metrics work. Code snippets and performance claims describe that snapshot, not the current release.
- `benchmarks/` contains recorded measurements and generated profiling images. `illustration/performance.svg`, `allocation-scaling.svg`, and `verification-coverage.svg` are snapshots, not continuously regenerated guarantees. `signals-and-architecture.svg` depicts the historical 0.9 design; `architecture.svg` is an example deployment, not a required backend topology.

Preserve historical measurements rather than relabeling them as current. A new performance claim needs a fresh run with the commit, toolchain, hardware, feature flags, and workload recorded.
