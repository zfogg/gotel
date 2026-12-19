use std::{sync::OnceLock, time::SystemTime};

use opentelemetry::{
    logs::{AnyValue, LogRecord, Logger, LoggerProvider, Severity},
    metrics::{noop::NoopMeterProvider, Meter, MeterProvider},
    trace::{SpanKind, TraceContextExt},
    Context, ContextGuard, KeyValue, Value,
};
use opentelemetry_sdk::logs::SdkLogger;

use crate::{OperationMetrics, Outcome};

/// Reusable instruments and events owned by one process instrumentation scope.
///
/// The scope and metric names are supplied by the application. Instruments are
/// initialized only once the process providers exist.
pub struct Instrumentation {
    scope: &'static str,
    count: &'static str,
    duration: &'static str,
    meter: OnceLock<Meter>,
    logger: OnceLock<SdkLogger>,
    operations: OnceLock<OperationMetrics>,
}

impl Instrumentation {
    /// Set the scope and operation instrument names without starting exporters.
    pub const fn new(scope: &'static str, count: &'static str, duration: &'static str) -> Self {
        Self {
            scope,
            count,
            duration,
            meter: OnceLock::new(),
            logger: OnceLock::new(),
            operations: OnceLock::new(),
        }
    }

    /// Return the process meter or a no-op meter before startup.
    pub fn meter(&self) -> Meter {
        super::application().map_or_else(
            || NoopMeterProvider::new().meter(self.scope),
            |app| {
                self.meter
                    .get_or_init(|| app.meter_provider().meter(self.scope))
                    .clone()
            },
        )
    }

    fn logger(&'static self) -> Option<&'static SdkLogger> {
        let app = super::application()?;
        Some(
            self.logger
                .get_or_init(|| app.logger_provider().logger(self.scope)),
        )
    }

    /// Open an operation with a caller-supplied parent and bounded dimensions.
    /// Initial dimensions are recorded on both the span and its instruments.
    pub fn operation(
        &'static self,
        name: &'static str,
        parent: &Context,
        kind: SpanKind,
        attributes: &[KeyValue],
    ) -> Operation {
        let inner = super::application().and_then(|app| {
            let operation = app.operation(parent, name, kind).ok()?;
            let instruments = self
                .operations
                .get_or_init(|| OperationMetrics::new(&self.meter(), self.count, self.duration));
            let mut labels = vec![KeyValue::new("operation.name", name)];
            labels.extend_from_slice(attributes);
            if !attributes.is_empty() {
                operation
                    .context()
                    .span()
                    .set_attributes(attributes.iter().cloned());
            }
            Some(operation.with_metrics(instruments, labels))
        });
        Operation {
            inner,
            parent: parent.clone(),
            name,
            logger: self.logger(),
        }
    }

    /// Execute synchronous work under a measured operation and classify its result.
    pub fn measure<T, E>(
        &'static self,
        name: &'static str,
        run: impl FnOnce() -> Result<T, E>,
        outcome: impl FnOnce(&Result<T, E>) -> Outcome,
    ) -> Result<T, E> {
        if !super::enabled() {
            return run();
        }
        let operation = self.operation(name, &Context::current(), SpanKind::Internal, &[]);
        let attached = operation.attach();
        let result = run();
        drop(attached);
        operation.finish(outcome(&result));
        result
    }

    /// Emit an event with a source-owned name and attributes under the current context.
    pub fn event(&'static self, severity: Severity, name: &'static str, attributes: &[KeyValue]) {
        if let Some(logger) = self.logger() {
            emit_event(
                logger,
                &Context::current(),
                severity,
                name,
                name,
                attributes,
            );
        }
    }
}

/// A scope with explicit completion and an owned, transferable span context.
pub struct Operation {
    inner: Option<crate::Operation>,
    parent: Context,
    name: &'static str,
    logger: Option<&'static SdkLogger>,
}

impl Operation {
    /// Return the span context, falling back to the supplied parent.
    pub fn context(&self) -> &Context {
        self.inner
            .as_ref()
            .map_or(&self.parent, crate::Operation::context)
    }

    /// Attach for synchronous work only. Async callers pass the context explicitly.
    pub fn attach(&self) -> ContextGuard {
        self.context().clone().attach()
    }

