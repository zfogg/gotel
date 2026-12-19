use crate::Outcome;
use opentelemetry::{
    metrics::{Counter, Histogram, Meter},
    trace::TraceContextExt,
    Context, KeyValue,
};
use std::{
    sync::{Arc, OnceLock, atomic::{AtomicUsize, Ordering}},
    thread::{self, Thread},
    time::{Duration, Instant},
};

const TRACKER_CLOSED: usize = 1 << (usize::BITS - 1);
const TRACKER_COUNT: usize = TRACKER_CLOSED - 1;

#[derive(Default)]
struct TrackerState {
    state: AtomicUsize,
    waiter: OnceLock<Thread>,
}

/// Admission gate for operations whose providers must be drained at shutdown.
///
/// Acquiring a permit and releasing it on a producer use atomics only. Close
/// admission and wait on a control thread before flushing providers. An owner
/// must keep the process alive while waiting; forcibly terminating a process
/// cannot guarantee telemetry delivery.
#[derive(Clone, Default)]
pub struct OperationTracker(Arc<TrackerState>);

/// An admitted operation. Dropping it releases its tracker slot.
pub struct OperationPermit(Arc<TrackerState>);

impl OperationTracker {
    /// Admit work without waiting, or return `None` after shutdown begins.
    pub fn try_acquire(&self) -> Option<OperationPermit> {
        let mut state = self.0.state.load(Ordering::Acquire);
        loop {
            if state & TRACKER_CLOSED != 0 || state & TRACKER_COUNT == TRACKER_COUNT {
                return None;
            }
            match self.0.state.compare_exchange_weak(state, state + 1, Ordering::AcqRel, Ordering::Acquire) {
                Ok(_) => return Some(OperationPermit(Arc::clone(&self.0))),
                Err(current) => state = current,
            }
        }
    }

    /// Stop admitting operations without waiting for existing permits.
    /// The owner can later call `close_and_wait` on a shutdown thread.
    pub fn close(&self) {
        self.0.state.fetch_or(TRACKER_CLOSED, Ordering::AcqRel);
    }

    /// Stop admitting operations and wait for all existing permits to drop.
    ///
    /// Call this from a thread allowed to wait, not from an admitted operation.
    /// Multiple callers may wait; a bounded poll ensures every waiter observes
    /// completion even though the final permit wakes only the first waiter.
    pub fn close_and_wait(&self) {
        let _ = self.0.waiter.set(thread::current());
        self.close();
        while self.0.state.load(Ordering::Acquire) & TRACKER_COUNT != 0 {
            thread::park_timeout(Duration::from_millis(50));
        }
    }

    /// Close admission and wait at most `timeout` for admitted operations.
    /// Returns `false` if work is still active. Admission remains closed after
    /// a timeout, and callers may wait again before draining the providers.
    /// Run this on a control thread, never from an admitted operation.
    pub fn close_and_wait_timeout(&self, timeout: Duration) -> bool {
        let started = Instant::now();
        let _ = self.0.waiter.set(thread::current());
        self.close();
        loop {
            if self.0.state.load(Ordering::Acquire) & TRACKER_COUNT == 0 {
                return true;
            }
            let remaining = timeout.saturating_sub(started.elapsed());
            if remaining.is_zero() {
                return false;
            }
            // Another waiter may own the unpark token; bounded polling lets
            // every concurrent waiter observe the final permit being dropped.
            thread::park_timeout(remaining.min(Duration::from_millis(50)));
        }
    }
}

