use crate::Outcome;
use crossbeam_queue::ArrayQueue;
use opentelemetry::{
    metrics::{Counter, Histogram, Meter},
    trace::TraceContextExt,
    Array, Context, KeyValue, Value,
};
use std::{
    io,
    sync::{
        atomic::{AtomicBool, AtomicU64, AtomicUsize, Ordering},
        mpsc, Arc, OnceLock,
    },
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
            match self.0.state.compare_exchange_weak(
                state,
                state + 1,
                Ordering::AcqRel,
                Ordering::Acquire,
            ) {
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
    buffered: Option<Arc<MetricQueue>>,
}

/// Limits for a bounded, nonblocking operation metric queue.
#[derive(Clone, Copy, Debug)]
pub struct OperationMetricBufferConfig {
    /// Maximum observations retained before newly submitted observations drop.
    pub queue_records: usize,
    /// Number of queued observations that wakes the aggregation worker.
    /// Must be positive and no larger than `queue_records`.
    pub batch_records: usize,
    /// Maximum attributes per observation, including the outcome attribute.
    pub max_attributes: usize,
    /// Maximum attribute bytes per observation, including retained array
    /// capacity and UTF-8 contents. The attribute count separately bounds
    /// fixed per-attribute overhead.
    pub max_attribute_bytes: usize,
    /// Longest idle time before the worker checks for pending observations.
    pub interval: Duration,
}

impl Default for OperationMetricBufferConfig {
    fn default() -> Self {
        Self {
            queue_records: 4096,
            batch_records: 256,
            max_attributes: 16,
            max_attribute_bytes: 4096,
            interval: Duration::from_millis(100),
        }
    }
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
/// Counters for accepted and dropped operation metric observations.
pub struct OperationMetricBufferStats {
    /// Observations admitted to the queue.
    pub accepted: u64,
    /// Observations rejected because the queue was full, closed or oversized.
    pub dropped: u64,
}

struct MetricObservation {
    seconds: f64,
    labels: Box<[KeyValue]>,
    flush_after: bool,
}

struct MetricQueue {
    records: ArrayQueue<MetricObservation>,
    tracker: OperationTracker,
    stopping: AtomicBool,
    notified: AtomicBool,
    urgent: AtomicBool,
    worker: OnceLock<Thread>,
    accepted: AtomicU64,
    dropped: AtomicU64,
    limits: OperationMetricBufferConfig,
}

impl MetricQueue {
    fn wake(&self) {
        if !self.notified.swap(true, Ordering::AcqRel) {
            if let Some(worker) = self.worker.get() {
                worker.unpark();
            }
        }
    }

    fn submit(&self, seconds: f64, labels: Vec<KeyValue>) {
        let flush_after = thread::panicking();
        let Some(_permit) = self.tracker.try_acquire() else {
            self.dropped.fetch_add(1, Ordering::Relaxed);
            if flush_after {
                self.request_urgent_drain();
            }
            return;
        };
        if !metric_labels_fit(&labels, self.limits) {
            self.dropped.fetch_add(1, Ordering::Relaxed);
            if flush_after {
                self.request_urgent_drain();
            }
            return;
        }
        let observation = MetricObservation {
            seconds,
            labels: labels.into_boxed_slice(),
            flush_after,
        };
        if self.records.push(observation).is_err() {
            self.dropped.fetch_add(1, Ordering::Relaxed);
            if flush_after {
                self.request_urgent_drain();
            }
            return;
        }
        self.accepted.fetch_add(1, Ordering::Relaxed);
        if flush_after {
            self.urgent.store(true, Ordering::Release);
        }
        if flush_after || self.records.len() >= self.limits.batch_records {
            self.wake();
        }
    }

    fn request_urgent_drain(&self) {
        self.urgent.store(true, Ordering::Release);
        self.wake();
    }

    fn stop(&self) {
        self.tracker.close();
        self.stopping.store(true, Ordering::Release);
        if let Some(worker) = self.worker.get() {
            worker.unpark();
        }
    }

    fn stats(&self) -> OperationMetricBufferStats {
        OperationMetricBufferStats {
            accepted: self.accepted.load(Ordering::Relaxed),
            dropped: self.dropped.load(Ordering::Relaxed),
        }
    }
}

// Called only by the aggregation worker. Keep deltas separate from the
// producer atomics so a periodic collection does not reset concurrent counts.
fn report_buffer_stats(
    current: OperationMetricBufferStats,
    reported: &mut OperationMetricBufferStats,
    mut emit: impl FnMut(bool, u64) -> bool,
) -> bool {
    let accepted = current.accepted.wrapping_sub(reported.accepted);
    let dropped = current.dropped.wrapping_sub(reported.dropped);
    // Advance before invoking an instrument: if it panics after recording we
    // cannot know whether retrying would double count.
    *reported = current;
    let accepted_ok = accepted == 0 || emit(true, accepted);
    let dropped_ok = dropped == 0 || emit(false, dropped);
    accepted_ok && dropped_ok
}

// Notify after a bounded batch even under continuous load, and again once the
// urgent backlog is empty. Each new panic request starts a fresh notification.
#[derive(Default)]
struct UrgentDrain {
    active: bool,
    notified: bool,
}

impl UrgentDrain {
    fn request(&mut self) {
        self.active = true;
        self.notified = false;
    }

    fn after_batch(&mut self, empty: bool) -> bool {
        if !self.active {
            return false;
        }
        let notify = !self.notified || empty;
        self.notified = true;
        if empty {
            self.active = false;
            self.notified = false;
        }
        notify
    }
}

fn metric_labels_fit(labels: &[KeyValue], limits: OperationMetricBufferConfig) -> bool {
    if labels.len() > limits.max_attributes {
        return false;
    }
    let mut bytes = 0usize;
    for label in labels {
        let value_bytes = match &label.value {
            Value::Bool(_) | Value::I64(_) | Value::F64(_) => 8,
            Value::String(value) => value.as_str().len(),
            Value::Array(Array::Bool(values)) => values
                .capacity()
                .saturating_mul(std::mem::size_of::<bool>()),
            Value::Array(Array::I64(values)) => {
                values.capacity().saturating_mul(std::mem::size_of::<i64>())
            }
            Value::Array(Array::F64(values)) => {
                values.capacity().saturating_mul(std::mem::size_of::<f64>())
            }
            Value::Array(Array::String(values)) => {
                let mut size = values
                    .capacity()
                    .saturating_mul(std::mem::size_of::<opentelemetry::StringValue>());
                if size > limits.max_attribute_bytes {
                    return false;
                }
                for value in values {
                    size = size.saturating_add(value.as_str().len());
                    if size > limits.max_attribute_bytes {
                        return false;
                    }
                }
                size
            }
            _ => return false,
        };
        bytes = bytes
            .saturating_add(label.key.as_str().len())
            .saturating_add(value_bytes);
        if bytes > limits.max_attribute_bytes {
            return false;
        }
    }
    true
}

/// Owner of the dedicated metrics aggregation worker.
///
/// Stop producers, then call `finish` on a thread allowed to wait before
/// flushing or shutting down the meter provider. Dropping the owner initiates
/// a best-effort drain without waiting for it.
pub struct OperationMetricWorker {
    queue: Arc<MetricQueue>,
    worker: Option<thread::JoinHandle<io::Result<()>>>,
}

/// Pending operation-metric drain running on a control thread.
/// A timed-out wait leaves the same handle available for a later wait.
pub struct OperationMetricDrain {
    done: mpsc::Receiver<io::Result<OperationMetricBufferStats>>,
}

impl OperationMetricDrain {
    /// Poll without blocking. A completed result is consumed once.
    pub fn try_wait(&self) -> Option<io::Result<OperationMetricBufferStats>> {
        match self.done.try_recv() {
            Ok(result) => Some(result),
            Err(mpsc::TryRecvError::Empty) => None,
            Err(mpsc::TryRecvError::Disconnected) => Some(Err(io::Error::other(
                "operation metric drain stopped without a result",
            ))),
        }
    }

    /// Wait up to `timeout`; a timeout does not cancel the drain.
    pub fn wait(&self, timeout: Duration) -> io::Result<OperationMetricBufferStats> {
        match self.done.recv_timeout(timeout) {
            Ok(result) => result,
            Err(mpsc::RecvTimeoutError::Timeout) => Err(io::Error::new(
                io::ErrorKind::TimedOut,
                "operation metric drain timed out",
            )),
            Err(mpsc::RecvTimeoutError::Disconnected) => Err(io::Error::other(
                "operation metric drain stopped without a result",
            )),
        }
    }
}

impl OperationMetricWorker {
    /// Return current accepted and dropped counts without waiting for export.
    pub fn stats(&self) -> OperationMetricBufferStats {
        self.queue.stats()
    }

    /// Close admission and wait for accepted observations to reach the SDK.
    pub fn finish(mut self) -> io::Result<OperationMetricBufferStats> {
        self.queue.stop();
        if let Some(worker) = self.worker.take() {
            worker
                .join()
                .map_err(|_| io::Error::other("operation metric worker panicked"))??;
        }
        Ok(self.queue.stats())
    }

    /// Start the final drain without waiting on the calling thread.
    /// Wait for its result before flushing or stopping the meter provider.
    pub fn begin_finish(self) -> io::Result<OperationMetricDrain> {
        self.try_begin_finish()
            .map_err(|failure| failure.into_parts().0)
    }

    /// Close admission and start a drain, returning the worker if its
    /// coordinator cannot start. Retry or finish it on a control thread.
    pub fn try_begin_finish(self) -> Result<OperationMetricDrain, crate::DrainStartError<Self>> {
        self.queue.stop();
        let (sender, done) = mpsc::sync_channel(1);
        crate::delivery::start_owned(self, "gotel-operation-metric-drain", move |worker| {
            let _ = sender.send(worker.finish());
        })?;
        Ok(OperationMetricDrain { done })
    }
}

impl Drop for OperationMetricWorker {
    fn drop(&mut self) {
        self.queue.stop();
    }
}

impl OperationMetrics {
    pub(crate) fn from_instruments(count: Counter<u64>, duration: Histogram<f64>) -> Self {
        Self {
            count,
            duration,
            buffered: None,
        }
    }

    /// Create instruments once using stable names owned by the application.
    pub fn new(meter: &Meter, count: &'static str, duration: &'static str) -> Self {
        Self::from_instruments(
            meter.u64_counter(count).build(),
            meter.f64_histogram(duration).with_unit("s").build(),
        )
    }

    /// Create instruments backed by a bounded lock-free producer queue.
    /// The worker must finish before the meter provider is flushed or stopped.
    pub fn buffered(
        meter: &Meter,
        count: &'static str,
        duration: &'static str,
        limits: OperationMetricBufferConfig,
    ) -> io::Result<(Self, OperationMetricWorker)> {
        Self::buffered_with_notifier(
            meter,
            count,
            duration,
            limits,
            crate::delivery::notify_after_unwind,
        )
    }

    fn buffered_with_notifier(
        meter: &Meter,
        count: &'static str,
        duration: &'static str,
        limits: OperationMetricBufferConfig,
        notify: impl Fn() + Send + 'static,
    ) -> io::Result<(Self, OperationMetricWorker)> {
        if limits.queue_records == 0
            || limits.batch_records == 0
            || limits.batch_records > limits.queue_records
            || limits.max_attributes == 0
            || limits.max_attribute_bytes == 0
            || limits.interval.is_zero()
        {
            return Err(io::Error::new(
                io::ErrorKind::InvalidInput,
                "operation metric buffer limits must be positive",
            ));
        }
        let slot_bytes = std::mem::size_of::<MetricObservation>()
            .saturating_add(3 * std::mem::size_of::<usize>());
        if limits.queue_records > (isize::MAX as usize) / slot_bytes {
            return Err(io::Error::new(
                io::ErrorKind::InvalidInput,
                "operation metric queue is too large",
            ));
        }
        let mut metrics = Self::new(meter, count, duration);
        let queue = Arc::new(MetricQueue {
            records: ArrayQueue::new(limits.queue_records),
            tracker: OperationTracker::default(),
            stopping: AtomicBool::new(false),
            notified: AtomicBool::new(false),
            urgent: AtomicBool::new(false),
            worker: OnceLock::new(),
            accepted: AtomicU64::new(0),
            dropped: AtomicU64::new(0),
            limits,
        });
        let background = Arc::clone(&queue);
        let counter = metrics.count.clone();
        let histogram = metrics.duration.clone();
        let accepted = meter.u64_counter("gotel.operation.buffer.accepted").build();
        let dropped = meter.u64_counter("gotel.operation.buffer.dropped").build();
        let metric_label = [KeyValue::new("gotel.operation.metric", count)];
        let worker = thread::Builder::new()
            .name("gotel-operation-metrics".into())
            .spawn(move || {
                let _ = background.worker.set(thread::current());
                let mut failed = false;
                let deliver = |observation: MetricObservation| {
                    // An instrument panic must not strand other accepted records
                    // or replace an application panic on a producer thread.
                    let duration_ok =
                        std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
                            histogram.record(observation.seconds, &observation.labels)
                        }))
                        .is_ok();
                    let count_ok = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
                        counter.add(1, &observation.labels)
                    }))
                    .is_ok();
                    // The panic hook and Operation::drop may have requested
                    // a flush before this observation reached the SDK. A
                    // second coalesced request closes that ordering gap.
                    if observation.flush_after {
                        let _ = std::panic::catch_unwind(std::panic::AssertUnwindSafe(&notify));
                    }
                    duration_ok && count_ok
                };
                let mut reported = OperationMetricBufferStats::default();
                let mut last_report = Instant::now();
                let mut report = |current| {
                    report_buffer_stats(current, &mut reported, |was_accepted, amount| {
                        std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
                            if was_accepted {
                                accepted.add(amount, &metric_label);
                            } else {
                                dropped.add(amount, &metric_label);
                            }
                        }))
                        .is_ok()
                    })
                };
                let mut last_batch = Instant::now();
                let mut urgent_drain = UrgentDrain::default();
                loop {
                    if background.stopping.load(Ordering::Acquire) {
                        background.tracker.close_and_wait();
                        while let Some(observation) = background.records.pop() {
                            failed |= !deliver(observation);
                        }
                        failed |= !report(background.stats());
                        if background.urgent.swap(false, Ordering::AcqRel) || urgent_drain.active {
                            let _ = std::panic::catch_unwind(std::panic::AssertUnwindSafe(&notify));
                        }
                        break;
                    }
                    if background.urgent.swap(false, Ordering::AcqRel) {
                        urgent_drain.request();
                    }
                    let mut flush_after_drain = false;
                    if urgent_drain.active
                        || background.records.len() >= background.limits.batch_records
                        || last_batch.elapsed() >= background.limits.interval
                    {
                        // Limit each pass so continuously busy producers cannot
                        // starve stats or shutdown. Continue immediately while a
                        // full batch remains, and wake promptly on an unwind.
                        for _ in 0..background.limits.batch_records {
                            let Some(observation) = background.records.pop() else {
                                break;
                            };
                            failed |= !deliver(observation);
                        }
                        last_batch = Instant::now();
                        flush_after_drain = urgent_drain.after_batch(background.records.is_empty());
                    }
                    if flush_after_drain || last_report.elapsed() >= background.limits.interval {
                        failed |= !report(background.stats());
                        last_report = Instant::now();
                    }
                    if flush_after_drain {
                        let _ = std::panic::catch_unwind(std::panic::AssertUnwindSafe(&notify));
                    }
                    background.notified.store(false, Ordering::Release);
                    // Recheck after clearing the wake flag: a producer that
                    // raced with the clear either observes it or is seen here.
                    if urgent_drain.active
                        || background.stopping.load(Ordering::Acquire)
                        || background.urgent.load(Ordering::Acquire)
                        || background.records.len() >= background.limits.batch_records
                    {
                        continue;
                    }
                    let remaining = background
                        .limits
                        .interval
                        .saturating_sub(last_batch.elapsed());
                    if !remaining.is_zero() {
                        thread::park_timeout(remaining);
                    }
                }
                if failed {
                    Err(io::Error::other("operation metric instrument panicked"))
                } else {
                    Ok(())
                }
            })?;
        metrics.buffered = Some(Arc::clone(&queue));
        Ok((
            metrics,
            OperationMetricWorker {
                queue,
                worker: Some(worker),
            },
        ))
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

