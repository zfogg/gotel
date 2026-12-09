//! Lazy process instruments for applications that initialize telemetry at startup.

use std::sync::OnceLock;

use opentelemetry::{
    metrics::{Counter, Gauge, Histogram, UpDownCounter},
    KeyValue,
};

/// Lazily register an unsigned process counter once providers are available.
pub struct ProcessCounter {
    scope: &'static str,
    name: &'static str,
    unit: &'static str,
    instrument: OnceLock<Counter<u64>>,
}

impl ProcessCounter {
    /// Set the instrumentation scope, metric name, and unit.
    pub const fn new(scope: &'static str, name: &'static str, unit: &'static str) -> Self {
        Self {
            scope,
            name,
            unit,
            instrument: OnceLock::new(),
        }
    }

    /// Add a value when process telemetry is active.
    pub fn add(&self, value: u64, attributes: &[KeyValue]) {
        if super::enabled() {
            self.instrument
                .get_or_init(|| {
                    super::meter(self.scope)
                        .expect("initialized process meter")
                        .u64_counter(self.name)
                        .with_unit(self.unit)
                        .build()
                })
                .add(value, attributes);
        }
    }
}

/// Lazily register an unsigned process histogram once providers are available.
pub struct ProcessU64Histogram {
    scope: &'static str,
    name: &'static str,
    unit: &'static str,
    instrument: OnceLock<Histogram<u64>>,
}

impl ProcessU64Histogram {
    /// Set the instrumentation scope, metric name, and unit.
    pub const fn new(scope: &'static str, name: &'static str, unit: &'static str) -> Self {
        Self {
            scope,
            name,
            unit,
            instrument: OnceLock::new(),
        }
    }

    /// Record a value when process telemetry is active.
    pub fn record(&self, value: u64, attributes: &[KeyValue]) {
        if super::enabled() {
            self.instrument
                .get_or_init(|| {
                    super::meter(self.scope)
                        .expect("initialized process meter")
                        .u64_histogram(self.name)
                        .with_unit(self.unit)
                        .build()
                })
                .record(value, attributes);
        }
    }
}

/// Lazily register a floating-point process histogram once providers are available.
pub struct ProcessF64Histogram {
    scope: &'static str,
    name: &'static str,
    unit: &'static str,
    buckets: Option<&'static [f64]>,
    instrument: OnceLock<Histogram<f64>>,
}

impl ProcessF64Histogram {
    /// Set the instrumentation scope, metric name, and unit.
    pub const fn new(scope: &'static str, name: &'static str, unit: &'static str) -> Self {
        Self {
            scope,
            name,
            unit,
            buckets: None,
            instrument: OnceLock::new(),
        }
    }

    /// Set explicit bucket boundaries for the histogram.
    pub const fn with_boundaries(mut self, buckets: &'static [f64]) -> Self {
        self.buckets = Some(buckets);
        self
    }

    /// Record a value when process telemetry is active.
    pub fn record(&self, value: f64, attributes: &[KeyValue]) {
        if super::enabled() {
            self.instrument
                .get_or_init(|| {
                    let meter = super::meter(self.scope).expect("initialized process meter");
                    let builder = meter.f64_histogram(self.name).with_unit(self.unit);
                    if let Some(buckets) = self.buckets {
                        builder.with_boundaries(buckets.to_vec()).build()
                    } else {
                        builder.build()
                    }
                })
                .record(value, attributes);
        }
    }
}

/// Lazily register an unsigned process gauge once providers are available.
pub struct ProcessGauge {
    scope: &'static str,
    name: &'static str,
    unit: &'static str,
    instrument: OnceLock<Gauge<u64>>,
}

impl ProcessGauge {
    /// Set the instrumentation scope, metric name, and unit.
    pub const fn new(scope: &'static str, name: &'static str, unit: &'static str) -> Self {
        Self {
            scope,
            name,
            unit,
            instrument: OnceLock::new(),
        }
    }

    /// Record a value when process telemetry is active.
    pub fn record(&self, value: u64, attributes: &[KeyValue]) {
        if super::enabled() {
            self.instrument
                .get_or_init(|| {
                    super::meter(self.scope)
                        .expect("initialized process meter")
                        .u64_gauge(self.name)
                        .with_unit(self.unit)
                        .build()
                })
                .record(value, attributes);
        }
    }
}

/// Count active work in the process with a scope guard.
pub struct InFlight {
    scope: &'static str,
    name: &'static str,
    unit: &'static str,
    instrument: OnceLock<UpDownCounter<i64>>,
}

impl InFlight {
    /// Set the instrumentation scope, metric name, and unit.
    pub const fn new(scope: &'static str, name: &'static str, unit: &'static str) -> Self {
        Self {
            scope,
            name,
            unit,
            instrument: OnceLock::new(),
        }
    }

    /// Enter the measured scope until the returned guard is dropped.
    pub fn enter(&self) -> InFlightGuard<'_> {
        InFlightGuard(super::enabled().then(|| {
            let instrument = self.instrument.get_or_init(|| {
                super::meter(self.scope)
                    .expect("initialized process meter")
                    .i64_up_down_counter(self.name)
                    .with_unit(self.unit)
                    .build()
            });
            instrument.add(1, &[]);
            instrument
        }))
    }
}

/// Decrement an in-flight counter when the guard is dropped.
pub struct InFlightGuard<'a>(Option<&'a UpDownCounter<i64>>);

impl Drop for InFlightGuard<'_> {
    fn drop(&mut self) {
        if let Some(instrument) = self.0 {
            instrument.add(-1, &[]);
        }
    }
}
