//! JSON stderr output. Format application span fields before locking span
//! extensions: a Display/Debug implementation can itself record a metric.
use serde_json::{Map, Value};
use tracing::{
    span::{Attributes, Id, Record},
    Event, Subscriber,
};
use tracing_subscriber::{
    field::RecordFields,
    fmt::{
        self,
        format::{FormatFields, JsonFields},
        FormattedFields, MakeWriter,
    },
    layer::Context,
    registry::LookupSpan,
    Layer,
};

pub(super) fn layer<S>() -> impl Layer<S>
where
    S: Subscriber + for<'a> LookupSpan<'a>,
{
    layer_with_writer(std::io::stderr)
}

fn layer_with_writer<S, W>(writer: W) -> impl Layer<S>
where
    S: Subscriber + for<'a> LookupSpan<'a>,
    W: for<'w> MakeWriter<'w> + Send + Sync + 'static,
{
    JsonStderr(
        fmt::layer()
            .json()
            .with_target(true)
            .with_current_span(true)
            .with_span_list(false)
            .with_writer(writer),
    )
}

// The standard JSON event formatter reads FormattedFields<JsonFields> from
// the registry. Own only the span callbacks; leave event rendering to fmt.
struct JsonStderr<L>(L);
type Fields = FormattedFields<JsonFields>;

fn format(fields: impl RecordFields) -> Option<Fields> {
    let mut formatted = Fields::default();
    JsonFields::new()
        .format_fields(formatted.as_writer(), fields)
        .ok()?;
    Some(formatted)
}

impl<S, L> Layer<S> for JsonStderr<L>
where
    S: Subscriber + for<'a> LookupSpan<'a>,
    L: Layer<S>,
{
    fn on_new_span(&self, attrs: &Attributes<'_>, id: &Id, ctx: Context<'_, S>) {
        let span = ctx.span(id).expect("span not found");
        if let Some(fields) = format(attrs) {
            let mut ext = span.extensions_mut();
            if ext.get_mut::<Fields>().is_none() {
                ext.insert(fields);
            }
        }
    }

    fn on_record(&self, id: &Id, record: &Record<'_>, ctx: Context<'_, S>) {
        let Some(update) = format(record) else { return };
        let new = serde_json::from_str::<Map<String, Value>>(&update.fields);
        let span = ctx.span(id).expect("span not found");
        let mut ext = span.extensions_mut();
        let Some(current) = ext.get_mut::<Fields>() else {
            ext.insert(update);
            return;
        };
        // Merge with the latest version under the lock so concurrent record
        // calls do not overwrite unrelated fields. Only owned JSON runs here.
        if let (Ok(mut old), Ok(new)) = (
            serde_json::from_str::<Map<String, Value>>(&current.fields),
            new,
        ) {
            old.extend(new);
            current.fields = Value::Object(old).to_string();
        }
    }

    fn on_event(&self, event: &Event<'_>, ctx: Context<'_, S>) {
        self.0.on_event(event, ctx);
    }
}

#[cfg(test)]
mod tests;
