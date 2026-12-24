use crate::Application;
use opentelemetry_sdk::error::{OTelSdkError, OTelSdkResult};
use std::{
    cell::Cell,
    panic::{catch_unwind, AssertUnwindSafe},
    sync::{
        atomic::{AtomicBool, Ordering},
        mpsc::{self, Receiver, RecvTimeoutError, TryRecvError, TrySendError},
        Arc, Mutex, OnceLock, RwLock,
    },
    thread,
    time::Duration,
};

thread_local! {
    static FLUSHING: Cell<bool> = const { Cell::new(false) };
}

static PANIC_NOTIFICATION: OnceLock<fn()> = OnceLock::new();

// Panic hooks may run during thread-local teardown. Accessing a destroyed
// LocalKey with `with` would panic again from inside the hook and abort the
// process. In that case skip the best-effort notification: delivery may no
// longer have a usable reentrancy guard on this thread.
fn may_notify_after_panic() -> bool {
    FLUSHING.try_with(|state| !state.get()).unwrap_or(false)
}

// The hook runs before unwinding. Operations request another coalesced flush
// after ending their span so an early hook-triggered flush cannot miss it.
pub(crate) fn notify_after_unwind() {
    if may_notify_after_panic() {
        if let Some(notify) = PANIC_NOTIFICATION.get() {
            notify();
        }
    }
}

pub(crate) fn guarded_delivery(
    operation: &str,
    deliver: impl FnOnce() -> OTelSdkResult,
) -> OTelSdkResult {
    let previous = FLUSHING.with(|state| state.replace(true));
    let result = catch_unwind(AssertUnwindSafe(deliver)).unwrap_or_else(|_| {
        Err(OTelSdkError::InternalFailure(format!(
            "telemetry provider panicked during {operation}"
        )))
    });
    FLUSHING.with(|state| state.set(previous));
    result
}

/// If the OS cannot start a signal worker, run that signal on the control
/// thread after all other worker starts have been attempted. This function is
/// used only by synchronous flush/shutdown operations, never by producers.
pub(crate) fn join_or_deliver<'scope>(
    worker: std::io::Result<thread::ScopedJoinHandle<'scope, OTelSdkResult>>,
    operation: &str,
    fallback: impl FnOnce() -> OTelSdkResult,
) -> OTelSdkResult {
    match worker {
        Ok(worker) => worker.join().unwrap_or_else(|_| {
            Err(OTelSdkError::InternalFailure(format!(
                "telemetry worker panicked during {operation}"
            )))
        }),
        Err(_) => guarded_delivery(operation, fallback),
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum FlushMessage {
    Direct,
    Wake,
}

fn run_flush_worker(
    receiver: Receiver<FlushMessage>,
    urgent: &AtomicBool,
    mut flush: impl FnMut() -> OTelSdkResult,
) -> OTelSdkResult {
    let mut result = Ok(());
    loop {
        let notification = match receiver.recv_timeout(Duration::from_millis(50)) {
            Ok(FlushMessage::Direct) => true,
            Ok(FlushMessage::Wake) | Err(RecvTimeoutError::Timeout) => false,
            Err(RecvTimeoutError::Disconnected) => break,
        };
        let pending = urgent.swap(false, Ordering::AcqRel);
        if notification || pending {
            if let Err(error) = guarded_delivery("flush", &mut flush) {
                result = Err(error);
            }
        }
    }
    if urgent.swap(false, Ordering::AcqRel) {
        if let Err(error) = guarded_delivery("final flush", &mut flush) {
            result = Err(error);
        }
    }
    result
}

/// A pending drain of the application's owned OpenTelemetry providers.
///
/// Dropping this handle leaves the drain running. The process must remain
/// alive until it completes if the buffered records are needed.
pub struct Shutdown {
    done: Receiver<OTelSdkResult>,
}

/// A coordinator could not be started. The application remains owned by this
/// error so the caller can retry or perform a synchronous control-thread drain.
pub struct ShutdownStartError {
    error: std::io::Error,
    application: Application,
}

impl ShutdownStartError {
    /// Recover the original spawn error and the still-owned providers.
    pub fn into_parts(self) -> (std::io::Error, Application) {
        (self.error, self.application)
    }
}

impl std::fmt::Debug for ShutdownStartError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("ShutdownStartError")
            .field("error", &self.error)
            .finish_non_exhaustive()
    }
}

impl std::fmt::Display for ShutdownStartError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "could not start telemetry shutdown: {}", self.error)
    }
}

impl std::error::Error for ShutdownStartError {
    fn source(&self) -> Option<&(dyn std::error::Error + 'static)> {
        Some(&self.error)
    }
}

/// A drain coordinator could not start; the caller still owns its worker.
pub struct DrainStartError<T> {
    error: std::io::Error,
    worker: T,
}

impl<T> DrainStartError<T> {
    /// Recover the spawn error and worker for retry or synchronous draining.
    pub fn into_parts(self) -> (std::io::Error, T) {
        (self.error, self.worker)
    }
}

impl<T> std::fmt::Debug for DrainStartError<T> {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("DrainStartError")
            .field("error", &self.error)
            .finish_non_exhaustive()
    }
}

impl<T> std::fmt::Display for DrainStartError<T> {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "could not start telemetry drain: {}", self.error)
    }
}

impl<T> std::error::Error for DrainStartError<T> {
    fn source(&self) -> Option<&(dyn std::error::Error + 'static)> {
        Some(&self.error)
    }
}

pub(crate) fn start_owned<T: Send + 'static>(
    worker: T,
    name: &'static str,
    drain: impl FnOnce(T) + Send + 'static,
) -> Result<(), DrainStartError<T>> {
    start_owned_with(worker, drain, |task| {
        thread::Builder::new()
            .name(name.into())
            .spawn(task)
            .map(|_| ())
    })
}

fn start_owned_with<T: Send + 'static>(
    worker: T,
    drain: impl FnOnce(T) + Send + 'static,
    spawn: impl FnOnce(Box<dyn FnOnce() + Send>) -> std::io::Result<()>,
) -> Result<(), DrainStartError<T>> {
    let retained = Arc::new(Mutex::new(Some(worker)));
    let worker_slot = Arc::clone(&retained);
    let task = Box::new(move || {
        let worker = worker_slot
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .take()
            .expect("drain worker has one owner");
        drain(worker);
    });
    match spawn(task) {
        Ok(()) => Ok(()),
        Err(error) => {
            let worker = retained
                .lock()
                .unwrap_or_else(|poisoned| poisoned.into_inner())
                .take()
                .expect("failed drain spawn retains its worker");
            Err(DrainStartError { error, worker })
        }
    }
}

/// A pending flush of an application's owned providers.
///
/// Dropping the handle does not cancel the worker. Keep the process and the
/// application alive until it completes if buffered records are needed.
pub struct Flush {
    done: Receiver<OTelSdkResult>,
}

/// A dedicated, coalescing flush worker for rare failure paths.
/// Requesting a flush never waits for the worker or exporter. Stop producers,
/// then call `finish` on a thread allowed to wait before provider shutdown.
pub struct FlushWorker {
    sender: Option<mpsc::SyncSender<FlushMessage>>,
    worker: Option<thread::JoinHandle<OTelSdkResult>>,
    signal: FlushSignal,
    token: Arc<()>,
}