impl Drop for OperationPermit {
    fn drop(&mut self) {
        let previous = self.0.state.fetch_sub(1, Ordering::AcqRel);
        if previous == (TRACKER_CLOSED | 1) {
            if let Some(waiter) = self.0.waiter.get() {
                waiter.unpark();
            }
        }
    }
}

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
    permit: Option<OperationPermit>,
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
            permit: None,
        }
    }
    /// Record completion using reusable instruments and low-cardinality labels.
    /// The final outcome is automatically recorded for a finish, drop, or unwind.
    pub fn with_metrics(mut self, metrics: &OperationMetrics, labels: Vec<KeyValue>) -> Self {
        self.metrics = Some(metrics.clone());
        self.labels = labels;
        self
    }

    /// Hold a tracker permit until this operation completes or unwinds.
    /// Acquire the permit before creating the span to avoid a shutdown race.
    /// Panics if the operation already has a permit.
    pub fn with_permit(mut self, permit: OperationPermit) -> Self {
        assert!(self.permit.is_none(), "an operation may hold only one tracker permit");
        self.permit = Some(permit);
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

    #[test]
    fn tracker_closes_admission_and_waits_for_existing_work() {
        let tracker = OperationTracker::default();
        let first = tracker.try_acquire().unwrap();
        let second = tracker.try_acquire().unwrap();
        let (done, finished) = std::sync::mpsc::channel();
        let closing = tracker.clone();
        let worker = std::thread::spawn(move || {
            closing.close_and_wait();
            done.send(()).unwrap();
        });
        let deadline = Instant::now() + Duration::from_secs(1);
        while tracker.0.state.load(Ordering::Acquire) & TRACKER_CLOSED == 0 {
            assert!(Instant::now() < deadline, "shutdown did not close admission");
            std::thread::yield_now();
        }
        assert!(tracker.try_acquire().is_none());
        drop(first);
        assert!(finished.try_recv().is_err());
        drop(second);
        finished.recv_timeout(Duration::from_secs(1)).unwrap();
        worker.join().unwrap();
        tracker.close_and_wait();
    }

    #[test]
    fn close_stops_admission_without_waiting_for_permits() {
        let tracker = OperationTracker::default();
        let permit = tracker.try_acquire().unwrap();
        tracker.close();
        tracker.close();
        assert!(tracker.try_acquire().is_none());
        assert_eq!(tracker.0.state.load(Ordering::Acquire) & TRACKER_COUNT, 1);
        drop(permit);
        tracker.close_and_wait();
    }

    #[test]
    fn timed_close_can_be_retried_after_active_work_finishes() {
        let tracker = OperationTracker::default();
        let permit = tracker.try_acquire().unwrap();
        assert!(!tracker.close_and_wait_timeout(Duration::ZERO));
        assert!(tracker.try_acquire().is_none());
        assert!(!tracker.close_and_wait_timeout(Duration::from_millis(1)));
        drop(permit);
        assert!(tracker.close_and_wait_timeout(Duration::ZERO));
        assert!(tracker.close_and_wait_timeout(Duration::from_millis(1)));
    }

    #[test]
    fn tracker_drains_permits_from_multiple_producers() {
        let tracker = OperationTracker::default();
        let (ready, received) = std::sync::mpsc::channel();
        let mut producers = Vec::new();
        let mut releases = Vec::new();
        for _ in 0..4 {
            let tracker = tracker.clone();
            let ready = ready.clone();
            let (release, wait) = std::sync::mpsc::channel::<()>();
            releases.push(release);
            producers.push(std::thread::spawn(move || {
                let permit = tracker.try_acquire().unwrap();
                ready.send(()).unwrap();
                let _ = wait.recv();
                drop(permit);
            }));
        }
        drop(ready);
        for _ in 0..4 {
            received.recv_timeout(Duration::from_secs(1)).unwrap();
        }
        let (done, finished) = std::sync::mpsc::channel();
        let closing = tracker.clone();
        let worker = std::thread::spawn(move || {
            closing.close_and_wait();
            done.send(()).unwrap();
        });
        let deadline = Instant::now() + Duration::from_secs(1);
        while tracker.0.state.load(Ordering::Acquire) & TRACKER_CLOSED == 0 {
            assert!(Instant::now() < deadline, "shutdown did not close admission");
            std::thread::yield_now();
        }
        assert!(tracker.try_acquire().is_none());
        assert!(finished.try_recv().is_err());
        drop(releases);
        for producer in producers { producer.join().unwrap(); }
        finished.recv_timeout(Duration::from_secs(1)).unwrap();
        worker.join().unwrap();
    }

    #[test]
    fn operation_releases_tracker_on_finish_and_unwind() {
        let tracker = OperationTracker::default();
        let app = Application::with_providers(
            "fixture", SdkTracerProvider::builder().build(), SdkMeterProvider::default(),
            SdkLoggerProvider::builder().build(),
        ).unwrap();
        let operation = app.operation(&Context::new(), "work", SpanKind::Internal).unwrap()
            .with_permit(tracker.try_acquire().unwrap());
        assert_eq!(tracker.0.state.load(Ordering::Acquire) & TRACKER_COUNT, 1);
        operation.finish(Outcome::Success, None);
        assert_eq!(tracker.0.state.load(Ordering::Acquire) & TRACKER_COUNT, 0);
        let operation = app.operation(&Context::new(), "work", SpanKind::Internal).unwrap()
            .with_permit(tracker.try_acquire().unwrap());
        let _ = std::panic::catch_unwind(AssertUnwindSafe(|| {
            let _operation = operation;
            panic!("fixture");
        }));
        assert_eq!(tracker.0.state.load(Ordering::Acquire) & TRACKER_COUNT, 0);
    }

    #[test]
    fn tracked_creation_releases_failed_admission_and_rejects_after_close() {
        let tracker = OperationTracker::default();
        let app = Application::with_providers(
            "fixture", SdkTracerProvider::builder().build(), SdkMeterProvider::default(),
            SdkLoggerProvider::builder().build(),
        ).unwrap();
        assert!(app.tracked_operation(&tracker, &Context::new(), "invalid name", SpanKind::Internal).is_err());
        assert_eq!(tracker.0.state.load(Ordering::Acquire) & TRACKER_COUNT, 0);
        let operation = app.tracked_operation(&tracker, &Context::new(), "work", SpanKind::Internal).unwrap().unwrap();
        operation.finish(Outcome::Success, None);
        tracker.close_and_wait();
        assert!(app.tracked_operation(&tracker, &Context::new(), "work", SpanKind::Internal).unwrap().is_none());
    }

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
