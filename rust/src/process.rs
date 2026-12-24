//! Opt-in process telemetry for executables.
//!
//! This registry is independent of OpenTelemetry's global providers. Libraries
//! may continue to own and pass around an `Application` directly.
use std::{
    io,
    sync::{
        atomic::{AtomicBool, Ordering},
        mpsc, Arc, Mutex, OnceLock,
    },
    time::{Duration, SystemTime},
};

use opentelemetry::{
    logs::{LoggerProvider, Severity},
    metrics::{Meter, MeterProvider},
    trace::{Link, SpanKind, Status, TraceContextExt, Tracer, TracerProvider},
    Context, KeyValue,
};

use crate::{
    otlp_env::EndpointDefaults, Application, ApplicationConfig, DeliveryConfig, InitError,
};

mod instrumentation;
pub mod metrics;
pub use instrumentation::{Instrumentation, Operation};

static APPLICATION: OnceLock<Application> = OnceLock::new();
static STARTUP: Mutex<()> = Mutex::new(());
struct WindowExporter {
    sender: mpsc::SyncSender<()>,
    worker: std::thread::JoinHandle<bool>,
    urgent: Arc<AtomicBool>,
}

static WINDOW_EXPORT: Mutex<Option<WindowExporter>> = Mutex::new(None);
// A panic must be recorded even if the registry is being locked by startup or
// shutdown. The worker consumes this independently of the notification queue.
static PANIC_FLUSH_PENDING: AtomicBool = AtomicBool::new(false);
// Completed windows must survive registry contention just like panic drains.
static WINDOW_FLUSH_PENDING: AtomicBool = AtomicBool::new(false);

/// Own the registered providers for the life of a synchronous process entry point.
pub struct Runtime {
    active: bool,
}

/// A process telemetry drain running on its dedicated shutdown thread.
/// A timeout does not cancel the drain; retain this handle to observe it later.
pub struct ProcessShutdown {
    done: mpsc::Receiver<bool>,
}

impl ProcessShutdown {
    /// Wait up to `timeout`. `None` means the same drain is still running;
    /// `Some(false)` includes a failed drain or a panicked coordinator.
    /// A completed result is consumed.
    pub fn wait(&self, timeout: Duration) -> Option<bool> {
        match self.done.recv_timeout(timeout) {
            Ok(result) => Some(result),
            Err(mpsc::RecvTimeoutError::Timeout) => None,
            Err(mpsc::RecvTimeoutError::Disconnected) => Some(false),
        }
    }

    /// Check completion without waiting. A completed result is consumed.
    pub fn try_wait(&self) -> Option<bool> {
        match self.done.try_recv() {
            Ok(result) => Some(result),
            Err(mpsc::TryRecvError::Empty) => None,
            Err(mpsc::TryRecvError::Disconnected) => Some(false),
        }
    }
}

impl Runtime {
    /// Start enabled signals with an explicit OTLP endpoint or exporter selection.
    ///
    /// Call once outside an async runtime. After shutdown this registry cannot be
    /// started again. Use an owned `Application` for independent or repeatable providers.
    pub fn start(config: ApplicationConfig) -> Result<Option<Self>, InitError> {
        Self::start_with_delivery(config, DeliveryConfig::default(), None)
    }

    /// Start with a default OTLP base endpoint for each enabled signal.
    ///
    /// The environment overrides this default, including signal-specific endpoints.
    /// An explicit [ApplicationConfig::endpoint] takes precedence over both.
    pub fn start_with_default_endpoint(
        config: ApplicationConfig,
        default_endpoint: &str,
    ) -> Result<Option<Self>, InitError> {
        Self::start_with_delivery(config, DeliveryConfig::default(), Some(default_endpoint))
    }

