use crate::Outcome;
use opentelemetry::{
    metrics::{Counter, Histogram, Meter},
    trace::TraceContextExt,
    Context, KeyValue,
};
use std::time::Instant;

/// Reusable instruments for operation counts and durations in seconds.
#[derive(Clone)]
pub struct OperationMetrics {
    pub(crate) duration: Histogram<f64>,
    pub(crate) count: Counter<u64>,
}

impl OperationMetrics {
    /// Create instruments once using stable names owned by the application.
    pub fn new(meter: &Meter, count: &'static str, duration: &'static str) -> Self {
        Self {
            count: meter.u64_counter(count).build(),
            duration: meter.f64_histogram(duration).with_unit("s").build(),
        }
    }
}

/// An explicitly parented operation. It owns no thread-local attachment, so it
/// can cross async suspension safely. Unfinished work is cancelled on drop;
/// unwinding records a failure without the panic message.
pub struct Operation {
    context: Context,
    started: Instant,
    metrics: Option<OperationMetrics>,
    labels: Vec<KeyValue>,
    finished: bool,
}
impl Operation {
    pub(crate) fn new(
        context: Context,
        metrics: Option<OperationMetrics>,
        labels: Vec<KeyValue>,
    ) -> Self {
        Self {
            context,
            started: Instant::now(),
            metrics,
            labels,
            finished: false,
        }
    }
    /// Record completion using reusable instruments and low-cardinality labels.
    /// The final outcome is automatically recorded for a finish, drop, or unwind.
    pub fn with_metrics(mut self, metrics: &OperationMetrics, labels: Vec<KeyValue>) -> Self {
        self.metrics = Some(metrics.clone());
        self.labels = labels;
        self
    }

    /// Explicit context for propagating to database/HTTP calls or spawned tasks.
    pub fn context(&self) -> &Context {
        &self.context
    }
    /// Finish once. Error type must be source-owned; no error message is accepted.
    pub fn finish(mut self, result: Outcome, error_type: Option<&'static str>) {
        self.complete(result, error_type);
    }
    fn complete(&mut self, result: Outcome, error_type: Option<&'static str>) {
        if self.finished {
            return;
        }
        // Mark completion before calling instrumentation. If a provider
        // panics, unwinding drops this operation and must not call the same
        // provider again while the thread is already panicking.
        self.finished = true;
        result.apply(&self.context, error_type);
        if let Some(metrics) = &self.metrics {
            self.labels
                .push(KeyValue::new("operation.outcome", result.as_str()));
            metrics
                .duration
                .record(self.started.elapsed().as_secs_f64(), &self.labels);
            metrics.count.add(1, &self.labels);
        }
        self.context.span().end();
    }
}
impl Drop for Operation {
    fn drop(&mut self) {
        let panicking = std::thread::panicking();
        // A provider must not replace an application panic or trigger a
        // second unwind from this destructor. Completion marks the operation
        // finished before calling providers, so a caught panic is not retried.
        let _ = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
            self.complete(
                if panicking { Outcome::Error } else { Outcome::Cancelled },
                panicking.then_some("panic"),
            );
        }));
        if panicking {
            let _ = std::panic::catch_unwind(crate::delivery::notify_after_unwind);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::Application;
    use opentelemetry::trace::SpanKind;
    use opentelemetry_sdk::{
        error::OTelSdkResult,
        logs::SdkLoggerProvider,
        metrics::SdkMeterProvider,
        trace::{SdkTracerProvider, SpanData, SpanProcessor},
    };
    use std::{panic::AssertUnwindSafe, time::Duration};

    #[derive(Debug)]
    struct PanicOnEnd;

    impl SpanProcessor for PanicOnEnd {
        fn on_start(&self, _: &mut opentelemetry_sdk::trace::Span, _: &Context) {}
        fn on_end(&self, _: SpanData) {
            panic!("end fixture");
        }
        fn force_flush(&self) -> OTelSdkResult {
            Ok(())
        }
        fn shutdown_with_timeout(&self, _: Duration) -> OTelSdkResult {
            Ok(())
        }
    }

    #[test]
    fn panicking_completion_is_not_retried_on_drop() {
        let tracer = SdkTracerProvider::builder()
            .with_span_processor(PanicOnEnd)
            .build();
        let app = Application::with_providers(
            "fixture",
            tracer,
            SdkMeterProvider::default(),
            SdkLoggerProvider::builder().build(),
        )
        .unwrap();
        let mut operation = app
            .operation(&Context::new(), "work", SpanKind::Internal)
            .unwrap();
        let result = std::panic::catch_unwind(AssertUnwindSafe(|| {
            operation.complete(Outcome::Success, None);
        }));
        assert!(result.is_err());
        assert!(operation.finished);
        // A second completion and Drop must not revisit the provider.
        operation.complete(Outcome::Cancelled, None);
        drop(operation);
    }

    #[test]
    fn provider_panic_on_drop_does_not_replace_application_unwind() {
        let tracer = SdkTracerProvider::builder().with_span_processor(PanicOnEnd).build();
        let app = Application::with_providers(
            "fixture", tracer, SdkMeterProvider::default(), SdkLoggerProvider::builder().build(),
        ).unwrap();
        let operation = app.operation(&Context::new(), "work", SpanKind::Internal).unwrap();
        let result = std::panic::catch_unwind(AssertUnwindSafe(|| {
            let _operation = operation;
            std::panic::panic_any("application fixture");
        }));
        let panic = result.expect_err("application panic must propagate");
        assert_eq!(panic.downcast_ref::<&str>(), Some(&"application fixture"));
    }
}
