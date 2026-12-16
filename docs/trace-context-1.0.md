# Distributed tracing acceptance criteria for 1.0

These are the original design and verification requirements. Rolly 1.0 ships W3C propagation; see [Tracing across services](../README.md#tracing-across-services) for the public API. A common trace ID is not proof of a connected trace.

## Acceptance criteria

| Requirement | Evidence required |
|---|---|
| Remote parent extraction | A server span starts with the caller's trace ID, a fresh span ID and the calling span as parent. Decide at creation, not after recording starts. Missing or invalid input leaves normal local root creation intact. |
| Outbound context injection | Application code can write headers from the active client span, including on a sampled-out path. Two attempts have distinct parent IDs. No current span means no context to inject. |
| W3C Trace Context | Parse [traceparent and tracestate](https://www.w3.org/TR/trace-context/) with bounded validation. Reject malformed or zero IDs and forbidden versions. Ignore invalid state independently. Emit canonical version 00 and forward valid vendor state in order. |
| Distributed sampling context | Inherit the accepted remote sampled bit through local children and subsequent hops. Unsampled spans still forward context and correlate logs but produce no spans or exemplars. Local roots keep the configured sampler. |
| Connected distributed trace tree | Decode OTLP from independently instrumented services. Verify trace ID, span IDs, parent IDs, remote-parent flags and state, including retries. Check an actual HTTP boundary; grouping by ID or a screenshot alone is insufficient. |

## Original implementation plan

1. **Core:** runtime-independent validated context and carrier-neutral extraction/injection. No SDK, tracing or HTTP dependency. Test W3C vectors, malformed inputs, state limits and round trips.
2. **Tracing:** accept a parent only for a new request root, before sampling. Propagate via span extensions, not a thread guard held across an await. Expose active context through the tracing crate and default Tokio facade. Preserve local inheritance, explicit root IDs, filters, logs and exemplar rules.
3. **Wire and integration:** encode OTLP span state and flags. Test independent subscribers, successive remote boundaries, concurrent requests, reentrancy, async task switches, dropped/invalid input and unsampled traffic. Compare with the OpenTelemetry propagator and verify the exported tree at a Collector.
4. **Freeze:** review API, trust boundaries and error behavior. Measure allocations and recording cost with propagation unused, sampled, unsampled and with vendor state. Compile consumer examples, update migration and release notes, then refresh #68, rebuild packages and repeat #65 staging verification on the integrated revision.

## Ownership and trust

Applications choose which peers to trust. Do not let an arbitrary public caller force sampling or inject vendor state across a trust boundary. Extract a single parent, combine multiple state fields in wire order and replace outbound headers rather than appending. Never use these values for authentication or add them to diagnostics. Applications own HTTP adapters, middleware and async span instrumentation. Baggage, B3, automatic HTTP interception and span links are not prerequisites.
