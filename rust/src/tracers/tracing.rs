//! Composable Rust tracing layers. The caller owns subscriber installation and filtering.
use crate::Application;
use opentelemetry::trace::TracerProvider;
use opentelemetry_appender_tracing::layer::OpenTelemetryTracingBridge;
use tracing::{Metadata, Subscriber};
use tracing_subscriber::{filter::filter_fn, registry::LookupSpan, Layer};

pub use tracing_opentelemetry::OpenTelemetrySpanExt;

fn exporter_target(target: &str) -> bool {
    [
        "opentelemetry",
        "tracing_opentelemetry",
        "reqwest",
        "hyper",
        "h2",
        "rustls",
    ]
    .iter()
    .any(|prefix| target.starts_with(prefix))
}

/// Install on top of a caller-owned registry. Allow only application targets
/// whose span fields and recorded errors are safe to export.
pub fn spans<S>(
    app: &Application,
    allow: impl Fn(&Metadata<'_>) -> bool + Send + Sync + 'static,
) -> impl Layer<S>
where
    S: Subscriber + for<'a> LookupSpan<'a>,
{
    tracing_opentelemetry::layer()
        .with_tracer(app.tracer_provider().tracer("gotel/tracing"))
        .with_filter(filter_fn(move |metadata| {
            !exporter_target(metadata.target()) && allow(metadata)
        }))
}

/// Export allowlisted tracing events. Existing console loggers can remain
/// installed alongside this layer. Trace context is inherited when a gotel
/// context is attached for the current event or a tracing span is entered.
pub fn logs<S>(
    app: &Application,
    allow: impl Fn(&Metadata<'_>) -> bool + Send + Sync + 'static,
) -> impl Layer<S>
where
    S: Subscriber + for<'a> LookupSpan<'a>,
{
    OpenTelemetryTracingBridge::new(app.logger_provider()).with_filter(filter_fn(move |metadata| {
        !exporter_target(metadata.target()) && allow(metadata)
    }))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::Outcome;
    use opentelemetry::{trace::SpanKind, Context};
    use opentelemetry_sdk::{
        logs::{InMemoryLogExporter, SdkLoggerProvider},
        metrics::SdkMeterProvider,
        trace::{InMemorySpanExporter, SdkTracerProvider},
    };
    use tracing_subscriber::prelude::*;

    #[test]
    fn correlates_allowlisted_events_and_crosses_context_boundaries() {
        let spans_exporter = InMemorySpanExporter::default();
        let logs_exporter = InMemoryLogExporter::default();
        let app = Application::with_providers(
            "testing",
            SdkTracerProvider::builder()
                .with_simple_exporter(spans_exporter.clone())
                .build(),
            SdkMeterProvider::default(),
            SdkLoggerProvider::builder()
                .with_simple_exporter(logs_exporter.clone())
                .build(),
        )
        .unwrap();
        let subscriber = tracing_subscriber::registry()
            .with(spans(&app, |meta| meta.target() == "allowed"))
            .with(logs(&app, |meta| meta.target() == "allowed"));
        tracing::subscriber::with_default(subscriber, || {
            let outer = app
                .operation(&Context::new(), "outer", SpanKind::Internal)
                .unwrap();
            let traced = tracing::info_span!(target: "allowed", "traced");
            traced.set_parent(outer.context().clone()).unwrap();
            traced.in_scope(|| {
                tracing::info!(target: "allowed", outcome = "ready");
                tracing::warn!(target: "private", secret = "filtered");
                app.operation(&traced.context(), "inner", SpanKind::Internal)
                    .unwrap()
                    .finish(Outcome::Success, None);
            });
            drop(traced);
            outer.finish(Outcome::Success, None);
        });
        let traces = spans_exporter.get_finished_spans().unwrap();
        let outer = traces
            .iter()
            .find(|span| span.name == "testing.outer")
            .unwrap();
        let traced = traces.iter().find(|span| span.name == "traced").unwrap();
        let inner = traces
            .iter()
            .find(|span| span.name == "testing.inner")
            .unwrap();
        assert_eq!(traced.parent_span_id, outer.span_context.span_id());
        assert_eq!(inner.parent_span_id, traced.span_context.span_id());
        let records = logs_exporter.get_emitted_logs().unwrap();
        assert_eq!(records.len(), 1);
        let log_context = records[0].record.trace_context().unwrap();
        assert_eq!(log_context.span_id, traced.span_context.span_id());
        assert_eq!(log_context.trace_id, traced.span_context.trace_id());
    }
}