// A failure in one telemetry signal must not prevent the other signals from
// being finalized. Preserve the first panic for explicit callers; during an
// existing unwind, keep the application's original panic instead.
fn complete_steps(apply: impl FnOnce(), observe: impl FnOnce(), end: impl FnOnce()) {
    use std::panic::{catch_unwind, resume_unwind, AssertUnwindSafe};
    let mut failure = catch_unwind(AssertUnwindSafe(apply)).err();
    if let Err(error) = catch_unwind(AssertUnwindSafe(observe)) {
        if failure.is_none() {
            failure = Some(error);
        }
    }
    if let Err(error) = catch_unwind(AssertUnwindSafe(end)) {
        if failure.is_none() {
            failure = Some(error);
        }
    }
    if let Some(error) = failure {
        if !thread::panicking() {
            resume_unwind(error);
        }
    }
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
        assert!(
            self.permit.is_none(),
            "an operation may hold only one tracker permit"
        );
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
        complete_steps(
            || result.apply(&self.context, error_type),
            || {
                if let Some(metrics) = &self.metrics {
                    self.labels
                        .push(KeyValue::new("operation.outcome", result.as_str()));
                    let elapsed = self.started.elapsed().as_secs_f64();
                    if let Some(buffer) = &metrics.buffered {
                        buffer.submit(elapsed, std::mem::take(&mut self.labels));
                    } else {
                        metrics.duration.record(elapsed, &self.labels);
                        metrics.count.add(1, &self.labels);
                    }
                }
            },
            || self.context.span().end(),
        );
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
                if panicking {
                    Outcome::Error
                } else {
                    Outcome::Cancelled
                },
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
    #[test]
    fn buffer_stats_report_deltas_without_duplicate_counts() {
        use super::{report_buffer_stats, OperationMetricBufferStats};
        let mut reported = OperationMetricBufferStats::default();
        let mut sent = Vec::new();
        assert!(report_buffer_stats(
            OperationMetricBufferStats {
                accepted: 4,
                dropped: 1
            },
            &mut reported,
            |accepted, count| {
                sent.push((accepted, count));
                true
            }
        ));
        assert!(report_buffer_stats(
            OperationMetricBufferStats {
                accepted: 4,
                dropped: 1
            },
            &mut reported,
            |accepted, count| {
                sent.push((accepted, count));
                true
            }
        ));
        assert!(!report_buffer_stats(
            OperationMetricBufferStats {
                accepted: 7,
                dropped: 3
            },
            &mut reported,
            |accepted, count| {
                sent.push((accepted, count));
                !accepted
            }
        ));
        assert!(report_buffer_stats(
            OperationMetricBufferStats {
                accepted: 8,
                dropped: 3
            },
            &mut reported,
            |accepted, count| {
                sent.push((accepted, count));
                true
            }
        ));
        assert_eq!(
            sent,
            [(true, 4), (false, 1), (true, 3), (false, 2), (true, 1)]
        );
    }

    use super::*;
    use crate::Application;
    use opentelemetry::{metrics::MeterProvider, trace::SpanKind};
    use opentelemetry_sdk::{
        error::OTelSdkResult,
        logs::SdkLoggerProvider,
        metrics::SdkMeterProvider,
        trace::{SdkTracerProvider, SpanData, SpanProcessor},
    };
    use std::{panic::AssertUnwindSafe, time::Duration};

    #[test]
    fn buffered_metrics_drain_concurrent_producers_before_provider_flush() {
        use opentelemetry_sdk::metrics::{
            data::{AggregatedMetrics, MetricData},
            InMemoryMetricExporter, PeriodicReader,
        };
        let exporter = InMemoryMetricExporter::default();
        let provider = SdkMeterProvider::builder()
            .with_reader(PeriodicReader::builder(exporter.clone()).build())
            .build();
        let meter = provider.meter("fixture");
        let limits = OperationMetricBufferConfig {
            queue_records: 128,
            batch_records: 64,
            ..Default::default()
        };
        let (metrics, worker) =
            OperationMetrics::buffered(&meter, "fixture.count", "fixture.duration", limits)
                .unwrap();
        let mut producers = Vec::new();
        for _ in 0..4 {
            let producer_metrics = metrics.clone();
            producers.push(thread::spawn(move || {
                for _ in 0..16 {
                    Operation::new(Context::new(), Some(producer_metrics.clone()), Vec::new())
                        .finish(Outcome::Success, None);
                }
            }));
        }
        for producer in producers {
            producer.join().unwrap();
        }
        let stats = worker.finish().unwrap();
        assert_eq!(
            stats,
            OperationMetricBufferStats {
                accepted: 64,
                dropped: 0
            }
        );
        provider.force_flush().unwrap();
        let batches = exporter.get_finished_metrics().unwrap();
        let total: u64 = batches
            .iter()
            .flat_map(|batch| batch.scope_metrics())
            .flat_map(|scope| scope.metrics())
            .filter(|metric| metric.name() == "fixture.count")
            .filter_map(|metric| match metric.data() {
                AggregatedMetrics::U64(MetricData::Sum(sum)) => {
                    Some(sum.data_points().map(|point| point.value()).sum::<u64>())
                }
                _ => None,
            })
            .sum();
        assert_eq!(total, 64);
        metrics.buffered.as_ref().unwrap().submit(1.0, Vec::new());
        assert_eq!(metrics.buffered.as_ref().unwrap().stats().dropped, 1);
    }

    #[test]
    fn metric_shutdown_drains_producer_admitted_before_close() {
        use opentelemetry_sdk::metrics::{
            data::{AggregatedMetrics, MetricData},
            InMemoryMetricExporter, PeriodicReader,
        };
        let exporter = InMemoryMetricExporter::default();
        let provider = SdkMeterProvider::builder()
            .with_reader(PeriodicReader::builder(exporter.clone()).build())
            .build();
        let meter = provider.meter("fixture");
        let (metrics, worker) = OperationMetrics::buffered(
            &meter,
            "fixture.count",
            "fixture.duration",
            Default::default(),
        )
        .unwrap();
        let queue = Arc::clone(metrics.buffered.as_ref().unwrap());

        // Model a producer paused immediately after admission. Closing the
        // queue must wait for it even if the queue was empty at that moment.
        let permit = queue.tracker.try_acquire().unwrap();
        let drain = worker.begin_finish().unwrap();
        assert!(queue.tracker.try_acquire().is_none());
        assert!(queue
            .records
            .push(MetricObservation {
                seconds: 1.0,
                labels: Vec::new().into_boxed_slice(),
                flush_after: false,
            })
            .is_ok());
        queue.accepted.fetch_add(1, Ordering::Relaxed);
        queue.wake();
        drop(permit);

        assert_eq!(drain.wait(Duration::from_secs(1)).unwrap().accepted, 1);
        provider.force_flush().unwrap();
        let total: u64 = exporter
            .get_finished_metrics()
            .unwrap()
            .iter()
            .flat_map(|batch| batch.scope_metrics())
            .flat_map(|scope| scope.metrics())
            .filter(|metric| metric.name() == "fixture.count")
            .filter_map(|metric| match metric.data() {
                AggregatedMetrics::U64(MetricData::Sum(sum)) => {
                    Some(sum.data_points().map(|point| point.value()).sum::<u64>())
                }
                _ => None,
            })
            .sum();
        assert_eq!(total, 1);
    }

    #[test]
    fn metric_queue_drops_full_closed_and_oversized_observations() {
        let limits = OperationMetricBufferConfig {
            queue_records: 1,
            batch_records: 1,
            max_attributes: 1,
            max_attribute_bytes: 4,
            interval: Duration::from_millis(1),
        };
        let queue = MetricQueue {
            records: ArrayQueue::new(1),
            tracker: OperationTracker::default(),
            stopping: AtomicBool::new(false),
            notified: AtomicBool::new(false),
            urgent: AtomicBool::new(false),
            worker: OnceLock::new(),
            accepted: AtomicU64::new(0),
            dropped: AtomicU64::new(0),
            limits,
        };
        queue.submit(1.0, vec![KeyValue::new("a", "b")]);
        queue.submit(1.0, vec![KeyValue::new("a", "b")]);
        queue.submit(1.0, vec![KeyValue::new("too-large", "b")]);
        queue.stop();
        queue.submit(1.0, Vec::new());
        assert_eq!(
            queue.stats(),
            OperationMetricBufferStats {
                accepted: 1,
                dropped: 3
            }
        );
        assert!(queue.records.pop().is_some());
        assert!(queue.records.pop().is_none());
    }

    #[test]
    fn metric_attribute_limits_cover_unicode_arrays_and_exact_boundaries() {
        let mut limits = OperationMetricBufferConfig {
            max_attributes: 2,
            max_attribute_bytes: 4,
            ..Default::default()
        };
        // Logical byte limits count UTF-8 bytes, not characters.
        let unicode = [KeyValue::new("k", "éx")];
        assert!(metric_labels_fit(&unicode, limits));
        limits.max_attribute_bytes = 3;
        assert!(!metric_labels_fit(&unicode, limits));

        let values = [KeyValue::new("k", Value::Array(Array::I64(vec![1, 2])))];
        limits.max_attribute_bytes = 17;
        assert!(metric_labels_fit(&values, limits));
        limits.max_attribute_bytes = 16;
        assert!(!metric_labels_fit(&values, limits));

        let labels = [KeyValue::new("a", ""), KeyValue::new("b", "")];
        limits.max_attribute_bytes = 2;
        assert!(metric_labels_fit(&labels, limits));
        limits.max_attributes = 1;
        assert!(!metric_labels_fit(&labels, limits));
    }

    #[test]
    fn metric_attribute_limit_counts_retained_array_capacity() {
        let limits = OperationMetricBufferConfig {
            max_attributes: 1,
            max_attribute_bytes: 64,
            ..Default::default()
        };
        let bools = Vec::<bool>::with_capacity(128);
        let ints = Vec::<i64>::with_capacity(128);
        let floats = Vec::<f64>::with_capacity(128);
        let strings = Vec::<opentelemetry::StringValue>::with_capacity(128);
        for array in [
            Array::Bool(bools),
            Array::I64(ints),
            Array::F64(floats),
            Array::String(strings),
        ] {
            // An empty array can still retain a large allocation in the queue.
            assert!(!metric_labels_fit(
                &[KeyValue::new("k", Value::Array(array))],
                limits
            ));
        }
        let mut small = Vec::<i64>::with_capacity(2);
        small.push(42);
        assert!(metric_labels_fit(
            &[KeyValue::new("k", Value::Array(Array::I64(small)))],
            limits
        ));
    }

    #[test]
    fn operation_unwind_marks_queued_metric_for_a_followup_flush() {
        struct DuringUnwind(Arc<MetricQueue>);
        impl Drop for DuringUnwind {
            fn drop(&mut self) {
                self.0.submit(1.0, vec![KeyValue::new("result", "error")]);
            }
        }
        let queue = Arc::new(MetricQueue {
            records: ArrayQueue::new(1),
            tracker: OperationTracker::default(),
            stopping: AtomicBool::new(false),
            notified: AtomicBool::new(false),
            urgent: AtomicBool::new(false),
            worker: OnceLock::new(),
            accepted: AtomicU64::new(0),
            dropped: AtomicU64::new(0),
            limits: OperationMetricBufferConfig::default(),
        });
        let producer = Arc::clone(&queue);
        let _ = std::panic::catch_unwind(AssertUnwindSafe(move || {
            let _during_unwind = DuringUnwind(producer);
            panic!("fixture");
        }));
        assert!(queue.records.pop().unwrap().flush_after);
    }

    #[test]
    fn dropped_unwind_observations_still_request_a_drain() {
        struct DuringUnwind {
            queue: Arc<MetricQueue>,
            labels: Vec<KeyValue>,
        }
        impl Drop for DuringUnwind {
            fn drop(&mut self) {
                self.queue.submit(1.0, std::mem::take(&mut self.labels));
            }
        }
        for mode in ["full", "oversized", "closed"] {
            let limits = OperationMetricBufferConfig {
                queue_records: 1,
                batch_records: 1,
                max_attributes: 1,
                max_attribute_bytes: 8,
                ..Default::default()
            };
            let queue = Arc::new(MetricQueue {
                records: ArrayQueue::new(1),
                tracker: OperationTracker::default(),
                stopping: AtomicBool::new(false),
                notified: AtomicBool::new(false),
                urgent: AtomicBool::new(false),
                worker: OnceLock::new(),
                accepted: AtomicU64::new(0),
                dropped: AtomicU64::new(0),
                limits,
            });
            if mode == "full" {
                queue.submit(1.0, Vec::new());
                queue.notified.store(false, Ordering::Release);
            }
            if mode == "closed" {
                queue.tracker.close();
            }
            let producer = Arc::clone(&queue);
            let _ = std::panic::catch_unwind(AssertUnwindSafe(move || {
                let _during_unwind = DuringUnwind {
                    queue: producer,
                    labels: if mode == "oversized" {
                        vec![KeyValue::new("oversized", "value")]
                    } else {
                        Vec::new()
                    },
                };
                panic!("fixture");
            }));
            assert_eq!(queue.stats().dropped, 1);
            assert!(queue.urgent.load(Ordering::Acquire));
            assert!(queue.notified.load(Ordering::Acquire));
        }
    }

    #[test]
    fn urgent_notification_progresses_under_load_and_after_drain() {
        let mut urgent = UrgentDrain::default();
        assert!(!urgent.after_batch(true));
        urgent.request();
        assert!(urgent.after_batch(false));
        assert!(urgent.active);
        assert!(!urgent.after_batch(false));
        // A second panic while the queue remains busy starts a new request.
        urgent.request();
        assert!(urgent.after_batch(false));
        assert!(!urgent.after_batch(false));
        assert!(urgent.after_batch(true));
        assert!(!urgent.active);
        assert!(!urgent.after_batch(true));
        // An empty first drain needs only one notification.
        urgent.request();
        assert!(urgent.after_batch(true));
        assert!(!urgent.active);
    }

    #[test]
    fn metric_queue_wakes_only_at_batch_threshold() {
        let limits = OperationMetricBufferConfig {
            queue_records: 3,
            batch_records: 2,
            ..Default::default()
        };
        let queue = MetricQueue {
            records: ArrayQueue::new(limits.queue_records),
            tracker: OperationTracker::default(),
            stopping: AtomicBool::new(false),
            notified: AtomicBool::new(false),
            urgent: AtomicBool::new(false),
            worker: OnceLock::new(),
            accepted: AtomicU64::new(0),
            dropped: AtomicU64::new(0),
            limits,
        };
        queue.submit(1.0, Vec::new());
        assert!(!queue.notified.load(Ordering::Acquire));
        assert_eq!(queue.records.len(), 1);
        queue.submit(1.0, Vec::new());
        assert!(queue.notified.load(Ordering::Acquire));
        assert_eq!(queue.records.len(), 2);
        assert!(!queue.urgent.load(Ordering::Acquire));
    }

    // Wait for a running worker without depending on a fixed scheduling delay.
    fn wait_for_metric_queue(queue: &MetricQueue) {
        let deadline = Instant::now() + Duration::from_secs(1);
        while !queue.records.is_empty() {
            assert!(
                Instant::now() < deadline,
                "operation worker did not drain queued records"
            );
            thread::yield_now();
        }
    }

    #[test]
    fn operation_worker_drains_at_threshold_and_interval() {
        let provider = SdkMeterProvider::default();
        let meter = provider.meter("fixture");
        let limits = OperationMetricBufferConfig {
            queue_records: 4,
            batch_records: 2,
            interval: Duration::from_secs(5),
            ..Default::default()
        };
        let (metrics, worker) =
            OperationMetrics::buffered(&meter, "count", "duration", limits).unwrap();
        let queue = Arc::clone(metrics.buffered.as_ref().unwrap());
        queue.submit(1.0, Vec::new());
        assert_eq!(queue.records.len(), 1);
        queue.submit(1.0, Vec::new());
        wait_for_metric_queue(&queue);
        assert_eq!(worker.finish().unwrap().accepted, 2);

        let limits = OperationMetricBufferConfig {
            queue_records: 4,
            batch_records: 2,
            interval: Duration::from_millis(10),
            ..Default::default()
        };
        let (metrics, worker) =
            OperationMetrics::buffered(&meter, "count", "duration", limits).unwrap();
        let queue = Arc::clone(metrics.buffered.as_ref().unwrap());
        queue.submit(1.0, Vec::new());
        wait_for_metric_queue(&queue);
        assert_eq!(worker.finish().unwrap().accepted, 1);
    }

    #[test]
    fn unwind_drains_partial_batches_without_waiting_for_interval() {
        struct DuringUnwind(Arc<MetricQueue>);
        impl Drop for DuringUnwind {
            fn drop(&mut self) {
                self.0.submit(1.0, Vec::new());
            }
        }
        let provider = SdkMeterProvider::default();
        let meter = provider.meter("fixture");
        let limits = OperationMetricBufferConfig {
            queue_records: 8,
            batch_records: 4,
            interval: Duration::from_secs(5),
            ..Default::default()
        };
        let (metrics, worker) =
            OperationMetrics::buffered(&meter, "count", "duration", limits).unwrap();
        let queue = Arc::clone(metrics.buffered.as_ref().unwrap());
        // The urgent record follows an incomplete batch and must not wait
        // for the long timer or the normal count threshold.
        for _ in 0..2 {
            queue.submit(1.0, Vec::new());
        }
        let producer = Arc::clone(&queue);
        let _ = std::panic::catch_unwind(AssertUnwindSafe(move || {
            let _during_unwind = DuringUnwind(producer);
            panic!("fixture");
        }));
        wait_for_metric_queue(&queue);
        assert_eq!(worker.finish().unwrap().accepted, 3);
    }

    #[test]
    fn urgent_notification_follows_delivery_and_drop_statistics() {
        use opentelemetry_sdk::metrics::{
            data::{AggregatedMetrics, MetricData},
            InMemoryMetricExporter, PeriodicReader,
        };
        let exporter = InMemoryMetricExporter::default();
        let provider = SdkMeterProvider::builder()
            .with_reader(PeriodicReader::builder(exporter.clone()).build())
            .build();
        let meter = provider.meter("fixture");
        let (notified, notifications) = mpsc::channel();
        let limits = OperationMetricBufferConfig {
            queue_records: 8,
            batch_records: 4,
            max_attributes: 1,
            interval: Duration::from_secs(5),
            ..Default::default()
        };
        let (metrics, worker) = OperationMetrics::buffered_with_notifier(
            &meter,
            "fixture.urgent.count",
            "fixture.urgent.duration",
            limits,
            move || {
                let _ = notified.send(());
            },
        )
        .unwrap();
        let queue = Arc::clone(metrics.buffered.as_ref().unwrap());
        queue.submit(1.0, Vec::new());
        queue.submit(1.0, Vec::new());
        queue.submit(1.0, vec![KeyValue::new("one", 1), KeyValue::new("two", 2)]);
        // The previous unit test establishes that rejected unwind submissions
        // set this same flag. Keep this ordering test independent of the
        // process-global panic hook and test runner's parallelism.
        queue.request_urgent_drain();
        notifications.recv_timeout(Duration::from_secs(1)).unwrap();
        provider.force_flush().unwrap();
        let batches = exporter.get_finished_metrics().unwrap();
        let total = |name: &str| -> u64 {
            batches
                .iter()
                .flat_map(|batch| batch.scope_metrics())
                .flat_map(|scope| scope.metrics())
                .filter(|metric| metric.name() == name)
                .filter_map(|metric| match metric.data() {
                    AggregatedMetrics::U64(MetricData::Sum(sum)) => {
                        Some(sum.data_points().map(|point| point.value()).sum::<u64>())
                    }
                    _ => None,
                })
                .sum()
        };
        assert_eq!(total("fixture.urgent.count"), 2);
        assert_eq!(total("gotel.operation.buffer.accepted"), 2);
        assert_eq!(total("gotel.operation.buffer.dropped"), 1);
        let stats = worker.finish().unwrap();
        assert_eq!(stats.accepted, 2);
        assert_eq!(stats.dropped, 1);
    }

    #[test]
    fn metric_buffer_rejects_invalid_batch_thresholds() {
        let provider = SdkMeterProvider::default();
        let meter = provider.meter("fixture");
        for batch_records in [0, 3] {
            let limits = OperationMetricBufferConfig {
                queue_records: 2,
                batch_records,
                ..Default::default()
            };
            assert!(OperationMetrics::buffered(&meter, "count", "duration", limits).is_err());
        }
    }

    #[test]
    fn metric_buffer_rejects_zero_limits() {
        let provider = SdkMeterProvider::default();
        let meter = provider.meter("fixture");
        let limits = OperationMetricBufferConfig {
            queue_records: 0,
            ..Default::default()
        };
        assert!(OperationMetrics::buffered(&meter, "count", "duration", limits).is_err());
    }

    #[test]
    fn metric_drain_timeout_can_be_retried() {
        let (sender, done) = mpsc::sync_channel(1);
        let drain = OperationMetricDrain { done };
        assert!(drain.try_wait().is_none());
        assert_eq!(
            drain.wait(Duration::ZERO).unwrap_err().kind(),
            io::ErrorKind::TimedOut
        );
        let stats = OperationMetricBufferStats {
            accepted: 2,
            dropped: 1,
        };
        sender.send(Ok(stats)).unwrap();
        assert_eq!(drain.wait(Duration::from_secs(1)).unwrap(), stats);
    }

    #[test]
    fn asynchronous_metric_drain_closes_admission_before_returning() {
        let provider = SdkMeterProvider::default();
        let meter = provider.meter("fixture");
        let (metrics, worker) =
            OperationMetrics::buffered(&meter, "count", "duration", Default::default()).unwrap();
        let queue = Arc::clone(metrics.buffered.as_ref().unwrap());
        queue.submit(1.0, Vec::new());
        let drain = worker.begin_finish().unwrap();
        queue.submit(1.0, Vec::new());
        assert_eq!(drain.wait(Duration::from_secs(1)).unwrap().accepted, 1);
        assert_eq!(queue.stats().dropped, 1);
    }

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
            assert!(
                Instant::now() < deadline,
                "shutdown did not close admission"
            );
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
            assert!(
                Instant::now() < deadline,
                "shutdown did not close admission"
            );
            std::thread::yield_now();
        }
        assert!(tracker.try_acquire().is_none());
        assert!(finished.try_recv().is_err());
        drop(releases);
        for producer in producers {
            producer.join().unwrap();
        }
        finished.recv_timeout(Duration::from_secs(1)).unwrap();
        worker.join().unwrap();
    }

    #[test]
    fn operation_releases_tracker_on_finish_and_unwind() {
        let tracker = OperationTracker::default();
        let app = Application::with_providers(
            "fixture",
            SdkTracerProvider::builder().build(),
            SdkMeterProvider::default(),
            SdkLoggerProvider::builder().build(),
        )
        .unwrap();
        let operation = app
            .operation(&Context::new(), "work", SpanKind::Internal)
            .unwrap()
            .with_permit(tracker.try_acquire().unwrap());
        assert_eq!(tracker.0.state.load(Ordering::Acquire) & TRACKER_COUNT, 1);
        operation.finish(Outcome::Success, None);
        assert_eq!(tracker.0.state.load(Ordering::Acquire) & TRACKER_COUNT, 0);
        let operation = app
            .operation(&Context::new(), "work", SpanKind::Internal)
            .unwrap()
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
            "fixture",
            SdkTracerProvider::builder().build(),
            SdkMeterProvider::default(),
            SdkLoggerProvider::builder().build(),
        )
        .unwrap();
        assert!(app
            .tracked_operation(
                &tracker,
                &Context::new(),
                "invalid name",
                SpanKind::Internal
            )
            .is_err());
        assert_eq!(tracker.0.state.load(Ordering::Acquire) & TRACKER_COUNT, 0);
        let operation = app
            .tracked_operation(&tracker, &Context::new(), "work", SpanKind::Internal)
            .unwrap()
            .unwrap();
        operation.finish(Outcome::Success, None);
        tracker.close_and_wait();
        assert!(app
            .tracked_operation(&tracker, &Context::new(), "work", SpanKind::Internal)
            .unwrap()
            .is_none());
    }

    #[derive(Debug)]
    struct PanicOnEnd;

    #[test]
    fn telemetry_completion_attempts_all_signals_and_preserves_first_panic() {
        use std::cell::RefCell;
        let calls = RefCell::new(Vec::new());
        let failure = std::panic::catch_unwind(AssertUnwindSafe(|| {
            complete_steps(
                || {
                    calls.borrow_mut().push("span attributes");
                    panic!("first failure");
                },
                || {
                    calls.borrow_mut().push("metrics");
                    panic!("second failure");
                },
                || calls.borrow_mut().push("span end"),
            );
        }))
        .expect_err("the first provider panic must propagate");
        assert_eq!(failure.downcast_ref::<&str>(), Some(&"first failure"));
        assert_eq!(*calls.borrow(), ["span attributes", "metrics", "span end"]);
    }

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
        let operation = app
            .operation(&Context::new(), "work", SpanKind::Internal)
            .unwrap();
        let result = std::panic::catch_unwind(AssertUnwindSafe(|| {
            let _operation = operation;
            std::panic::panic_any("application fixture");
        }));
        let panic = result.expect_err("application panic must propagate");
        assert_eq!(panic.downcast_ref::<&str>(), Some(&"application fixture"));
    }
}