type WakeSlot = Arc<RwLock<Option<(Arc<()>, mpsc::SyncSender<FlushMessage>)>>>;

// The permit moves into the worker before it starts. It is also dropped when
// thread creation fails or setup unwinds, so a failed start cannot strand the
// reusable signal in its attached state.
struct FlushAttachment(Arc<AtomicBool>);

impl Drop for FlushAttachment {
    fn drop(&mut self) {
        self.0.store(false, Ordering::Release);
    }
}

/// Cloneable, nonblocking flush notification for producer and panic paths.
/// Stop producers before finishing the worker. This handle does not keep the
/// worker alive; a request while no worker is attached remains pending until a
/// replacement is attached, and is lost if no replacement ever starts.
#[derive(Clone, Default)]
pub struct FlushSignal {
    urgent: Arc<AtomicBool>,
    wake: WakeSlot,
    attached: Arc<AtomicBool>,
}

impl FlushSignal {
    /// Reuse an existing panic flag while retaining a replaceable worker wake.
    pub fn with_request_flag(urgent: Arc<AtomicBool>) -> Self {
        Self {
            urgent,
            ..Self::default()
        }
    }

    /// Request a flush without waiting. Returns true when this request sets a
    /// previously clear flag; false means another request is already pending.
    pub fn request(&self) -> bool {
        let first = !self.urgent.swap(true, Ordering::AcqRel);
        if first {
            // Panic and producer paths never wait for attachment or export.
            // A missed wake remains visible to the worker's periodic check.
            if let Ok(slot) = self.wake.try_read() {
                if let Some((_, sender)) = slot.as_ref() {
                    let _ = sender.try_send(FlushMessage::Wake);
                }
            }
        }
        first
    }
}

/// Result of a nonblocking request to the failure-flush worker.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum FlushRequest {
    /// A new flush was placed in the worker's queue.
    Queued,
    /// A flush request is already pending in the queue.
    Coalesced,
    /// The worker has stopped and cannot accept a request.
    Stopped,
}

impl FlushWorker {
    /// Start a failure-flush worker with its own request flag.
    pub fn new(app: &Application) -> std::io::Result<Self> {
        Self::with_request_flag(app, Arc::new(AtomicBool::new(false)))
    }

    /// Attach a reusable signal to this worker. Only one worker may use a
    /// signal at a time; an overlapping attachment returns `AlreadyExists`.
    /// A replacement can attach after the previous worker has exited, including
    /// after an unfinished handle is dropped and its worker drains in the background.
    pub fn with_signal(app: &Application, signal: &FlushSignal) -> std::io::Result<Self> {
        if signal
            .attached
            .compare_exchange(false, true, Ordering::AcqRel, Ordering::Acquire)
            .is_err()
        {
            return Err(std::io::Error::new(
                std::io::ErrorKind::AlreadyExists,
                "flush signal already has a worker",
            ));
        }
        let attachment = FlushAttachment(Arc::clone(&signal.attached));
        let app = app.background_copy();
        let (sender, receiver) = mpsc::sync_channel(1);
        let urgent = Arc::clone(&signal.urgent);
        let worker = thread::Builder::new()
            .name("gotel-failure-flush".into())
            .spawn(move || {
                let _attachment = attachment;
                run_flush_worker(receiver, &urgent, || app.force_flush())
            })?;
        let token = Arc::new(());
        {
            let mut slot = signal
                .wake
                .write()
                .unwrap_or_else(|poisoned| poisoned.into_inner());
            *slot = Some((Arc::clone(&token), sender.clone()));
        }
        // A panic can arrive before attachment. Wake the new worker if so.
        if signal.urgent.load(Ordering::Acquire) {
            let _ = sender.try_send(FlushMessage::Wake);
        }
        Ok(Self {
            sender: Some(sender),
            worker: Some(worker),
            signal: signal.clone(),
            token,
        })
    }

    /// Share a coalescing flag with panic hooks or other nonblocking producers.
    /// Setting it to true requests a drain without taking a lock or sending on a
    /// channel; an idle worker checks it within 50 ms. Stop producers before
    /// finishing the worker so no request arrives after its final drain.
    pub fn with_request_flag(app: &Application, urgent: Arc<AtomicBool>) -> std::io::Result<Self> {
        Self::with_signal(app, &FlushSignal::with_request_flag(urgent))
    }

    /// Obtain a cloneable, nonblocking signal for coalesced flush requests.
    pub fn signal(&self) -> FlushSignal {
        self.signal.clone()
    }

    fn detach(&self) {
        let mut slot = self
            .signal
            .wake
            .write()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        if slot
            .as_ref()
            .is_some_and(|(token, _)| Arc::ptr_eq(token, &self.token))
        {
            *slot = None;
        }
    }

    /// Enqueue or coalesce a request without blocking the caller.
    pub fn request(&self) {
        let _ = self.try_request();
    }

    /// Enqueue without waiting, reporting whether the request was queued,
    /// coalesced with a pending request, or could not reach the worker.
    pub fn try_request(&self) -> FlushRequest {
        let Some(sender) = &self.sender else {
            return FlushRequest::Stopped;
        };
        match sender.try_send(FlushMessage::Direct) {
            Ok(()) => FlushRequest::Queued,
            Err(TrySendError::Full(_)) => {
                // The queued message can be a stale wake. A flag ensures this
                // explicit request is not lost even if that wake is consumed.
                self.signal.request();
                FlushRequest::Coalesced
            }
            Err(TrySendError::Disconnected(_)) => FlushRequest::Stopped,
        }
    }

    /// Close the queue and wait for queued flushes on the calling thread.
    pub fn finish(mut self) -> OTelSdkResult {
        self.detach();
        drop(self.sender.take());
        self.worker
            .take()
            .expect("worker exists until finish")
            .join()
            .unwrap_or_else(|_| {
                Err(OTelSdkError::InternalFailure(
                    "telemetry flush worker panicked".into(),
                ))
            })
    }

    /// Stop accepting requests and drain on a coordinator thread. The
    /// returned handle supports polling or waiting without blocking producers.
    /// Stop producers before calling this method and wait for completion
    /// before shutting down the providers.
    pub fn begin_finish(self) -> std::io::Result<Flush> {
        self.try_begin_finish()
            .map_err(|failure| failure.into_parts().0)
    }

    /// Start a drain without waiting, returning the worker on spawn failure.
    /// Stop producers first, and finish the drain before provider shutdown.
    pub fn try_begin_finish(self) -> Result<Flush, DrainStartError<Self>> {
        let (report, done) = mpsc::sync_channel(1);
        start_owned(self, "gotel-failure-flush-drain", move |worker| {
            let _ = report.send(worker.finish());
        })?;
        Ok(Flush { done })
    }
}

impl Drop for FlushWorker {
    fn drop(&mut self) {
        // Release the signal's sender so dropping an unfinished worker cannot
        // keep its background receiver alive indefinitely.
        self.detach();
    }
}

/// Install during process startup to request a nonblocking flush for panics on
/// any thread. The previous hook is retained and runs after the notification.
/// Callers should install once and keep the notification valid for the process.
/// The first notifier also receives requests after operation spans end during
/// unwinding, even if the hook is subsequently installed again.
pub fn install_panic_flush_hook(notify: fn()) {
    let _ = PANIC_NOTIFICATION.set(notify);
    let previous = std::panic::take_hook();
    std::panic::set_hook(Box::new(move |info| {
        if may_notify_after_panic() {
            notify();
        }
        previous(info);
    }));
}

