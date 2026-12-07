use crate::{ApplicationConfig, InitError};
use opentelemetry_otlp::Protocol;
use std::{env, fs, io, time::Duration};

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

    fn value(self, suffix: &str) -> Option<String> {
        configured_env(&format!("OTEL_EXPORTER_OTLP_{}_{suffix}", self.upper()))
            .or_else(|| configured_env(&format!("OTEL_EXPORTER_OTLP_{suffix}")))
    }

    pub(crate) fn enabled(self, config: &ApplicationConfig, explicit_only: bool) -> bool {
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
            Some("grpc") => Ok(Protocol::Grpc),
            _ => Err(invalid("unsupported OTLP protocol")),
        }
    }

    pub(crate) fn http_client(
        self,
        bypass_proxy: bool,
    ) -> Result<Option<reqwest::blocking::Client>, InitError> {
        let tls = self.tls_material()?;
        if !bypass_proxy && tls.is_empty() {
            return Ok(None);
        }
        let timeout = self
            .value("TIMEOUT")
            .and_then(|value| value.parse::<u64>().ok())
            .map(Duration::from_millis)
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
        Ok(Some(client.build()?))
    }

    pub(crate) fn grpc_tls(
        self,
        endpoint: Option<&str>,
    ) -> Result<Option<tonic::transport::ClientTlsConfig>, InitError> {
        use tonic::transport::{Certificate, ClientTlsConfig, Identity};
        let endpoint = endpoint
            .map(str::to_owned)
            .or_else(|| self.value("ENDPOINT"));
        let secure = endpoint.as_deref().is_some_and(|endpoint| {
            if let Some((scheme, _)) = endpoint.split_once("://") {
                scheme.eq_ignore_ascii_case("https")
            } else {
                !self
                    .value("INSECURE")
                    .is_some_and(|value| value.eq_ignore_ascii_case("true"))
            }
        });
        if !secure {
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

impl TlsMaterial {
    fn is_empty(&self) -> bool {
        self.ca.is_none() && self.identity.is_none()
    }
}

fn configured_env(key: &str) -> Option<String> {
    env::var(key).ok().filter(|value| !value.trim().is_empty())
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
