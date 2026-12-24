//! Bounded metric windows and one-shot gauge observations.
use std::sync::{Arc, Mutex, TryLockError};

use opentelemetry::{metrics::Meter, KeyValue};

/// A window result is consumed by the metrics reader at most once. An
/// observable gauge omits the point completely when there is no new window.
pub struct WindowGauge {
    pending: Arc<Mutex<Option<WindowPoint>>>,
}

struct WindowPoint {
    value: f64,
    labels: Vec<KeyValue>,
}

impl WindowGauge {
    /// Create an observable gauge that publishes at most one point per submission.
    pub fn new(meter: &Meter, name: &'static str, unit: &'static str) -> Self {
        let pending = Arc::new(Mutex::new(None::<WindowPoint>));
        let observation = pending.clone();
        meter
            .f64_observable_gauge(name)
            .with_unit(unit)
            .with_callback(move |gauge| {
                let point = observation
                    .lock()
                    .unwrap_or_else(|poisoned| poisoned.into_inner())
                    .take();
                if let Some(point) = point {
                    gauge.observe(point.value, &point.labels);
                }
            })
            .build();
        Self { pending }
    }

    /// Replace the pending observation with the latest value.
    pub fn record(&self, value: f64, labels: &[KeyValue]) {
        let mut pending = self
            .pending
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        *pending = Some(WindowPoint {
            value,
            labels: labels.to_vec(),
        });
    }

    /// Attempt to replace the pending point without waiting for a collector
    /// or another producer. Returns false if the slot is busy; callers may
    /// count or coalesce dropped observations according to their policy.
    pub fn try_record(&self, value: f64, labels: &[KeyValue]) -> bool {
        let mut pending = match self.pending.try_lock() {
            Ok(pending) => pending,
            Err(TryLockError::Poisoned(poisoned)) => poisoned.into_inner(),
            Err(TryLockError::WouldBlock) => return false,
        };
        *pending = Some(WindowPoint {
            value,
            labels: labels.to_vec(),
        });
        true
    }

    /// Attempt to discard the pending observation without waiting. A false
    /// return means the caller may retry after the concurrent operation ends.
    pub fn try_clear(&self) -> bool {
        let mut pending = match self.pending.try_lock() {
            Ok(pending) => pending,
            Err(TryLockError::Poisoned(poisoned)) => poisoned.into_inner(),
            Err(TryLockError::WouldBlock) => return false,
        };
        *pending = None;
        true
    }

    /// Discard pending values or buffered samples.
    pub fn clear(&self) {
        *self
            .pending
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner()) = None;
    }
}

/// Bounded samples for a single reporting window. Sorting happens once per
/// window, never for each observation.
#[derive(Default)]
pub struct Samples(Vec<f64>);

impl Samples {
    /// Record a finite sample up to the memory bound.
    pub fn push(&mut self, value: f64) {
        if self.0.len() < 8192 && value.is_finite() {
            self.0.push(value);
        }
    }

    /// Return the number of buffered samples.
    pub fn len(&self) -> usize {
        self.0.len()
    }

    /// Check whether the window contains samples.
    pub fn is_empty(&self) -> bool {
        self.0.is_empty()
    }

    /// Return the nearest-rank 95th percentile and reset the window.
    pub fn p95_and_clear(&mut self) -> Option<f64> {
        if self.is_empty() {
            return None;
        }
        let index = (self.len() * 95).div_ceil(100) - 1;
        let (_, p95, _) = self.0.select_nth_unstable_by(index, f64::total_cmp);
        let p95 = *p95;
        self.clear();
        Some(p95)
    }

    /// Discard pending values or buffered samples.
    pub fn clear(&mut self) {
        self.0.clear();
    }
}

/// Convert a duration to milliseconds without truncating fractions.
pub fn elapsed_millis(duration: std::time::Duration) -> f64 {
    duration.as_secs_f64() * 1000.0
}

