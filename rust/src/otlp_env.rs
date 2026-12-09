use crate::{ApplicationConfig, InitError};
use opentelemetry_otlp::Protocol;
use std::{env, fs, io, time::Duration};

#[derive(Clone, Copy, Default)]
pub(crate) struct EndpointDefaults<'a> {
    pub(crate) http: Option<&'a str>,
    #[cfg(any(feature = "otlp-grpc", feature = "process"))]
    pub(crate) grpc: Option<&'a str>,
    pub(crate) bypass_loopback_proxy: bool,
}

impl<'a> EndpointDefaults<'a> {
    pub(crate) fn for_protocol(self, protocol: Protocol) -> Option<&'a str> {
        match protocol {
            #[cfg(feature = "otlp-grpc")]
            Protocol::Grpc => self.grpc,
            _ => self.http,
        }
    }

    pub(crate) fn bypass_http_proxy(self, fallback: &str) -> bool {
        self.bypass_loopback_proxy
            && url::Url::parse(fallback).is_ok_and(|url| match url.host() {
                Some(url::Host::Ipv4(address)) => address.is_loopback(),
                Some(url::Host::Ipv6(address)) => address.is_loopback(),
                _ => false,
            })
    }

    #[cfg(feature = "process")]
    pub(crate) fn any(self) -> bool {
        self.http.is_some() || self.grpc.is_some()
    }
}

#[derive(Clone, Copy)]
pub(crate) enum Signal {
    Traces,
    Metrics,
    Logs,
}

impl Signal {
    pub(crate) const ALL: [Self; 3] = [Self::Traces, Self::Metrics, Self::Logs];