fn wait_for(done: &Receiver<OTelSdkResult>, timeout: Duration) -> OTelSdkResult {
    match done.recv_timeout(timeout) {
        Ok(result) => result,
        Err(RecvTimeoutError::Timeout) => Err(OTelSdkError::Timeout(timeout)),
        Err(RecvTimeoutError::Disconnected) => Err(OTelSdkError::InternalFailure(
            "telemetry worker stopped without a result".into(),
        )),
    }
}

fn poll_for(done: &Receiver<OTelSdkResult>) -> Option<OTelSdkResult> {
    match done.try_recv() {
        Ok(result) => Some(result),
        Err(TryRecvError::Empty) => None,
        Err(TryRecvError::Disconnected) => Some(Err(OTelSdkError::InternalFailure(
            "telemetry worker stopped without a result".into(),
        ))),
    }
}

fn wait_until_done(done: &Receiver<OTelSdkResult>) -> OTelSdkResult {
    done.recv().unwrap_or_else(|_| {
        Err(OTelSdkError::InternalFailure(
            "telemetry worker stopped without a result".into(),
        ))
    })
}

impl Flush {
    pub(crate) fn start(app: Application) -> std::io::Result<Self> {
        let (report, done) = mpsc::sync_channel(1);
        thread::Builder::new()
            .name("gotel-flush".into())
            .spawn(move || {
                let _ = report.send(guarded_delivery("flush coordinator", || app.force_flush()));
            })?;
        Ok(Self { done })
    }

    /// Wait for completion up to the deadline. A timeout can be retried;
    /// a completed result is consumed.
    pub fn wait(&self, timeout: Duration) -> OTelSdkResult {
        wait_for(&self.done, timeout)
    }

    /// Wait until the flush completes. Use this on a shutdown worker when
    /// provider shutdown must not race an in-progress flush.
    pub fn wait_until_finished(&self) -> OTelSdkResult {
        wait_until_done(&self.done)
    }

    /// Return a completed result without waiting, or `None` while flushing.
    /// A completed result is consumed.
    pub fn try_wait(&self) -> Option<OTelSdkResult> {
        poll_for(&self.done)
    }
}

impl Shutdown {
    pub(crate) fn start(app: Application) -> std::io::Result<Self> {
        Self::try_start(app).map_err(|failure| failure.into_parts().0)
    }

    pub(crate) fn try_start(app: Application) -> Result<Self, ShutdownStartError> {
        Self::try_start_with(app, |task| {
            thread::Builder::new()
                .name("gotel-shutdown".into())
                .spawn(task)
                .map(|_| ())
        })
    }

    fn try_start_with(
        app: Application,
        spawn: impl FnOnce(Box<dyn FnOnce() + Send>) -> std::io::Result<()>,
    ) -> Result<Self, ShutdownStartError> {
        let (report, done) = mpsc::sync_channel(1);
        let retained = Arc::new(Mutex::new(Some(app)));
        let worker_slot = Arc::clone(&retained);
        let task = Box::new(move || {
            let app = worker_slot
                .lock()
                .unwrap_or_else(|poisoned| poisoned.into_inner())
                .take()
                .expect("shutdown application is owned by one worker");
            let _ = report.send(guarded_delivery("shutdown coordinator", || app.shutdown()));
        });
        match spawn(task) {
            Ok(()) => Ok(Self { done }),
            Err(error) => {
                let application = retained
                    .lock()
                    .unwrap_or_else(|poisoned| poisoned.into_inner())
                    .take()
                    .expect("failed worker spawn retains its application");
                Err(ShutdownStartError { error, application })
            }
        }
    }

    /// Wait at most the supplied duration. A timeout leaves the drain in progress
    /// and the handle may be used to wait again. A completed result is consumed.
    pub fn wait(&self, timeout: Duration) -> OTelSdkResult {
        wait_for(&self.done, timeout)
    }

    /// Wait until shutdown completes. Call this on a thread allowed to block.
    pub fn wait_until_finished(&self) -> OTelSdkResult {
        wait_until_done(&self.done)
    }

    /// Return a completed result without waiting, or `None` while draining.
    /// A completed result is consumed.
    pub fn try_wait(&self) -> Option<OTelSdkResult> {
        poll_for(&self.done)
    }
}

/// Explicit trace and log batch limits applied to the SDK's nonblocking queues.
#[cfg(feature = "otlp-core")]
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct BatchDelivery {
    /// Maximum queued records before new records are dropped.
    pub queue_records: usize,
    /// Maximum records in each export request.
    pub batch_records: usize,
    /// Maximum periodic wait before a partial batch is exported.
    pub interval: Duration,
}

/// Overrides for the SDK's background trace, log and metric workers.
#[cfg(feature = "otlp-core")]
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct DeliveryConfig {
    /// Overrides for finished spans.
    pub traces: Option<BatchDelivery>,
    /// Overrides for emitted log records.
    pub logs: Option<BatchDelivery>,
    /// Period between metric collections.
    pub metric_interval: Option<Duration>,
    /// Timeout for a single OTLP request.
    pub request_timeout: Option<Duration>,
    /// Fallback for each signal without an explicit timeout or OTEL setting.
    pub default_request_timeout: Option<Duration>,
    /// Maximum encoded bytes per uncompressed OTLP/HTTP protobuf request.
    /// Oversized batches split at record boundaries. A record that cannot fit
    /// by itself is counted and skipped. Compressed requests are rejected,
    /// because their uncompressed size cannot be verified by this limiter.
    pub max_request_bytes: Option<usize>,
}

#[cfg(feature = "otlp-core")]
impl DeliveryConfig {
    /// Apply an application fallback separately to each signal without an
    /// explicit delivery timeout or a signal-specific/global OTEL timeout.
    pub fn with_default_request_timeout(mut self, timeout: Duration) -> Self {
        self.default_request_timeout = Some(timeout);
        self
    }

    fn timeout_for_setting(self, has_otel_timeout: bool) -> Option<Duration> {
        self.request_timeout.or(if has_otel_timeout {
            None
        } else {
            self.default_request_timeout
        })
    }

    pub(crate) fn request_timeout_for(self, signal: crate::otlp_env::Signal) -> Option<Duration> {
        self.timeout_for_setting(signal.has_setting("TIMEOUT"))
    }