    /// Start the process providers with explicit delivery limits and an optional
    /// environment-overridable default endpoint. Without a default, startup is opt-in.
    pub fn start_with_delivery(
        config: ApplicationConfig,
        delivery: DeliveryConfig,
        default_endpoint: Option<&str>,
    ) -> Result<Option<Self>, InitError> {
        Self::start_selected(
            config,
            delivery,
            EndpointDefaults {
                http: default_endpoint,
                grpc: default_endpoint,
                ..EndpointDefaults::default()
            },
        )
    }

    /// Start the process providers with distinct default endpoints for HTTP and gRPC.
    ///
    /// Each signal selects its protocol first. An explicit application endpoint,
    /// a per-signal OTEL endpoint, or a shared OTEL endpoint overrides the
    /// matching default, in that precedence order. A literal loopback HTTP
    /// fallback bypasses environment proxies.
    pub fn start_with_transport_defaults(
        config: ApplicationConfig,
        delivery: DeliveryConfig,
        http_endpoint: &str,
        grpc_endpoint: &str,
    ) -> Result<Option<Self>, InitError> {
        Self::start_selected(
            config,
            delivery,
            EndpointDefaults {
                http: Some(http_endpoint),
                grpc: Some(grpc_endpoint),
                bypass_loopback_proxy: true,
            },
        )
    }

    fn start_selected(
        config: ApplicationConfig,
        delivery: DeliveryConfig,
        defaults: EndpointDefaults<'_>,
    ) -> Result<Option<Self>, InitError> {
        if !crate::otlp_env::any_configured(&config, defaults.any()) {
            return Ok(None);
        }

        let _lock = STARTUP
            .lock()
            .map_err(|_| io::Error::other("process telemetry startup lock poisoned"))?;
        if APPLICATION.get().is_some() {
            return Err(io::Error::other("process telemetry was already started").into());
        }
        let mut mailbox = WINDOW_EXPORT
            .lock()
            .map_err(|_| io::Error::other("metric window worker lock poisoned"))?;
        let app = Application::otlp_selected(config, delivery, !defaults.any(), defaults)?;
        let meter = app.meter_provider().clone();
        let urgent = Arc::new(AtomicBool::new(false));
        let worker_urgent = Arc::clone(&urgent);
        let (sender, receiver) = mpsc::sync_channel(1);
        let worker = std::thread::Builder::new()
            .name("otel-windows".into())
            .spawn(move || {
                run_window_worker(
                    receiver,
                    &worker_urgent,
                    &PANIC_FLUSH_PENDING,
                    &WINDOW_FLUSH_PENDING,
                    || APPLICATION.get().map_or(Ok(()), |app| app.force_flush()),
                    || meter.force_flush(),
                )
            })?;
        APPLICATION
            .set(app)
            .map_err(|_| io::Error::other("process telemetry was already started"))?;
        *mailbox = Some(WindowExporter {
            sender,
            worker,
            urgent,
        });
        // Install only after the exporter and registry are ready. The hook
        // chains the application's previous hook and never waits for export.
        install_process_panic_hook();
        Ok(Some(Self { active: true }))
    }

    /// Flush and shut down the process providers. The timeout bounds the caller's wait.
    pub fn shutdown(mut self, timeout: Duration) -> bool {
        let pending = self.begin_shutdown();
        // This consuming convenience method must not start a second drain in
        // Drop after a failed spawn. Use begin_shutdown for explicit retries.
        self.active = false;
        pending
            .ok()
            .and_then(|pending| pending.wait(timeout))
            .unwrap_or(false)
    }

    /// Start a nonblocking drain and retain a handle for later observation.
    /// If the coordinator cannot be started, the runtime stays active so the
    /// caller can retry. Stop instrumented producers before calling this.
    pub fn begin_shutdown(&mut self) -> io::Result<ProcessShutdown> {
        if !self.active {
            return Err(io::Error::other(
                "process telemetry is already shutting down",
            ));
        }
        let app =
            application().ok_or_else(|| io::Error::other("process telemetry is unavailable"))?;
        let pending = start_drain(
            || {
                WINDOW_EXPORT
                    .lock()
                    .unwrap_or_else(|poisoned| poisoned.into_inner())
                    .take()
            },
            move || app.shutdown().is_ok(),
        )?;
        self.active = false;
        Ok(pending)
    }
}