    pub(crate) fn path(self) -> &'static str {
        match self {
            Self::Traces => "traces",
            Self::Metrics => "metrics",
            Self::Logs => "logs",
        }
    }

    fn upper(self) -> &'static str {
        match self {
            Self::Traces => "TRACES",
            Self::Metrics => "METRICS",
            Self::Logs => "LOGS",
        }
    }

    pub(crate) fn has_setting(self, key: &str) -> bool {
        self.value(key).is_some()
    }

    fn value(self, suffix: &str) -> Option<String> {
        configured_env(&format!("OTEL_EXPORTER_OTLP_{}_{suffix}", self.upper()))
            .or_else(|| configured_env(&format!("OTEL_EXPORTER_OTLP_{suffix}")))
    }

    pub(crate) fn enabled(self, config: &ApplicationConfig, explicit_only: bool) -> bool {
        let selected = match self {
            Self::Traces => config.signals.traces,
            Self::Metrics => config.signals.metrics,
            Self::Logs => config.signals.logs,
        };
        if !selected || sdk_disabled() {
            return false;
        }
        let exporter = configured_env(&format!("OTEL_{}_EXPORTER", self.upper()));
        !exporter
            .as_deref()
            .is_some_and(|v| v.eq_ignore_ascii_case("none"))
            && (!explicit_only
                || config.endpoint.is_some()
                || self.value("ENDPOINT").is_some()
                || exporter
                    .as_deref()
                    .is_some_and(|v| v.eq_ignore_ascii_case("otlp")))
    }

    pub(crate) fn endpoint_override<'a>(
        self,
        explicit_endpoint: Option<&'a str>,
        default_endpoint: Option<&'a str>,
    ) -> Option<&'a str> {
        explicit_endpoint.or_else(|| default_endpoint.filter(|_| self.value("ENDPOINT").is_none()))
    }

    pub(crate) fn protocol(self) -> Result<Protocol, InitError> {
        match self.value("PROTOCOL").as_deref() {
            None | Some("http/protobuf") => Ok(Protocol::HttpBinary),
            Some("http/json") => Ok(Protocol::HttpJson),
            #[cfg(feature = "otlp-grpc")]
            Some("grpc") => Ok(Protocol::Grpc),
            #[cfg(not(feature = "otlp-grpc"))]
            Some("grpc") => Err(invalid("OTLP gRPC requires the otlp-grpc feature")),
            _ => Err(invalid("unsupported OTLP protocol")),
        }
    }

    pub(crate) fn http_client(
        self,
        bypass_proxy: bool,
        timeout: Option<Duration>,
    ) -> Result<reqwest::blocking::Client, InitError> {
        let tls = self.tls_material()?;
        let timeout = timeout
            .or_else(|| {
                self.value("TIMEOUT")
                    .and_then(|value| value.parse::<u64>().ok())
                    .map(Duration::from_millis)
            })
            .unwrap_or(Duration::from_secs(10));
        let mut client = reqwest::blocking::Client::builder().timeout(timeout);
        if bypass_proxy {
            client = client.no_proxy();
        }
        if let Some(ca) = tls.ca {
            for certificate in reqwest::Certificate::from_pem_bundle(&ca)? {
                client = client.add_root_certificate(certificate);
            }
        }
        if let Some((mut cert, key)) = tls.identity {
            cert.push(b'\n');
            cert.extend_from_slice(&key);
            client = client.identity(reqwest::Identity::from_pem(&cert)?);
        }
        Ok(client.build()?)
    }

    #[cfg(feature = "otlp-grpc")]
    pub(crate) fn grpc_endpoint(self, endpoint: Option<&str>) -> Option<String> {
        let endpoint = endpoint
            .map(str::to_owned)
            .or_else(|| self.value("ENDPOINT"))?;
        if endpoint.contains("://") {
            return Some(endpoint);
        }
        let insecure = self
            .value("INSECURE")
            .is_some_and(|value| value.eq_ignore_ascii_case("true"));
        let scheme = if insecure { "http" } else { "https" };
        Some(format!("{scheme}://{endpoint}"))
    }

    #[cfg(feature = "otlp-grpc")]
    pub(crate) fn grpc_tls(
        self,
        endpoint: Option<&str>,
    ) -> Result<Option<tonic::transport::ClientTlsConfig>, InitError> {
        use tonic::transport::{Certificate, ClientTlsConfig, Identity};
        if !endpoint.is_some_and(|endpoint| endpoint.starts_with("https://")) {
            return Ok(None);
        }
        let material = self.tls_material()?;
        let mut tls = ClientTlsConfig::new().with_webpki_roots();
        if let Some(ca) = material.ca {
            tls = tls.ca_certificate(Certificate::from_pem(ca));
        }
        if let Some((cert, key)) = material.identity {
            tls = tls.identity(Identity::from_pem(cert, key));
        }
        Ok(Some(tls))
    }

    fn tls_material(self) -> Result<TlsMaterial, InitError> {
        let ca = self.value("CERTIFICATE").map(fs::read).transpose()?;
        let identity = match (self.value("CLIENT_CERTIFICATE"), self.value("CLIENT_KEY")) {
            (Some(certificate), Some(key)) => Some((fs::read(certificate)?, fs::read(key)?)),
            (None, None) => None,
            _ => {
                return Err(invalid(
                    "OTLP client certificate and key must both be configured",
                ))
            }
        };
        Ok(TlsMaterial { ca, identity })
    }
}

struct TlsMaterial {
    ca: Option<Vec<u8>>,
    identity: Option<(Vec<u8>, Vec<u8>)>,
}

pub(crate) fn sdk_disabled() -> bool {
    configured_env("OTEL_SDK_DISABLED").is_some_and(|value| value.eq_ignore_ascii_case("true"))
}

fn configured_env(key: &str) -> Option<String> {
    env::var(key)
        .ok()
        .map(|value| value.trim().to_owned())
        .filter(|value| !value.is_empty())
}

fn invalid(message: &'static str) -> InitError {
    io::Error::new(io::ErrorKind::InvalidInput, message).into()
}

#[cfg(feature = "process")]
pub(crate) fn any_configured(config: &ApplicationConfig, has_default_endpoint: bool) -> bool {
    Signal::ALL
        .into_iter()
        .any(|signal| signal.enabled(config, !has_default_endpoint))
}

pub(crate) fn use_exponential_histogram() -> bool {
    configured_env("OTEL_EXPORTER_OTLP_METRICS_DEFAULT_HISTOGRAM_AGGREGATION")
        .is_some_and(|value| value.eq_ignore_ascii_case("base2_exponential_bucket_histogram"))
}