    /// Set a source-owned span attribute.
    pub fn attribute(&self, key: &'static str, value: impl Into<Value>) {
        if let Some(inner) = &self.inner {
            inner
                .context()
                .span()
                .set_attribute(KeyValue::new(key, value));
        }
    }

    /// Complete the operation and report a correlated event on failure.
    pub fn finish(mut self, outcome: Outcome) {
        if let Some(inner) = self.inner.take() {
            if let (Outcome::Error, Some(logger)) = (outcome, self.logger) {
                emit_event(
                    logger,
                    inner.context(),
                    Severity::Error,
                    "operation.failed",
                    "operation.failed",
                    &[
                        KeyValue::new("operation.name", self.name),
                        KeyValue::new("operation.outcome", outcome.as_str()),
                    ],
                );
            }
            inner.finish(
                outcome,
                (outcome == Outcome::Error).then_some("operation_failed"),
            );
        }
    }

    /// Complete with success or error based on the result.
    pub fn finish_result<T, E>(self, result: &Result<T, E>) {
        self.finish(if result.is_ok() {
            Outcome::Success
        } else {
            Outcome::Error
        });
    }

    /// Emit a structured event correlated with this operation.
    pub fn event(&self, severity: Severity, name: &'static str, attributes: &[KeyValue]) {
        if let Some(logger) = self.logger {
            emit_event(logger, self.context(), severity, name, name, attributes);
        }
    }
}

impl Drop for Operation {
    fn drop(&mut self) {
        if std::thread::panicking() {
            // Finish the failed span before notifying the background worker.
            drop(self.inner.take());
            super::request_panic_flush();
        }
    }
}

pub(super) fn emit_event(
    logger: &SdkLogger,
    context: &Context,
    severity: Severity,
    name: &'static str,
    body: &'static str,
    attributes: &[KeyValue],
) {
    let mut record = logger.create_log_record();
    let now = SystemTime::now();
    record.set_timestamp(now);
    record.set_observed_timestamp(now);
    record.set_severity_number(severity);
    record.set_event_name(name);
    record.set_body(AnyValue::from(body));
    let span = context.span();
    let span_context = span.span_context();
    if span_context.is_valid() {
        record.set_trace_context(
            span_context.trace_id(),
            span_context.span_id(),
            Some(span_context.trace_flags()),
        );
    }
    for attribute in attributes {
        let value = match &attribute.value {
            Value::Bool(value) => AnyValue::from(*value),
            Value::I64(value) => AnyValue::from(*value),
            Value::F64(value) => AnyValue::from(*value),
            value => AnyValue::from(value.as_str().into_owned()),
        };
        record.add_attribute(attribute.key.clone(), value);
    }
    logger.emit(record);
}

#[cfg(test)]
mod tests {
    use super::*;
    use opentelemetry_sdk::logs::{InMemoryLogExporter, SdkLoggerProvider};

    #[test]
    fn shared_event_has_timestamp_and_propagated_trace_identity() {
        let exporter = InMemoryLogExporter::default();
        let provider = SdkLoggerProvider::builder()
            .with_simple_exporter(exporter.clone())
            .build();
        let logger = provider.logger("test.scope");
        let context = crate::extract_trace_context(
            Some("00-0123456789abcdef0123456789abcdef-1234567890abcdef-01"),
            None,
        );
        emit_event(
            &logger,
            &context,
            Severity::Info,
            "work.done",
            "work.done",
            &[KeyValue::new("items", 7i64)],
        );
        let records = exporter.get_emitted_logs().unwrap();
        assert_eq!(records.len(), 1);
        let record = &records[0].record;
        assert_eq!(record.event_name(), Some("work.done"));
        assert!(record.timestamp().is_some());
        assert!(record.observed_timestamp() >= record.timestamp());
        assert!(record
            .attributes_iter()
            .any(|(key, value)| { key.as_str() == "items" && *value == AnyValue::Int(7) }));
        let span = context.span();
        let expected = span.span_context();
        let observed = record.trace_context().unwrap();
        assert_eq!(observed.trace_id, expected.trace_id());
        assert_eq!(observed.span_id, expected.span_id());
    }
}