fn run_window_worker(
    receiver: mpsc::Receiver<()>,
    urgent: &AtomicBool,
    panic_pending: &AtomicBool,
    window_pending: &AtomicBool,
    mut flush_all: impl FnMut() -> opentelemetry_sdk::error::OTelSdkResult,
    mut flush_metrics: impl FnMut() -> opentelemetry_sdk::error::OTelSdkResult,
) -> bool {
    let mut succeeded = true;
    loop {
        // A panic can fail to acquire the registry lock and thus cannot wake
        // the channel. Bound the delay before checking its lock-free flag.
        let notification = match receiver.recv_timeout(Duration::from_millis(50)) {
            Ok(()) => true,
            Err(mpsc::RecvTimeoutError::Timeout) => false,
            Err(mpsc::RecvTimeoutError::Disconnected) => break,
        };
        let requested = urgent.swap(false, Ordering::AcqRel);
        let panicked = panic_pending.swap(false, Ordering::AcqRel);
        let window = window_pending.swap(false, Ordering::AcqRel);
        let result = if requested || panicked {
            crate::delivery::guarded_delivery("urgent window flush", &mut flush_all)
        } else if notification || window {
            // A panicking exporter must not prevent later windows or panic drains.
            crate::delivery::guarded_delivery("metric window flush", &mut flush_metrics)
        } else {
            continue;
        };
        succeeded &= result.is_ok();
    }
    // A panic can race shutdown while the registry lock is held, preventing
    // a wakeup from being queued. Drain that request before exiting anyway.
    let requested = urgent.swap(false, Ordering::AcqRel);
    let panicked = panic_pending.swap(false, Ordering::AcqRel);
    let window = window_pending.swap(false, Ordering::AcqRel);
    if requested || panicked {
        succeeded &=
            crate::delivery::guarded_delivery("final urgent window flush", &mut flush_all).is_ok();
    } else if window {
        succeeded &=
            crate::delivery::guarded_delivery("final metric window flush", &mut flush_metrics)
                .is_ok();
    }
    succeeded
}

impl Drop for Runtime {
    fn drop(&mut self) {
        if self.active {
            let _ = shutdown_providers(Duration::from_secs(3));
        }
    }
}

fn drain_windows(worker: Option<WindowExporter>) -> bool {
    match worker {
        Some(WindowExporter { sender, worker, .. }) => {
            drop(sender);
            worker.join().unwrap_or(false)
        }
        None => true,
    }
}

fn shutdown_providers(timeout: Duration) -> bool {
    let Some(app) = application() else {
        return true;
    };
    drain_with_timeout_by(
        || {
            WINDOW_EXPORT
                .lock()
                .unwrap_or_else(|poisoned| poisoned.into_inner())
                .take()
        },
        timeout,
        move || app.shutdown().is_ok(),
    )
}

#[cfg(test)]
fn drain_with_timeout(
    worker: Option<WindowExporter>,
    timeout: Duration,
    shutdown: impl FnOnce() -> bool + Send + 'static,
) -> bool {
    drain_with_timeout_by(move || worker, timeout, shutdown)
}

fn drain_with_timeout_by(
    take_worker: impl FnOnce() -> Option<WindowExporter> + Send + 'static,
    timeout: Duration,
    shutdown: impl FnOnce() -> bool + Send + 'static,
) -> bool {
    start_drain(take_worker, shutdown)
        .ok()
        .and_then(|pending| pending.wait(timeout))
        .unwrap_or(false)
}

