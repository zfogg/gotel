//! Opt-in process telemetry for executables.
//!
//! This registry is independent of OpenTelemetry's global providers. Libraries
//! may continue to own and pass around an `Application` directly.
use std::{
    io,
    sync::{mpsc, Mutex, OnceLock},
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
static WINDOW_EXPORT: Mutex<Option<mpsc::SyncSender<()>>> = Mutex::new(None);

/// Own the registered providers for the life of a synchronous process entry point.
pub struct Runtime {
    active: bool,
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
        let app = Application::otlp_selected(config, delivery, !defaults.any(), defaults)?;
        APPLICATION
            .set(app)
            .map_err(|_| io::Error::other("process telemetry was already started"))?;
        let (sender, receiver) = mpsc::sync_channel(1);
        let worker = std::thread::Builder::new()
            .name("otel-windows".into())
            .spawn(move || {
                while receiver.recv().is_ok() {
                    if let Some(app) = application() {
                        let _ = app.meter_provider().force_flush();
                    }
                }
            });
        if let Ok(mut mailbox) = WINDOW_EXPORT.lock() {
            *mailbox = worker.ok().map(|_| sender);
        }
        Ok(Some(Self { active: true }))
    }

    /// Flush and shut down the process providers. The timeout bounds the caller's wait.
    pub fn shutdown(mut self, timeout: Duration) -> bool {
        self.active = false;
        shutdown_providers(timeout)
    }
}

impl Drop for Runtime {
    fn drop(&mut self) {
        if self.active {
            let _ = shutdown_providers(Duration::from_secs(3));
        }
    }
}

fn shutdown_providers(timeout: Duration) -> bool {
    let Some(app) = application() else {
        return true;
    };
    if let Ok(mut mailbox) = WINDOW_EXPORT.lock() {
        mailbox.take();
    }
    let (sender, receiver) = mpsc::channel();
    let shutdown = std::thread::Builder::new()
        .name("otel-shutdown".into())
        .spawn(move || {
            let _ = sender.send(app.shutdown());
        });
    shutdown.is_ok() && matches!(receiver.recv_timeout(timeout), Ok(Ok(())))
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
    if let Ok(mailbox) = WINDOW_EXPORT.try_lock() {
        if let Some(sender) = mailbox.as_ref() {
            let _ = sender.try_send(());
        }
    }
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
