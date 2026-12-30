//! How push notifications leave the process.

use std::io;
use std::net::IpAddr;
use std::sync::Arc;
use std::time::Duration;

use http::{Request, StatusCode};
use turul_http::hyper::{Client, ClientConfig};
use turul_http::tls::{TlsConnector, rustls};
use turul_http::{Body, HttpClient, HttpError, SendOptions};
use turul_rt_core::net::Connect;
use turul_rt_core::{BoxFuture, RuntimeHandle};

use crate::error::A2aError;
use crate::push::claim::DeliveryErrorClass;

/// The outbound connector and TLS configuration that push delivery posts with.
///
/// The connector is only ever asked for the address that passed the destination check; the
/// certificate name and the `Host` header still come from the webhook URL.
#[derive(Clone)]
pub struct PushTransport {
    dialer: Arc<dyn Dial>,
}

impl PushTransport {
    /// Posts over `connect`'s connections, with `tls` for `https` receivers. For example
    /// `PushTransport::new(Net::current().unwrap(), Arc::new(tls))`.
    ///
    /// # Errors
    ///
    /// Returns [`A2aError::Internal`] when `tls` offers a protocol other than HTTP/1.1 by ALPN.
    pub fn new<C>(connect: C, tls: Arc<rustls::ClientConfig>) -> Result<Self, A2aError>
    where
        C: Connect,
        C::Io: Sync,
    {
        if tls.alpn_protocols.iter().any(|p| p != b"http/1.1") {
            return Err(A2aError::Internal(
                "the push TLS configuration offers a protocol other than http/1.1 by ALPN".into(),
            ));
        }
        Ok(Self {
            dialer: Arc::new(Dialer {
                connect: Arc::new(connect),
                tls,
            }),
        })
    }

    /// Sends `request` to `address`, waiting `head_timeout` for the response status.
    pub(crate) fn send(
        &self,
        address: IpAddr,
        request: Request<Body>,
        connect_timeout: Duration,
        head_timeout: Duration,
    ) -> BoxFuture<'static, Result<StatusCode, DeliveryErrorClass>> {
        self.dialer
            .send(address, request, connect_timeout, head_timeout)
    }
}

trait Dial: Send + Sync {
    fn send(
        &self,
        address: IpAddr,
        request: Request<Body>,
        connect_timeout: Duration,
        head_timeout: Duration,
    ) -> BoxFuture<'static, Result<StatusCode, DeliveryErrorClass>>;
}

struct Dialer<C> {
    connect: Arc<C>,
    tls: Arc<rustls::ClientConfig>,
}

impl<C> Dial for Dialer<C>
where
    C: Connect,
    C::Io: Sync,
{
    fn send(
        &self,
        address: IpAddr,
        request: Request<Body>,
        connect_timeout: Duration,
        head_timeout: Duration,
    ) -> BoxFuture<'static, Result<StatusCode, DeliveryErrorClass>> {
        let pinned = Pinned {
            connect: Arc::clone(&self.connect),
            address,
        };
        let tls = Arc::clone(&self.tls);
        Box::pin(async move {
            // A client of its own that keeps nothing: a pooled connection would carry a
            // later delivery to an address validated for an earlier one.
            let config = ClientConfig {
                max_idle_per_authority: 0,
                connect_timeout: Some(connect_timeout),
                ..ClientConfig::default()
            };
            let client = TlsConnector::new(pinned, tls)
                .and_then(|connector| {
                    Client::builder()
                        .connector(connector)
                        .config(config)
                        .build()
                })
                .map_err(|_| DeliveryErrorClass::NetworkError)?;
            let runtime = RuntimeHandle::try_current().ok_or(DeliveryErrorClass::NetworkError)?;
            let options = SendOptions {
                deadline: Some(runtime.now() + head_timeout),
                ..SendOptions::default()
            };
            match client.send(request, options).await {
                Ok(response) => Ok(response.status()),
                Err(error) => Err(classify(&error)),
            }
        })
    }
}

/// Only a `rustls` error is a TLS failure, which retrying does not fix: a connection lost
/// during the handshake, as when a receiver restarts, is retried.
fn classify(error: &HttpError) -> DeliveryErrorClass {
    match error {
        HttpError::Timeout => DeliveryErrorClass::Timeout,
        HttpError::Connect(e) if e.kind() == io::ErrorKind::TimedOut => DeliveryErrorClass::Timeout,
        e if is_tls_failure(e) => DeliveryErrorClass::TlsRejected,
        _ => DeliveryErrorClass::NetworkError,
    }
}

/// Whether `err`, or any error in its source chain, is a `rustls` error. `io::Error::source`
/// skips the error it wraps, so the walk steps into each `io::Error` explicitly.
fn is_tls_failure(err: &(dyn std::error::Error + 'static)) -> bool {
    let mut current = Some(err);
    while let Some(e) = current {
        if e.is::<rustls::Error>() {
            return true;
        }
        current = match e.downcast_ref::<io::Error>() {
            Some(io) => io
                .get_ref()
                .map(|inner| inner as &(dyn std::error::Error + 'static)),
            None => e.source(),
        };
    }
    false
}

/// Dials the validated address, whatever host it is asked for.
struct Pinned<C> {
    connect: Arc<C>,
    address: IpAddr,
}

impl<C: Connect> Connect for Pinned<C> {
    type Io = C::Io;

    fn connect(&self, _host: &str, port: u16) -> BoxFuture<'static, io::Result<C::Io>> {
        self.connect.connect(&self.address.to_string(), port)
    }

    fn runtime(&self) -> Option<RuntimeHandle> {
        self.connect.runtime()
    }
}

/// A transport on the current runtime that trusts no certificate.
#[cfg(test)]
pub(crate) fn for_tests() -> PushTransport {
    let provider = Arc::new(rustls::crypto::aws_lc_rs::default_provider());
    let tls = rustls::ClientConfig::builder_with_provider(provider)
        .with_safe_default_protocol_versions()
        .expect("versions")
        .with_root_certificates(rustls::RootCertStore::empty())
        .with_no_client_auth();
    let net = turul_rt::net::Net::current().expect("a runtime");
    PushTransport::new(net, Arc::new(tls)).expect("transport")
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn certificate_rejection_is_a_tls_failure() {
        // The shape the TLS stream reports: the rustls error inside two
        // layers of `io::Error`.
        let cert = std::io::Error::other(std::io::Error::new(
            std::io::ErrorKind::InvalidData,
            rustls::Error::InvalidCertificate(rustls::CertificateError::UnknownIssuer),
        ));
        assert!(is_tls_failure(&cert));
        assert!(is_tls_failure(&rustls::Error::InvalidCertificate(
            rustls::CertificateError::Expired
        )));
        let refused = std::io::Error::from(std::io::ErrorKind::ConnectionRefused);
        assert!(!is_tls_failure(&refused));
    }
}
