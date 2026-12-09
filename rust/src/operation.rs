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
        self.finished = true;
    }
}
impl Drop for Operation {
    fn drop(&mut self) {
        let panicking = std::thread::panicking();
        self.complete(
            if panicking {
                Outcome::Error
            } else {
                Outcome::Cancelled
            },
            panicking.then_some("panic"),
        );
    }
}