#[cfg(test)]
mod tests {
    use super::*;
    use opentelemetry::metrics::MeterProvider;
    use std::time::Duration;

    #[test]
    fn observable_windows_are_not_reexported_under_cumulative_temporality() {
        use std::sync::atomic::{AtomicUsize, Ordering};

        use opentelemetry_sdk::{
            error::OTelSdkResult,
            metrics::{
                data::ResourceMetrics, exporter::PushMetricExporter, SdkMeterProvider, Temporality,
            },
        };

        struct Capture(Arc<AtomicUsize>);

        impl PushMetricExporter for Capture {
            async fn export(&self, metrics: &ResourceMetrics) -> OTelSdkResult {
                let points = metrics
                    .scope_metrics()
                    .flat_map(|scope| scope.metrics())
                    .filter(|metric| metric.name() == "test.window")
                    .count();
                self.0.fetch_add(points, Ordering::Relaxed);
                Ok(())
            }

            fn force_flush(&self) -> OTelSdkResult {
                Ok(())
            }

            fn shutdown_with_timeout(&self, _: Duration) -> OTelSdkResult {
                Ok(())
            }

            fn temporality(&self) -> Temporality {
                Temporality::Cumulative
            }
        }

        let captured = Arc::new(AtomicUsize::new(0));
        let provider = SdkMeterProvider::builder()
            .with_periodic_exporter(Capture(captured.clone()))
            .build();
        let meter = provider.meter("test");
        let gauge = WindowGauge::new(&meter, "test.window", "1");
        let snapshots = || captured.load(Ordering::Relaxed);

        gauge.record(0.12, &[]);
        provider.force_flush().unwrap();
        assert_eq!(snapshots(), 1);
        provider.force_flush().unwrap();
        provider.force_flush().unwrap();
        assert_eq!(snapshots(), 1);

        gauge.record(2.0, &[]);
        gauge.clear();
        provider.force_flush().unwrap();
        assert_eq!(snapshots(), 1);

        // A producer panic must not make subsequent successful submissions
        // invisible to the collector forever.
        let pending = gauge.pending.clone();
        let _ = std::thread::spawn(move || {
            let _held = pending.lock().unwrap();
            panic!("poison gauge slot");
        })
        .join();
        assert!(gauge.try_record(3.0, &[]));
        provider.force_flush().unwrap();
        assert_eq!(snapshots(), 2);
        gauge.record(4.0, &[]);
        gauge.clear();
        provider.force_flush().unwrap();
        assert_eq!(snapshots(), 2);
    }

    #[test]
    fn nonblocking_window_updates_report_a_busy_slot() {
        let provider = opentelemetry_sdk::metrics::SdkMeterProvider::builder().build();
        let gauge = WindowGauge::new(&provider.meter("test"), "test.nonblocking", "1");
        assert!(gauge.try_record(1.0, &[]));
        let held = gauge.pending.lock().unwrap();
        assert!(!gauge.try_record(2.0, &[]));
        assert!(!gauge.try_clear());
        assert_eq!(held.as_ref().unwrap().value, 1.0);
        drop(held);
        assert!(gauge.try_record(2.0, &[]));
        assert_eq!(gauge.pending.lock().unwrap().as_ref().unwrap().value, 2.0);
        assert!(gauge.try_clear());
        assert!(gauge.pending.lock().unwrap().is_none());
    }

    #[test]
    fn percentile_window_is_bounded_and_clears_when_read() {
        let mut samples = Samples::default();
        for value in (1..=100).rev() {
            samples.push(f64::from(value));
        }
        samples.push(f64::NAN);
        assert_eq!(samples.p95_and_clear(), Some(95.0));
        assert_eq!(samples.p95_and_clear(), None);
        for value in 0..12000 {
            samples.push(f64::from(value));
        }
        assert_eq!(samples.len(), 8192);
    }
}
