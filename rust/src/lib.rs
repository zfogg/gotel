//! Shared OpenTelemetry conventions for Rust applications.
//!
//! The application owns its providers; no global provider is replaced. Database
//! spans use Sequel's native analysis without executing or retaining original SQL.
#![doc = include_str!("../README.md")]
#![warn(missing_docs)]
#![doc(html_root_url = "https://zfogg.github.io/gotel/rust")]

mod application;
mod delivery;
#[cfg(feature = "otlp-grpc-core")]
mod grpc;
pub mod metrics;
mod naming;
mod operation;
#[cfg(feature = "otlp-core")]
mod otlp_env;
mod outcome;
#[cfg(feature = "otlp-core")]
mod payload;
#[cfg(feature = "process-core")]
pub mod process;
#[cfg(feature = "process-metrics")]
pub mod process_metrics;
/// W3C trace context carriers.
pub mod propagation;
#[cfg(feature = "sql")]
mod sql;
mod trace_context;
pub mod tracers;

pub use application::*;
pub use delivery::*;
#[cfg(feature = "otlp-grpc-core")]
pub use grpc::{OtlpTransport, OtlpTransports};
pub use naming::*;
/// OpenTelemetry API types used by Gotel's public interface.
pub use opentelemetry;
/// SDK sampler choices accepted by application configuration.
#[cfg(feature = "otlp-core")]
pub use opentelemetry_sdk::trace::Sampler;
pub use operation::*;
pub use outcome::*;
#[cfg(feature = "otlp-core")]
pub use payload::PayloadStats;
/// The matching native SQL API, re-exported to keep analysis types aligned.
#[cfg(feature = "sql")]
pub use sequel;
#[cfg(feature = "sql")]
pub use sql::*;
pub use trace_context::extract_trace_context;

#[cfg(test)]
mod tests;

#[cfg(all(test, feature = "otlp-grpc-core"))]
mod grpc_tests;
#[cfg(all(test, feature = "otlp-core"))]
mod otlp_tests;