fn start_drain(
    take_worker: impl FnOnce() -> Option<WindowExporter> + Send + 'static,
    shutdown: impl FnOnce() -> bool + Send + 'static,
) -> io::Result<ProcessShutdown> {
    let (sender_result, receiver) = mpsc::channel();
    std::thread::Builder::new()
        .name("otel-shutdown".into())
        .spawn(move || {
            let worker_ok = drain_windows(take_worker());
            let providers_ok = shutdown();
            let _ = sender_result.send(worker_ok && providers_ok);
        })?;
    Ok(ProcessShutdown { done: receiver })
}

/// Access the providers registered by the process runtime.
pub fn application() -> Option<&'static Application> {
    APPLICATION.get()
}

/// Return whether process telemetry providers have been initialized.
pub fn enabled() -> bool {
    application().is_some()
}

/// Report whether a configured or default collector can be used for a short command.
///
/// Explicit application or OTEL endpoints bypass the probe. Only literal loopback
/// defaults are probed; remote or nonliteral defaults are left to the exporter.
/// Long-lived processes should start their providers without probing.
pub fn collector_available(
    config: &ApplicationConfig,
    defaults: &[&str],
    timeout: Duration,
) -> bool {
    use std::net::{IpAddr, SocketAddr, TcpStream};

    if crate::otlp_env::sdk_disabled() {
        return false;
    }
    if config.endpoint.is_some()
        || crate::otlp_env::Signal::ALL
            .iter()
            .any(|signal| signal.has_setting("ENDPOINT"))
    {
        return true;
    }
    defaults.iter().any(|endpoint| {
        let Ok(url) = url::Url::parse(endpoint) else {
            return true;
        };
        let ip = match url.host() {
            Some(url::Host::Ipv4(ip)) => IpAddr::V4(ip),
            Some(url::Host::Ipv6(ip)) => IpAddr::V6(ip),
            _ => return true,
        };
        if !ip.is_loopback() {
            return true;
        }
        url.port_or_known_default().is_some_and(|port| {
            TcpStream::connect_timeout(&SocketAddr::new(ip, port), timeout).is_ok()
        })
    })
}

/// Return a meter for the caller's instrumentation scope.
pub fn meter(scope: &'static str) -> Option<Meter> {
    Some(application()?.meter_provider().meter(scope))
}

/// Request a collection on the background worker after recording a metric window.
/// A pending notification coalesces requests while the collector is busy.
pub fn export_completed_windows() {
    WINDOW_FLUSH_PENDING.store(true, Ordering::Release);
    if let Ok(mailbox) = WINDOW_EXPORT.try_lock() {
        if let Some(worker) = mailbox.as_ref() {
            let _ = worker.sender.try_send(());
        }
    }
}

fn install_process_panic_hook() {
    crate::delivery::install_panic_flush_hook(request_panic_flush);
}

// A panic must never wait for the exporter or a contended registry lock. The
// atomic flag upgrades an already queued metric flush to a full drain.
fn request_panic_flush() {
    PANIC_FLUSH_PENDING.store(true, Ordering::Release);
    if let Ok(mailbox) = WINDOW_EXPORT.try_lock() {
        if let Some(worker) = mailbox.as_ref() {
            mark_urgent(&worker.sender, &worker.urgent);
        }
    }
}

fn mark_urgent(sender: &mpsc::SyncSender<()>, urgent: &AtomicBool) {
    urgent.store(true, Ordering::Release);
    let _ = sender.try_send(());
}

