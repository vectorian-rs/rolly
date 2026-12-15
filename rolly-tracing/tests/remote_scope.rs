//! Remote parentage is explicit, synchronous and scoped to one constructor.
use rolly_tracing::{
    build_layer, current_trace_context, with_remote_parent, LayerConfig, TraceContext,
};
use tracing::info_span;
use tracing_subscriber::layer::{Identity, SubscriberExt};

fn context() -> TraceContext {
    current_trace_context().unwrap()
}

#[test]
fn remote_handoff_is_scoped_even_on_panic_or_a_disabled_span() {
    let parent = TraceContext::extract(
        "00-4bf92f3577b34da6a3ce929d0e0e4736-00f067aa0ba902b7-00",
        Some("key=private"),
    )
    .unwrap();
    let layer = build_layer(
        &LayerConfig::default(),
        std::sync::Arc::new(rolly::NullSink),
    );
    tracing::subscriber::with_default(tracing_subscriber::registry().with(layer), || {
        let outer = info_span!("outer");
        let _entered = outer.enter();
        let local = context();
        let child = with_remote_parent(Some(parent.clone()), || info_span!("local"));
        assert_eq!(child.in_scope(context).trace_id(), local.trace_id());
        let remote = with_remote_parent(Some(parent.clone()), || {
            let inner = with_remote_parent(None, || info_span!(parent: None,"inner"));
            assert!(inner.in_scope(context).tracestate().is_none());
            info_span!(parent: None,"request",trace_id="aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa")
        });
        assert_eq!(remote.in_scope(context).trace_id(), parent.trace_id());
        assert_eq!(context(), local);
        assert!(
            std::panic::catch_unwind(|| with_remote_parent(Some(parent.clone()), || panic!(
                "interrupted"
            )))
            .is_err()
        );
        assert!(info_span!(parent: None,"fresh")
            .in_scope(context)
            .tracestate()
            .is_none());
        let _disabled = with_remote_parent(Some(parent), tracing::Span::none);
        let invalid = TraceContext::extract("bad", Some("key=private"));
        let root = with_remote_parent(invalid, || info_span!(parent: None,"fallback"));
        assert!(root.in_scope(context).tracestate().is_none());
        assert_ne!(root.in_scope(context).trace_id(), local.trace_id());
        assert!(info_span!(parent: None,"ordinary")
            .in_scope(context)
            .tracestate()
            .is_none());
    });
}

#[test]
fn filtered_and_nested_constructors_leave_the_handoff_for_the_first_visible_root() {
    let outer = TraceContext::extract(
        "00-4bf92f3577b34da6a3ce929d0e0e4736-00f067aa0ba902b7-01",
        Some("key=outer"),
    )
    .unwrap();
    let inner = TraceContext::extract(
        "00-aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa-bbbbbbbbbbbbbbbb-00",
        Some("key=inner"),
    )
    .unwrap();
    let layer = build_layer(
        &LayerConfig::default(),
        std::sync::Arc::new(rolly::NullSink),
    );
    // Keep spans excluded by Rolly's transport filter alive in the registry.
    let subscriber = tracing_subscriber::registry()
        .with(Identity::new())
        .with(layer);
    tracing::subscriber::with_default(subscriber, || {
        let filtered = with_remote_parent(
            Some(outer.clone()),
            || info_span!(target: "hyper", parent: None, "filtered request"),
        );
        assert!(!filtered.is_disabled());
        assert!(filtered.in_scope(current_trace_context).is_none());
        assert_ne!(
            info_span!("fresh").in_scope(context).trace_id(),
            outer.trace_id()
        );

        let _entered = filtered.enter();
        let next_root = with_remote_parent(Some(outer.clone()), || {
            let skipped = info_span!(target: "hyper", parent: None, "filtered helper");
            assert!(skipped.in_scope(current_trace_context).is_none());
            let explicit_child = info_span!(parent: &filtered, "explicit child");
            assert_ne!(
                explicit_child.in_scope(context).trace_id(),
                outer.trace_id()
            );

            let result = std::panic::catch_unwind(|| {
                with_remote_parent(Some(inner.clone()), || {
                    let nested = info_span!(parent: None, "nested").in_scope(context);
                    assert_eq!(nested.trace_id(), inner.trace_id());
                    assert!(!nested.is_sampled());
                    panic!("interrupted")
                })
            });
            assert_eq!(
                result.unwrap_err().downcast_ref::<&str>(),
                Some(&"interrupted")
            );

            let first = info_span!("first visible root").in_scope(context);
            assert_eq!(first.trace_id(), outer.trace_id());
            assert_eq!(first.tracestate(), outer.tracestate());
            assert!(first.is_sampled());
            info_span!(parent: None, "second root")
        });
        assert_ne!(next_root.in_scope(context).trace_id(), outer.trace_id());
    });
}