    pub(crate) fn validate(self) -> Result<(), crate::InitError> {
        if self.max_request_bytes == Some(0) {
            return Err("OpenTelemetry request byte limit must be positive".into());
        }
        for (signal, settings) in [("trace", self.traces), ("log", self.logs)] {
            if let Some(batch) = settings {
                if batch.batch_records == 0
                    || batch.batch_records > batch.queue_records
                    || batch.interval.is_zero()
                {
                    return Err(format!("invalid OpenTelemetry {signal} batch limits").into());
                }
            }
        }
        for (name, timeout) in [
            ("metric interval", self.metric_interval),
            ("request timeout", self.request_timeout),
            ("default request timeout", self.default_request_timeout),
        ] {
            if timeout.is_some_and(|value| value.is_zero()) {
                return Err(format!("OpenTelemetry {name} must be positive").into());
            }
        }
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    #[test]
    fn panic_notification_is_suppressed_during_delivery() {
        use super::*;
        assert!(may_notify_after_panic());
        guarded_delivery("fixture", || {
            assert!(!may_notify_after_panic());
            Ok(())
        })
        .unwrap();
        assert!(may_notify_after_panic());
    }

    #[test]
    fn failed_signal_worker_spawn_runs_fallback_on_control_thread() {
        use super::*;
        let control = thread::current().id();
        let result = join_or_deliver(
            Err(std::io::Error::other("thread creation fixture")),
            "fixture flush",
            || {
                assert_eq!(thread::current().id(), control);
                Ok(())
            },
        );
        assert!(result.is_ok());
        let error = join_or_deliver(
            Err(std::io::Error::other("thread creation fixture")),
            "fixture flush",
            || panic!("fixture exporter"),
        );
        assert!(matches!(error, Err(OTelSdkError::InternalFailure(_))));
    }

    #[test]
    fn started_signal_worker_does_not_run_fallback() {
        use super::*;
        thread::scope(|scope| {
            let worker = thread::Builder::new().spawn_scoped(scope, || Ok(()));
            assert!(join_or_deliver(worker, "fixture", || panic!("unexpected fallback")).is_ok());
        });
    }

    #[cfg(feature = "otlp-core")]
    #[test]
    fn default_request_timeout_is_resolved_per_signal() {
        use super::DeliveryConfig;
        use std::time::Duration;
        let fallback = Duration::from_secs(2);
        let explicit = Duration::from_secs(7);
        let config = DeliveryConfig::default().with_default_request_timeout(fallback);
        assert_eq!(config.timeout_for_setting(false), Some(fallback));
        assert_eq!(config.timeout_for_setting(true), None);
        let configured = DeliveryConfig {
            request_timeout: Some(explicit),
            ..config
        };
        assert_eq!(configured.timeout_for_setting(false), Some(explicit));
        assert_eq!(configured.timeout_for_setting(true), Some(explicit));
        assert!(DeliveryConfig::default()
            .with_default_request_timeout(Duration::ZERO)
            .validate()
            .is_err());
    }

    use super::*;
    use opentelemetry_sdk::{
        logs::{LogProcessor, SdkLogRecord, SdkLoggerProvider},
        metrics::SdkMeterProvider,
        trace::{SdkTracerProvider, SpanData, SpanProcessor},
    };
    use std::sync::Mutex;

    #[test]
    fn failed_shutdown_spawn_returns_application_for_retry() {
        let app = Application::with_providers(
            "recoverable-shutdown",
            SdkTracerProvider::builder().build(),
            SdkMeterProvider::default(),
            SdkLoggerProvider::builder().build(),
        )
        .unwrap();
        let failure = match Shutdown::try_start_with(app, |task| {
            drop(task);
            Err(std::io::Error::other("thread creation fixture"))
        }) {
            Ok(_) => panic!("failed spawn unexpectedly started"),
            Err(failure) => failure,
        };
        let (error, app) = failure.into_parts();
        assert_eq!(error.kind(), std::io::ErrorKind::Other);
        app.try_begin_shutdown()
            .unwrap()
            .wait(Duration::from_secs(1))
            .unwrap();
    }

    #[test]
    fn failed_flush_drain_spawn_returns_worker_for_retry() {
        let app = Application::with_providers(
            "recoverable-flush",
            SdkTracerProvider::builder().build(),
            SdkMeterProvider::default(),
            SdkLoggerProvider::builder().build(),
        )
        .unwrap();
        let worker = FlushWorker::new(&app).unwrap();
        worker.request();
        let failure = match start_owned_with(
            worker,
            |worker| {
                let _ = worker.finish();
            },
            |task| {
                drop(task);
                Err(std::io::Error::other("thread creation fixture"))
            },
        ) {
            Ok(()) => panic!("failed spawn unexpectedly started"),
            Err(failure) => failure,
        };
        let (_, worker) = failure.into_parts();
        worker
            .try_begin_finish()
            .unwrap()
            .wait(Duration::from_secs(1))
            .unwrap();
        app.shutdown().unwrap();
    }

    #[test]
    fn failed_metric_drain_spawn_returns_worker_with_accepted_data() {
        use opentelemetry::{metrics::MeterProvider, trace::SpanKind};
        let app = Application::with_providers(
            "recoverable-metrics",
            SdkTracerProvider::builder().build(),
            SdkMeterProvider::default(),
            SdkLoggerProvider::builder().build(),
        )
        .unwrap();
        let (metrics, worker) = crate::OperationMetrics::buffered(
            &app.meter_provider().meter("fixture"),
            "count",
            "duration",
            Default::default(),
        )
        .unwrap();
        app.operation(&opentelemetry::Context::new(), "work", SpanKind::Internal)
            .unwrap()
            .with_metrics(&metrics, Vec::new())
            .finish(crate::Outcome::Success, None);
        let failure = match start_owned_with(
            worker,
            |worker| {
                let _ = worker.finish();
            },
            |task| {
                drop(task);
                Err(std::io::Error::other("thread creation fixture"))
            },
        ) {
            Ok(()) => panic!("failed spawn unexpectedly started"),
            Err(failure) => failure,
        };
        let (_, worker) = failure.into_parts();
        let stats = worker
            .try_begin_finish()
            .unwrap()
            .wait(Duration::from_secs(1))
            .unwrap();
        assert_eq!(stats.accepted, 1);
        assert_eq!(stats.dropped, 0);
        app.shutdown().unwrap();
    }

    #[test]
    fn flush_worker_continues_after_exporter_panic() {
        let (send, receive) = mpsc::sync_channel(1);
        let (processed, seen) = mpsc::channel();
        let worker = thread::spawn(move || {
            let mut attempts = 0;
            run_flush_worker(receive, &AtomicBool::new(false), || {
                attempts += 1;
                processed.send(attempts).unwrap();
                if attempts == 1 {
                    panic!("exporter fixture");
                }
                Ok(())
            })
        });
        send.send(FlushMessage::Direct).unwrap();
        assert_eq!(seen.recv_timeout(Duration::from_secs(1)).unwrap(), 1);
        send.send(FlushMessage::Direct).unwrap();
        assert_eq!(seen.recv_timeout(Duration::from_secs(1)).unwrap(), 2);
        drop(send);
        assert!(worker.join().unwrap().is_err());
    }

    #[test]
    fn stale_wake_does_not_flush_and_coalesced_direct_is_preserved() {
        let (sender, receiver) = mpsc::sync_channel(1);
        sender.try_send(FlushMessage::Wake).unwrap();
        drop(sender);
        let mut calls = 0;
        run_flush_worker(receiver, &AtomicBool::new(false), || {
            calls += 1;
            Ok(())
        })
        .unwrap();
        assert_eq!(calls, 0);

        let (sender, receiver) = mpsc::sync_channel(1);
        sender.try_send(FlushMessage::Wake).unwrap();
        let signal = FlushSignal::default();
        let urgent = Arc::clone(&signal.urgent);
        let worker = FlushWorker {
            sender: Some(sender),
            worker: None,
            signal,
            token: Arc::new(()),
        };
        assert_eq!(worker.try_request(), FlushRequest::Coalesced);
        drop(worker);
        run_flush_worker(receiver, &urgent, || {
            calls += 1;
            Ok(())
        })
        .unwrap();
        assert_eq!(calls, 1);
    }

    #[test]
    fn pending_flag_is_drained_after_channel_closes() {
        let (sender, receiver) = mpsc::sync_channel(1);
        drop(sender);
        let flag = AtomicBool::new(true);
        let mut calls = 0;
        run_flush_worker(receiver, &flag, || {
            calls += 1;
            Ok(())
        })
        .unwrap();
        assert_eq!(calls, 1);
        assert!(!flag.load(Ordering::Acquire));
    }

    #[test]
    fn pending_flag_wakes_an_idle_worker_without_channel_notification() {
        let (sender, receiver) = mpsc::sync_channel(1);
        let flag = Arc::new(AtomicBool::new(false));
        let worker_flag = Arc::clone(&flag);
        let (flushed, observed) = mpsc::channel();
        let worker = thread::spawn(move || {
            run_flush_worker(receiver, &worker_flag, || {
                flushed.send(()).unwrap();
                Ok(())
            })
        });
        flag.store(true, Ordering::Release);
        observed.recv_timeout(Duration::from_secs(1)).unwrap();
        drop(sender);
        worker.join().unwrap().unwrap();
        assert!(observed.try_recv().is_err());
    }

    #[test]
    fn pending_failure_signal_is_drained_after_an_in_flight_flush() {
        let (sender, receiver) = mpsc::sync_channel(1);
        let pending = Arc::new(AtomicBool::new(false));
        let worker_pending = Arc::clone(&pending);
        let (started, observed) = mpsc::channel();
        let (resume, resumed) = mpsc::channel();
        let worker = thread::spawn(move || {
            let mut calls = 0;
            run_flush_worker(receiver, &worker_pending, || {
                calls += 1;
                started.send(calls).unwrap();
                if calls == 1 {
                    resumed.recv().unwrap();
                }
                Ok(())
            })
        });
        sender.send(FlushMessage::Direct).unwrap();
        assert_eq!(observed.recv_timeout(Duration::from_secs(1)).unwrap(), 1);
        pending.store(true, Ordering::Release);
        drop(sender);
        resume.send(()).unwrap();
        worker.join().unwrap().unwrap();
        assert_eq!(observed.try_recv().unwrap(), 2);
        assert!(observed.try_recv().is_err());
        assert!(!pending.load(Ordering::Acquire));
    }

    #[derive(Debug)]
    struct PanicDelivery;

    impl SpanProcessor for PanicDelivery {
        fn on_start(&self, _: &mut opentelemetry_sdk::trace::Span, _: &opentelemetry::Context) {}
        fn on_end(&self, _: SpanData) {}
        fn force_flush(&self) -> OTelSdkResult {
            panic!("test flush panic")
        }
        fn shutdown_with_timeout(&self, _: Duration) -> OTelSdkResult {
            panic!("test shutdown panic")
        }
    }

    #[test]
    fn panic_hook_notifies_and_chains_previous_hook() {
        use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
        static NOTIFIED: AtomicBool = AtomicBool::new(false);
        static CHAINED: AtomicBool = AtomicBool::new(false);
        static REQUESTS: AtomicUsize = AtomicUsize::new(0);
        if std::env::var_os("TEST_TELEMETRY_HOOK_CHILD").is_some() {
            std::panic::set_hook(Box::new(|_| {
                CHAINED.store(true, Ordering::Release);
            }));
            install_panic_flush_hook(|| {
                NOTIFIED.store(true, Ordering::Release);
                REQUESTS.fetch_add(1, Ordering::AcqRel);
            });
            assert!(guarded_delivery("flush", || panic!("exporter fixture")).is_err());
            assert!(!NOTIFIED.load(Ordering::Acquire));
            assert!(CHAINED.swap(false, Ordering::AcqRel));
            assert!(guarded_delivery("flush", || Ok(())).is_ok());
            let tracer = SdkTracerProvider::builder()
                .with_span_processor(PanicDelivery)
                .build();
            let app = Application::with_providers(
                "panic-delivery-test",
                tracer,
                SdkMeterProvider::default(),
                SdkLoggerProvider::builder().build(),
            )
            .unwrap();
            assert!(app.force_flush().is_err());
            assert!(!NOTIFIED.load(Ordering::Acquire));
            assert!(CHAINED.swap(false, Ordering::AcqRel));
            assert!(app.begin_flush().unwrap().wait_until_finished().is_err());
            assert!(!NOTIFIED.load(Ordering::Acquire));
            assert!(CHAINED.swap(false, Ordering::AcqRel));
            assert!(app.begin_shutdown().unwrap().wait_until_finished().is_err());
            assert!(!NOTIFIED.load(Ordering::Acquire));
            assert!(CHAINED.swap(false, Ordering::AcqRel));
            assert!(std::thread::spawn(|| panic!("fixture")).join().is_err());
            assert!(NOTIFIED.load(Ordering::Acquire));
            assert!(CHAINED.load(Ordering::Acquire));
            REQUESTS.store(0, Ordering::Release);
            let app = Application::with_providers(
                "unwind-test",
                SdkTracerProvider::builder().build(),
                SdkMeterProvider::default(),
                SdkLoggerProvider::builder().build(),
            )
            .unwrap();
            let operation = app
                .operation(
                    &opentelemetry::Context::new(),
                    "work",
                    opentelemetry::trace::SpanKind::Internal,
                )
                .unwrap();
            assert!(std::thread::spawn(move || {
                let _operation = operation;
                panic!("operation fixture")
            })
            .join()
            .is_err());
            assert_eq!(REQUESTS.load(Ordering::Acquire), 2);
            return;
        }
        let output = std::process::Command::new(std::env::current_exe().unwrap())
            .args([
                "--exact",
                "delivery::tests::panic_hook_notifies_and_chains_previous_hook",
            ])
            .env("TEST_TELEMETRY_HOOK_CHILD", "1")
            .output()
            .unwrap();
        assert!(
            output.status.success() && String::from_utf8_lossy(&output.stdout).contains("1 passed")
        );
    }

    #[test]
    fn shutdown_poll_is_nonblocking_and_reports_completion() {
        let (send, done) = mpsc::sync_channel(1);
        let shutdown = Shutdown { done };
        assert!(shutdown.try_wait().is_none());
        send.send(Ok(())).unwrap();
        assert!(matches!(shutdown.try_wait(), Some(Ok(()))));
    }

    #[test]
    fn shutdown_poll_reports_disconnected_worker() {
        let (send, done) = mpsc::sync_channel(1);
        let shutdown = Shutdown { done };
        drop(send);
        assert!(matches!(
            shutdown.try_wait(),
            Some(Err(OTelSdkError::InternalFailure(_)))
        ));
    }

    #[test]
    fn flush_wait_until_finished_reports_completion_and_disconnection() {
        let (send, done) = mpsc::sync_channel(1);
        let flush = Flush { done };
        send.send(Ok(())).unwrap();
        assert!(flush.wait_until_finished().is_ok());

        let (send, done) = mpsc::sync_channel(1);
        drop(send);
        assert!(matches!(
            (Flush { done }).wait_until_finished(),
            Err(OTelSdkError::InternalFailure(_))
        ));
    }

    #[test]
    fn shutdown_wait_until_finished_reports_worker_failure() {
        let (send, done) = mpsc::sync_channel(1);
        drop(send);
        assert!(matches!(
            (Shutdown { done }).wait_until_finished(),
            Err(OTelSdkError::InternalFailure(_))
        ));
    }

    #[derive(Debug)]
    struct PausedFlush {
        started: mpsc::Sender<()>,
        resume: Mutex<Receiver<()>>,
    }

    impl SpanProcessor for PausedFlush {
        fn on_start(&self, _: &mut opentelemetry_sdk::trace::Span, _: &opentelemetry::Context) {}
        fn on_end(&self, _: SpanData) {}
        fn force_flush(&self) -> OTelSdkResult {
            self.started.send(()).unwrap();
            self.resume
                .lock()
                .unwrap()
                .recv_timeout(Duration::from_secs(2))
                .map_err(|_| OTelSdkError::Timeout(Duration::from_secs(2)))
        }
        fn shutdown_with_timeout(&self, _: Duration) -> OTelSdkResult {
            Ok(())
        }
    }

    #[derive(Debug)]
    struct ObserveFlush(mpsc::Sender<()>);

    impl LogProcessor for ObserveFlush {
        fn emit(&self, _: &mut SdkLogRecord, _: &opentelemetry::InstrumentationScope) {}
        fn force_flush(&self) -> OTelSdkResult {
            self.0.send(()).unwrap();
            Ok(())
        }
    }

    #[test]
    fn flush_request_reports_queue_and_disconnection_without_waiting() {
        let (sender, receiver) = mpsc::sync_channel(1);
        let worker = FlushWorker {
            sender: Some(sender),
            worker: None,
            signal: FlushSignal::default(),
            token: Arc::new(()),
        };
        assert_eq!(worker.try_request(), FlushRequest::Queued);
        assert_eq!(worker.try_request(), FlushRequest::Coalesced);
        assert_eq!(receiver.try_recv(), Ok(FlushMessage::Direct));
        drop(receiver);
        assert_eq!(worker.try_request(), FlushRequest::Stopped);
    }

    #[test]
    fn cloned_flush_signals_coalesce_without_a_channel() {
        let first = FlushSignal::default();
        let urgent = Arc::clone(&first.urgent);
        let second = first.clone();
        assert!(first.request());
        assert!(!second.request());
        assert!(urgent.swap(false, Ordering::AcqRel));
        assert!(second.request());
    }

    #[test]
    fn flush_signal_preserves_an_external_pending_flag() {
        let pending = Arc::new(AtomicBool::new(true));
        let signal = FlushSignal::with_request_flag(Arc::clone(&pending));
        assert!(!signal.request());
        assert!(pending.swap(false, Ordering::AcqRel));
        assert!(signal.request());
        assert!(pending.load(Ordering::Acquire));
    }

    #[test]
    fn flush_signal_wakes_attached_worker_without_waiting_for_poll() {
        let signal = FlushSignal::default();
        let (sender, receiver) = mpsc::sync_channel(1);
        let token = Arc::new(());
        *signal.wake.write().unwrap() = Some((token, sender));
        assert!(signal.request());
        assert_eq!(receiver.try_recv(), Ok(FlushMessage::Wake));
        assert!(!signal.request());
        assert!(receiver.try_recv().is_err());
    }

    #[test]
    fn flush_signal_never_waits_for_busy_attachment() {
        let signal = FlushSignal::default();
        let guard = signal.wake.write().unwrap();
        assert!(signal.request());
        assert!(signal.urgent.load(Ordering::Acquire));
        drop(guard);
    }

    #[test]
    fn old_worker_cannot_detach_a_replacement_signal() {
        let signal = FlushSignal::default();
        let (old_sender, _old_receiver) = mpsc::sync_channel(1);
        let old = FlushWorker {
            sender: Some(old_sender),
            worker: None,
            signal: signal.clone(),
            token: Arc::new(()),
        };
        let (sender, receiver) = mpsc::sync_channel(1);
        *signal.wake.write().unwrap() = Some((Arc::new(()), sender));
        drop(old);
        assert!(signal.request());
        assert_eq!(receiver.try_recv(), Ok(FlushMessage::Wake));
    }

    #[test]
    fn concurrent_flush_signals_share_one_pending_request() {
        let signal = FlushSignal {
            urgent: Arc::new(AtomicBool::new(false)),
            ..FlushSignal::default()
        };
        let first = Arc::new(std::sync::atomic::AtomicUsize::new(0));
        std::thread::scope(|scope| {
            for _ in 0..8 {
                let signal = signal.clone();
                let first = Arc::clone(&first);
                scope.spawn(move || {
                    if signal.request() {
                        first.fetch_add(1, Ordering::Relaxed);
                    }
                });
            }
        });
        assert_eq!(first.load(Ordering::Relaxed), 1);
        assert!(signal.urgent.load(Ordering::Acquire));
    }

    #[test]
    fn flush_signal_can_be_reattached_to_a_replacement_worker() {
        let (sent, observed) = mpsc::channel();
        let logger = SdkLoggerProvider::builder()
            .with_log_processor(ObserveFlush(sent))
            .build();
        let app = Application::with_providers(
            "signal-restart",
            SdkTracerProvider::builder().build(),
            SdkMeterProvider::default(),
            logger,
        )
        .unwrap();
        let signal = FlushSignal::default();
        for _ in 0..2 {
            let worker = FlushWorker::with_signal(&app, &signal).unwrap();
            assert!(signal.request());
            worker.finish().unwrap();
            assert!(observed.try_recv().is_ok());
        }
        assert!(observed.try_recv().is_err());
    }

    #[test]
    fn flush_signal_rejects_simultaneous_workers() {
        let app = Application::with_providers(
            "signal-exclusive",
            SdkTracerProvider::builder().build(),
            SdkMeterProvider::default(),
            SdkLoggerProvider::builder().build(),
        )
        .unwrap();
        let signal = FlushSignal::default();
        let worker = FlushWorker::with_signal(&app, &signal).unwrap();
        let error = match FlushWorker::with_signal(&app, &signal) {
            Ok(_) => panic!("second worker accepted"),
            Err(error) => error,
        };
        assert_eq!(error.kind(), std::io::ErrorKind::AlreadyExists);
        worker.finish().unwrap();
        FlushWorker::with_signal(&app, &signal)
            .unwrap()
            .finish()
            .unwrap();
    }

    #[test]
    fn flush_attachment_releases_on_setup_unwind() {
        let signal = FlushSignal::default();
        assert!(!signal.attached.swap(true, Ordering::AcqRel));
        let result = std::panic::catch_unwind({
            let attached = Arc::clone(&signal.attached);
            move || {
                let _attachment = FlushAttachment(attached);
                panic!("setup fixture");
            }
        });
        assert!(result.is_err());
        assert!(!signal.attached.load(Ordering::Acquire));
    }

    #[test]
    fn flush_signal_stays_attached_until_drain_finishes() {
        let (started, started_rx) = mpsc::channel();
        let (resume, resume_rx) = mpsc::channel();
        let app = Application::with_providers(
            "signal-drain",
            SdkTracerProvider::builder()
                .with_span_processor(PausedFlush {
                    started,
                    resume: Mutex::new(resume_rx),
                })
                .build(),
            SdkMeterProvider::default(),
            SdkLoggerProvider::builder().build(),
        )
        .unwrap();
        let signal = FlushSignal::default();
        let worker = FlushWorker::with_signal(&app, &signal).unwrap();
        worker.request();
        started_rx.recv_timeout(Duration::from_secs(1)).unwrap();
        let drain = worker.begin_finish().unwrap();
        let error = match FlushWorker::with_signal(&app, &signal) {
            Ok(_) => panic!("replacement accepted during drain"),
            Err(error) => error,
        };
        assert_eq!(error.kind(), std::io::ErrorKind::AlreadyExists);
        resume.send(()).unwrap();
        drain.wait(Duration::from_secs(1)).unwrap();
        // The replacement need not flush to prove the attachment was released.
        FlushWorker::with_signal(&app, &signal)
            .unwrap()
            .finish()
            .unwrap();
    }

    #[test]
    fn failure_flush_worker_coalesces_concurrent_requests_and_drains() {
        let (started, started_rx) = mpsc::channel();
        let (resume, resume_rx) = mpsc::channel();
        let tracer = SdkTracerProvider::builder()
            .with_span_processor(PausedFlush {
                started,
                resume: Mutex::new(resume_rx),
            })
            .build();
        let app = Application::with_providers(
            "worker-test",
            tracer,
            SdkMeterProvider::default(),
            SdkLoggerProvider::builder().build(),
        )
        .unwrap();
        let worker = FlushWorker::new(&app).unwrap();
        worker.request();
        started_rx.recv_timeout(Duration::from_secs(1)).unwrap();
        thread::scope(|scope| {
            for _ in 0..8 {
                scope.spawn(|| worker.request());
            }
        });
        resume.send(()).unwrap();
        resume.send(()).unwrap();
        worker.finish().unwrap();
        assert_eq!(started_rx.try_iter().count(), 1);
    }

    #[test]
    fn failure_flush_worker_can_drain_asynchronously() {
        let (started, started_rx) = mpsc::channel();
        let (resume, resume_rx) = mpsc::channel();
        let tracer = SdkTracerProvider::builder()
            .with_span_processor(PausedFlush {
                started,
                resume: Mutex::new(resume_rx),
            })
            .build();
        let app = Application::with_providers(
            "worker-test",
            tracer,
            SdkMeterProvider::default(),
            SdkLoggerProvider::builder().build(),
        )
        .unwrap();
        let worker = FlushWorker::new(&app).unwrap();
        worker.request();
        started_rx.recv_timeout(Duration::from_secs(1)).unwrap();
        let drain = worker.begin_finish().unwrap();
        assert!(drain.try_wait().is_none());
        assert!(matches!(
            drain.wait(Duration::ZERO),
            Err(OTelSdkError::Timeout(_))
        ));
        resume.send(()).unwrap();
        drain.wait(Duration::from_secs(1)).unwrap();
    }

    #[derive(Debug)]
    struct FailingFlush;

    impl SpanProcessor for FailingFlush {
        fn on_start(&self, _: &mut opentelemetry_sdk::trace::Span, _: &opentelemetry::Context) {}
        fn on_end(&self, _: SpanData) {}
        fn force_flush(&self) -> OTelSdkResult {
            Err(OTelSdkError::InternalFailure(
                "fixture flush failure".into(),
            ))
        }
        fn shutdown_with_timeout(&self, _: Duration) -> OTelSdkResult {
            Ok(())
        }
    }

    #[test]
    fn failure_flush_worker_reports_failed_drain_at_finish() {
        let tracer = SdkTracerProvider::builder()
            .with_span_processor(FailingFlush)
            .build();
        let app = Application::with_providers(
            "failure-test",
            tracer,
            SdkMeterProvider::default(),
            SdkLoggerProvider::builder().build(),
        )
        .unwrap();
        let worker = FlushWorker::new(&app).unwrap();
        worker.request();
        assert!(worker.finish().is_err());
    }

    #[test]
    fn slow_trace_flush_does_not_delay_log_flush() {
        let (started, started_rx) = mpsc::channel();
        let (resume, resume_rx) = mpsc::channel();
        let (logs, logs_rx) = mpsc::channel();
        let tracer = SdkTracerProvider::builder()
            .with_span_processor(PausedFlush {
                started,
                resume: Mutex::new(resume_rx),
            })
            .build();
        let logger = SdkLoggerProvider::builder()
            .with_log_processor(ObserveFlush(logs))
            .build();
        let app =
            Application::with_providers("flush-test", tracer, SdkMeterProvider::default(), logger)
                .unwrap();
        let worker = app.begin_flush().unwrap();
        started_rx.recv_timeout(Duration::from_secs(1)).unwrap();
        let log_result = logs_rx.recv_timeout(Duration::from_secs(1));
        assert!(worker.try_wait().is_none());
        assert!(matches!(
            worker.wait(Duration::ZERO),
            Err(OTelSdkError::Timeout(_))
        ));
        resume.send(()).unwrap();
        log_result.unwrap();
        worker.wait(Duration::from_secs(1)).unwrap();
    }

    #[derive(Debug)]
    struct PanicShutdown;

    impl SpanProcessor for PanicShutdown {
        fn on_start(&self, _: &mut opentelemetry_sdk::trace::Span, _: &opentelemetry::Context) {}
        fn on_end(&self, _: SpanData) {}
        fn force_flush(&self) -> OTelSdkResult {
            Ok(())
        }
        fn shutdown_with_timeout(&self, _: Duration) -> OTelSdkResult {
            panic!("test shutdown panic")
        }
    }

    #[derive(Debug)]
    struct ReportShutdown(mpsc::Sender<()>);

    impl LogProcessor for ReportShutdown {
        fn emit(&self, _: &mut SdkLogRecord, _: &opentelemetry::InstrumentationScope) {}
        fn force_flush(&self) -> OTelSdkResult {
            Ok(())
        }
        fn shutdown_with_timeout(&self, _: Duration) -> OTelSdkResult {
            let _ = self.0.send(());
            Ok(())
        }
    }

    #[test]
    fn shutdown_reports_panicking_provider_and_drains_others() {
        let (logs, logs_rx) = mpsc::channel();
        let tracer = SdkTracerProvider::builder()
            .with_span_processor(PanicShutdown)
            .build();
        let logger = SdkLoggerProvider::builder()
            .with_log_processor(ReportShutdown(logs))
            .build();
        let app = Application::with_providers(
            "shutdown-panic",
            tracer,
            SdkMeterProvider::default(),
            logger,
        )
        .unwrap();
        let pending = app.begin_shutdown().unwrap();
        assert!(pending.wait(Duration::from_secs(2)).is_err());
        logs_rx.recv_timeout(Duration::from_secs(1)).unwrap();
    }

    #[derive(Debug)]
    struct PausedShutdown {
        started: mpsc::Sender<()>,
        resume: Mutex<Receiver<()>>,
        finished: mpsc::Sender<()>,
    }

    impl SpanProcessor for PausedShutdown {
        fn on_start(&self, _: &mut opentelemetry_sdk::trace::Span, _: &opentelemetry::Context) {}

        fn on_end(&self, _: SpanData) {}

        fn force_flush(&self) -> OTelSdkResult {
            Ok(())
        }

        fn shutdown_with_timeout(&self, timeout: Duration) -> OTelSdkResult {
            self.started.send(()).unwrap();
            self.resume
                .lock()
                .unwrap()
                .recv_timeout(timeout)
                .map_err(|_| OTelSdkError::Timeout(timeout))?;
            self.finished.send(()).unwrap();
            Ok(())
        }
    }

    #[test]
    fn deadline_does_not_cancel_an_in_progress_drain() {
        let (started, started_rx) = mpsc::channel();
        let (resume, resume_rx) = mpsc::channel();
        let (finished, finished_rx) = mpsc::channel();
        let tracer = SdkTracerProvider::builder()
            .with_span_processor(PausedShutdown {
                started,
                resume: Mutex::new(resume_rx),
                finished,
            })
            .build();
        let app = Application::with_providers(
            "shutdown-test",
            tracer,
            SdkMeterProvider::default(),
            SdkLoggerProvider::builder().build(),
        )
        .unwrap();

        let draining = app.begin_shutdown().unwrap();
        started_rx.recv_timeout(Duration::from_secs(3)).unwrap();
        assert!(matches!(
            draining.wait(Duration::ZERO),
            Err(OTelSdkError::Timeout(duration)) if duration.is_zero()
        ));
        resume.send(()).unwrap();
        finished_rx.recv_timeout(Duration::from_secs(3)).unwrap();
        draining.wait(Duration::from_secs(3)).unwrap();
    }

    #[derive(Debug)]
    struct StalledExporter {
        started: mpsc::Sender<()>,
        resume: Mutex<Option<Receiver<()>>>,
    }

    impl opentelemetry_sdk::trace::SpanExporter for StalledExporter {
        async fn export(&self, _: Vec<SpanData>) -> OTelSdkResult {
            let resume = self.resume.lock().unwrap().take();
            if let Some(resume) = resume {
                self.started.send(()).unwrap();
                resume
                    .recv_timeout(Duration::from_secs(5))
                    .map_err(|_| OTelSdkError::Timeout(Duration::from_secs(5)))?;
            }
            Ok(())
        }
    }

    #[derive(Debug)]
    struct StalledLogExporter {
        started: mpsc::Sender<()>,
        resume: Mutex<Option<Receiver<()>>>,
        exported: Arc<std::sync::atomic::AtomicUsize>,
    }

    impl opentelemetry_sdk::logs::LogExporter for StalledLogExporter {
        async fn export(&self, batch: opentelemetry_sdk::logs::LogBatch<'_>) -> OTelSdkResult {
            self.exported
                .fetch_add(batch.iter().count(), Ordering::Relaxed);
            let resume = self.resume.lock().unwrap().take();
            if let Some(resume) = resume {
                self.started.send(()).unwrap();
                resume
                    .recv_timeout(Duration::from_secs(5))
                    .map_err(|_| OTelSdkError::Timeout(Duration::from_secs(5)))?;
            }
            Ok(())
        }
    }

    #[test]
    fn a_saturated_log_queue_does_not_wait_for_export() {
        use opentelemetry::logs::{Logger, LoggerProvider};
        use opentelemetry_sdk::logs::{BatchConfigBuilder, BatchLogProcessor};
        let (started, started_rx) = mpsc::channel();
        let (resume, resume_rx) = mpsc::channel();
        let exported = Arc::new(std::sync::atomic::AtomicUsize::new(0));
        let processor = BatchLogProcessor::builder(StalledLogExporter {
            started,
            resume: Mutex::new(Some(resume_rx)),
            exported: Arc::clone(&exported),
        })
        .with_batch_config(
            BatchConfigBuilder::default()
                .with_max_queue_size(2)
                .with_max_export_batch_size(1)
                .with_scheduled_delay(Duration::from_secs(60))
                .build(),
        )
        .build();
        let app = Application::with_providers(
            "log-saturation-test",
            SdkTracerProvider::builder().build(),
            SdkMeterProvider::default(),
            SdkLoggerProvider::builder()
                .with_log_processor(processor)
                .build(),
        )
        .unwrap();
        let logger = app.logger_provider().logger("test");
        logger.emit(logger.create_log_record());
        started_rx.recv_timeout(Duration::from_secs(1)).unwrap();
        let (produced, produced_rx) = mpsc::channel();
        let producers: Vec<_> = (0..4)
            .map(|_| {
                let logger = logger.clone();
                let produced = produced.clone();
                thread::spawn(move || {
                    for _ in 0..64 {
                        logger.emit(logger.create_log_record());
                    }
                    produced.send(()).unwrap();
                })
            })
            .collect();
        let deadline = std::time::Instant::now() + Duration::from_secs(1);
        let completed = (0..4).all(|_| {
            produced_rx
                .recv_timeout(deadline.saturating_duration_since(std::time::Instant::now()))
                .is_ok()
        });
        resume.send(()).unwrap();
        for producer in producers {
            producer.join().unwrap();
        }
        app.begin_shutdown()
            .unwrap()
            .wait(Duration::from_secs(2))
            .unwrap();
        assert!(completed, "log producers waited for the stalled exporter");
        let count = exported.load(Ordering::Relaxed);
        assert!(
            count > 0 && count < 257,
            "unexpected exported log count: {count}"
        );
    }

    #[test]
    fn a_saturated_export_queue_does_not_block_producers() {
        use opentelemetry::{
            trace::{Span, Tracer, TracerProvider},
            Context,
        };
        use opentelemetry_sdk::trace::{BatchConfigBuilder, BatchSpanProcessor};
        let (started, started_rx) = mpsc::channel();
        let (resume, resume_rx) = mpsc::channel();
        let processor = BatchSpanProcessor::builder(StalledExporter {
            started,
            resume: Mutex::new(Some(resume_rx)),
        })
        .with_batch_config(
            BatchConfigBuilder::default()
                .with_max_queue_size(2)
                .with_max_export_batch_size(1)
                .with_scheduled_delay(Duration::from_secs(60))
                .build(),
        )
        .build();
        let app = Application::with_providers(
            "saturation-test",
            SdkTracerProvider::builder()
                .with_span_processor(processor)
                .build(),
            SdkMeterProvider::default(),
            SdkLoggerProvider::builder().build(),
        )
        .unwrap();
        let tracer = app.tracer_provider().tracer("test");
        tracer.start_with_context("started", &Context::new()).end();
        started_rx.recv_timeout(Duration::from_secs(3)).unwrap();

        let (produced, produced_rx) = mpsc::channel();
        let producers: Vec<_> = (0..4)
            .map(|_| {
                let tracer = tracer.clone();
                let produced = produced.clone();
                thread::spawn(move || {
                    for _ in 0..64 {
                        tracer.start_with_context("overflow", &Context::new()).end();
                    }
                    produced.send(()).unwrap();
                })
            })
            .collect();
        let finished_before_export =
            (0..4).all(|_| produced_rx.recv_timeout(Duration::from_secs(3)).is_ok());
        resume.send(()).unwrap();
        for producer in producers {
            producer.join().unwrap();
        }
        app.begin_shutdown()
            .unwrap()
            .wait(Duration::from_secs(5))
            .unwrap();
        assert!(
            finished_before_export,
            "producer waited for the stalled exporter"
        );
    }
}