/// A source-named operation with explicit parentage. Dropping an unfinished
/// operation records cancellation, including dropped futures and room attempts.
#[derive(Debug, Default)]
pub struct Span(Option<Context>, Option<&'static str>);

impl Span {
    /// Start an internal span under the current context.
    pub fn start(name: &'static str) -> Self {
        Self::at(
            name,
            SpanKind::Internal,
            &Context::current(),
            SystemTime::now(),
        )
    }

    /// Start a span at a supplied time with explicit parentage and kind.
    pub fn at(name: &'static str, kind: SpanKind, parent: &Context, start: SystemTime) -> Self {
        Self::build(name, kind, parent, start, Vec::new())
    }

    /// Start an internal span with at most ten valid links.
    pub fn linked(name: &'static str, contexts: impl IntoIterator<Item = Context>) -> Self {
        let links = contexts
            .into_iter()
            .filter_map(|context| {
                let reference = context.span();
                let span = reference.span_context();
                span.is_valid()
                    .then(|| Link::new(span.clone(), Vec::new(), 0))
            })
            .take(10)
            .collect();
        Self::build(
            name,
            SpanKind::Internal,
            &Context::current(),
            SystemTime::now(),
            links,
        )
    }

    fn build(
        name: &'static str,
        kind: SpanKind,
        parent: &Context,
        start: SystemTime,
        links: Vec<Link>,
    ) -> Self {
        Self(
            application().map(|app| {
                let tracer = app.tracer_provider().tracer("gotel/process");
                let span = tracer
                    .span_builder(name)
                    .with_kind(kind)
                    .with_start_time(start)
                    .with_links(links)
                    .start_with_context(&tracer, parent);
                parent.with_span(span)
            }),
            Some(name),
        )
    }

    /// Return the span context, or the current context if telemetry is disabled.
    pub fn context(&self) -> Context {
        self.0.clone().unwrap_or_else(Context::current)
    }

    /// Set a source-owned attribute on the span.
    pub fn attribute(&self, key: &'static str, value: impl Into<opentelemetry::Value>) {
        if let Some(context) = &self.0 {
            context.span().set_attribute(KeyValue::new(key, value));
        }
    }

    /// End the span with an application outcome and optionally emit a correlated error log.
    pub fn finish(mut self, outcome: &'static str, error: Option<&'static str>) {
        if let Some(context) = self.0.take() {
            let span = context.span();
            span.set_attribute(KeyValue::new("outcome", outcome));
            if let Some(error) = error {
                span.set_attribute(KeyValue::new("error.type", error));
                span.set_status(Status::error(error));
                if let (Some(app), Some(event)) = (application(), self.1) {
                    let logger = app.logger_provider().logger("gotel/process");
                    instrumentation::emit_event(
                        &logger,
                        &context,
                        Severity::Error,
                        event,
                        error,
                        &[KeyValue::new("error.type", error)],
                    );
                }
            }
            span.end();
        }
    }
}

impl Drop for Span {
    fn drop(&mut self) {
        if let Some(context) = self.0.take() {
            let span = context.span();
            span.set_attribute(KeyValue::new("outcome", "cancelled"));
            span.end();
        }
    }
}

#[cfg(test)]
mod tests {
    #[test]
    fn process_panic_hook_notifies_without_losing_previous_hook() {
        use std::sync::atomic::{AtomicBool, Ordering};
        static CHAINED: AtomicBool = AtomicBool::new(false);
        if std::env::var_os("TEST_PROCESS_PANIC_HOOK_CHILD").is_some() {
            std::panic::set_hook(Box::new(|_| {
                CHAINED.store(true, Ordering::Release);
            }));
            let (sender, receiver) = mpsc::sync_channel(1);
            let urgent = Arc::new(AtomicBool::new(false));
            let worker = std::thread::spawn(|| true);
            *WINDOW_EXPORT.lock().unwrap() = Some(WindowExporter {
                sender,
                worker,
                urgent: Arc::clone(&urgent),
            });
            install_process_panic_hook();
            assert!(std::thread::spawn(|| panic!("worker fixture"))
                .join()
                .is_err());
            assert!(CHAINED.load(Ordering::Acquire));
            assert!(PANIC_FLUSH_PENDING.swap(false, Ordering::AcqRel));
            assert!(urgent.load(Ordering::Acquire));
            assert!(receiver.try_recv().is_ok());
            let worker = WINDOW_EXPORT.lock().unwrap().take();
            assert!(drain_windows(worker));
            return;
        }
        let output = std::process::Command::new(std::env::current_exe().unwrap())
            .args([
                "--exact",
                "process::tests::process_panic_hook_notifies_without_losing_previous_hook",
            ])
            .env("TEST_PROCESS_PANIC_HOOK_CHILD", "1")
            .output()
            .unwrap();
        assert!(
            output.status.success() && String::from_utf8_lossy(&output.stdout).contains("1 passed")
        );
    }

    #[test]
    fn shutdown_flushes_window_without_a_queued_notification() {
        let (sender, receiver) = std::sync::mpsc::sync_channel(1);
        drop(sender);
        let window = AtomicBool::new(true);
        let mut flushes = 0;
        assert!(run_window_worker(
            receiver,
            &AtomicBool::new(false),
            &AtomicBool::new(false),
            &window,
            || Ok(()),
            || {
                flushes += 1;
                Ok(())
            }
        ));
        assert_eq!(flushes, 1);
        assert!(!window.load(Ordering::Acquire));
    }
    use super::*;

    #[test]
    fn shutdown_flushes_panic_even_without_a_queued_wakeup() {
        let (sender, receiver) = mpsc::sync_channel(1);
        drop(sender);
        let urgent = AtomicBool::new(false);
        let panic_pending = AtomicBool::new(true);
        let mut flushes = 0;
        assert!(run_window_worker(
            receiver,
            &urgent,
            &panic_pending,
            &AtomicBool::new(false),
            || {
                flushes += 1;
                Ok(())
            },
            || Ok(())
        ));
        assert_eq!(flushes, 1);
        assert!(!panic_pending.load(Ordering::Acquire));
    }

    #[test]
    fn panic_without_notification_is_flushed_while_worker_is_running() {
        let (sender, receiver) = mpsc::sync_channel(1);
        let (flushed, done) = mpsc::sync_channel(1);
        let pending = Arc::new(AtomicBool::new(false));
        let worker_pending = Arc::clone(&pending);
        let worker = std::thread::spawn(move || {
            run_window_worker(
                receiver,
                &AtomicBool::new(false),
                &worker_pending,
                &AtomicBool::new(false),
                || {
                    flushed.try_send(()).unwrap();
                    Ok(())
                },
                || Ok(()),
            )
        });
        pending.store(true, Ordering::Release);
        assert!(done.recv_timeout(Duration::from_secs(1)).is_ok());
        drop(sender);
        assert!(worker.join().unwrap());
    }

    #[test]
    fn window_worker_survives_a_panicking_metrics_flush() {
        let (send, receive) = mpsc::channel();
        let (completed, results) = mpsc::channel();
        let worker = std::thread::spawn(move || {
            let urgent = AtomicBool::new(false);
            let mut calls = 0;
            run_window_worker(
                receive,
                &urgent,
                &AtomicBool::new(false),
                &AtomicBool::new(false),
                || Ok(()),
                || {
                    calls += 1;
                    if calls == 1 {
                        panic!("metric exporter fixture");
                    }
                    completed.send(calls).unwrap();
                    Ok(())
                },
            )
        });
        send.send(()).unwrap();
        send.send(()).unwrap();
        drop(send);
        assert!(!worker.join().unwrap());
        assert_eq!(results.try_recv().unwrap(), 2);
    }

    #[test]
    fn urgent_flush_failure_is_reported_but_does_not_stop_later_windows() {
        let (send, receive) = mpsc::channel();
        send.send(()).unwrap();
        send.send(()).unwrap();
        drop(send);
        let urgent = AtomicBool::new(true);
        let mut later_windows = 0;
        let succeeded = run_window_worker(
            receive,
            &urgent,
            &AtomicBool::new(false),
            &AtomicBool::new(false),
            || panic!("urgent exporter fixture"),
            || {
                later_windows += 1;
                Ok(())
            },
        );
        assert!(!succeeded);
        assert_eq!(later_windows, 1);
    }

    #[test]
    fn shutdown_drains_pending_window_before_worker_exits() {
        let (sender, receiver) = mpsc::sync_channel(1);
        let (done, finished) = mpsc::channel();
        sender.try_send(()).unwrap();
        let worker = std::thread::spawn(move || {
            let mut count = 0;
            while receiver.recv().is_ok() {
                count += 1;
            }
            done.send(count).unwrap();
            true
        });
        assert!(drain_windows(Some(WindowExporter {
            sender,
            worker,
            urgent: Arc::new(AtomicBool::new(false))
        })));
        assert_eq!(finished.try_recv().unwrap(), 1);
    }

    #[test]
    fn shutdown_reports_a_panicked_window_worker() {
        let (sender, _receiver) = mpsc::sync_channel(1);
        let worker = std::thread::spawn(|| panic!("fixture worker failure"));
        assert!(!drain_windows(Some(WindowExporter {
            sender,
            worker,
            urgent: Arc::new(AtomicBool::new(false))
        })));
    }

    #[test]
    fn timeout_does_not_cancel_the_worker_or_provider_drain() {
        let (sender, receiver) = mpsc::sync_channel(1);
        let (started, worker_started) = mpsc::channel();
        let (resume, worker_resume) = mpsc::channel();
        let (shutdown_done, completed) = mpsc::channel();
        sender.try_send(()).unwrap();
        let worker = std::thread::spawn(move || {
            receiver.recv().unwrap();
            started.send(()).unwrap();
            worker_resume.recv().unwrap();
            true
        });
        worker_started.recv_timeout(Duration::from_secs(1)).unwrap();
        assert!(!drain_with_timeout(
            Some(WindowExporter {
                sender,
                worker,
                urgent: Arc::new(AtomicBool::new(false))
            }),
            Duration::ZERO,
            move || shutdown_done.send(()).is_ok(),
        ));
        resume.send(()).unwrap();
        completed.recv_timeout(Duration::from_secs(1)).unwrap();
    }

    #[test]
    fn asynchronous_shutdown_can_be_polled_after_a_timeout() {
        let (resume, blocked) = mpsc::channel();
        let (started, ready) = mpsc::channel();
        let pending = start_drain(
            || None,
            move || {
                started.send(()).unwrap();
                blocked.recv().unwrap();
                true
            },
        )
        .unwrap();
        ready.recv_timeout(Duration::from_secs(1)).unwrap();
        assert_eq!(pending.try_wait(), None);
        assert_eq!(pending.wait(Duration::ZERO), None);
        resume.send(()).unwrap();
        assert_eq!(pending.wait(Duration::from_secs(1)), Some(true));
    }

    #[test]
    fn asynchronous_shutdown_reports_coordinator_panic() {
        let pending = start_drain(|| None, || panic!("shutdown fixture")).unwrap();
        // The panic hook may load debug symbols before the sender is dropped.
        assert_eq!(pending.wait(Duration::from_secs(10)), Some(false));
    }

    #[test]
    fn timeout_includes_waiting_for_worker_registry() {
        let registry = Arc::new(Mutex::new(()));
        let guard = registry.lock().unwrap();
        let coordinator_registry = Arc::clone(&registry);
        let (done, completed) = mpsc::channel();
        assert!(!drain_with_timeout_by(
            move || {
                drop(coordinator_registry.lock().unwrap());
                None
            },
            Duration::ZERO,
            move || done.send(()).is_ok(),
        ));
        assert!(completed.try_recv().is_err());
        drop(guard);
        completed.recv_timeout(Duration::from_secs(1)).unwrap();
    }

    #[test]
    fn panic_request_upgrades_a_queued_window_without_blocking() {
        let (sender, receiver) = mpsc::sync_channel(1);
        let urgent = Arc::new(AtomicBool::new(false));
        sender.try_send(()).unwrap();
        mark_urgent(&sender, &urgent);
        assert!(urgent.swap(false, Ordering::AcqRel));
        assert!(receiver.try_recv().is_ok());
        assert!(receiver.try_recv().is_err());
    }
}
