//! What a push delivery connects to, and what it trusts there.

use std::net::IpAddr;
use std::sync::{Arc, Mutex};
use std::time::Duration;

use futures::future::BoxFuture;
use turul_a2a::push::delivery::{
    DeliveryReport, PushDeliveryConfig, PushDeliveryWorker, PushDnsResolver, PushTarget,
};
use turul_a2a::push::secret::Secret;
use turul_a2a::push::{GaveUpReason, PushTransport};
use turul_a2a::storage::InMemoryA2aStorage;
use turul_http::hyper::Server;
use turul_http::tls::{TlsListener, rustls};
use turul_http::{Body, Handler, Request, RequestContext, Response};
use turul_rt::net::Net;
use turul_rt_core::BoxFuture as HandlerFuture;
use url::Url;

/// One request as the receiver saw it: the client's port and the path.
type Seen = Arc<Mutex<Vec<(u16, String)>>>;

/// Records each request; `/moved` answers with a redirect. A request that carries
/// `Authorization` is recorded as `+auth`.
#[derive(Clone, Default)]
struct Receiver(Seen);

impl Handler for Receiver {
    fn handle(
        &self,
        request: Request<Body>,
        cx: RequestContext,
    ) -> HandlerFuture<'static, Response<Body>> {
        let path = request.uri().path().to_string();
        let port = cx.remote_addr.map_or(0, |a| a.port());
        let authorised = request.headers().contains_key("authorization");
        self.0
            .lock()
            .expect("lock")
            .push((port, path.clone() + if authorised { "+auth" } else { "" }));
        Box::pin(async move {
            let mut response = Response::new(Body::empty());
            if path == "/moved" {
                *response.status_mut() = http::StatusCode::FOUND;
                response
                    .headers_mut()
                    .insert("location", http::HeaderValue::from_static("/elsewhere"));
            }
            response
        })
    }
}

/// Every name is at the loopback address.
struct Loopback;

impl PushDnsResolver for Loopback {
    fn resolve(&self, _host: &str, _port: u16) -> BoxFuture<'_, Result<Vec<IpAddr>, String>> {
        Box::pin(async { Ok(vec![IpAddr::from([127, 0, 0, 1])]) })
    }
}

fn provider() -> Arc<rustls::crypto::CryptoProvider> {
    Arc::new(rustls::crypto::aws_lc_rs::default_provider())
}

fn worker(roots: rustls::RootCertStore) -> PushDeliveryWorker {
    let tls = rustls::ClientConfig::builder_with_provider(provider())
        .with_safe_default_protocol_versions()
        .expect("versions")
        .with_root_certificates(roots)
        .with_no_client_auth();
    let net = Net::current().expect("a runtime");
    let transport = PushTransport::new(net, Arc::new(tls)).expect("transport");
    let mut config = PushDeliveryConfig::default();
    config.allow_insecure_urls = true;
    config.max_attempts = 3;
    config.backoff_base = Duration::from_millis(1);
    config.backoff_cap = Duration::from_millis(2);
    PushDeliveryWorker::new(
        Arc::new(InMemoryA2aStorage::new()),
        config,
        None,
        "transport-test".into(),
        transport,
    )
    .with_dns_resolver(Arc::new(Loopback))
}

fn target(url: String) -> PushTarget {
    PushTarget {
        tenant: String::new(),
        owner: "anonymous".into(),
        task_id: uuid::Uuid::now_v7().to_string(),
        event_sequence: 1,
        config_id: "cfg".into(),
        url: Url::parse(&url).expect("url"),
        auth_scheme: String::new(),
        auth_credentials: Secret::new(String::new()),
        token: None,
    }
}

async fn listener() -> turul_rt::net::TcpListener {
    let net = Net::current().expect("a runtime");
    net.bind(([127, 0, 0, 1], 0).into()).await.expect("bind")
}

/// A plain receiver, and its port.
async fn plain() -> (Server, u16, Receiver) {
    let receiver = Receiver::default();
    let server = Server::builder()
        .listener(listener().await)
        .handler(receiver.clone())
        .build()
        .expect("server");
    let port = server.local_addr().port();
    (server, port, receiver)
}

#[turul_rt::test(runtime = turul_rt_tokio::Runtime)]
async fn two_deliveries_to_one_host_use_two_connections() {
    let (_server, port, receiver) = plain().await;
    let worker = worker(rustls::RootCertStore::empty());
    for _ in 0..2 {
        let target = target(format!("http://webhook.invalid:{port}/hook"));
        worker.deliver(&target, b"{}").await;
    }
    let seen = receiver.0.lock().expect("lock");
    assert_eq!(seen.len(), 2);
    assert_ne!(seen[0].0, seen[1].0, "one connection was reused");
}

#[turul_rt::test(runtime = turul_rt_tokio::Runtime)]
async fn a_redirect_is_not_followed() {
    let (_server, port, receiver) = plain().await;
    let target = target(format!("http://webhook.invalid:{port}/moved"));
    worker(rustls::RootCertStore::empty())
        .deliver(&target, b"{}")
        .await;
    let paths: Vec<String> = receiver
        .0
        .lock()
        .expect("lock")
        .iter()
        .map(|seen| seen.1.clone())
        .collect();
    assert_eq!(paths, ["/moved"]);
}

#[turul_rt::test(runtime = turul_rt_tokio::Runtime)]
async fn the_certificate_is_checked_against_the_name_and_a_failure_is_final() {
    let made = rcgen::generate_simple_self_signed(vec!["webhook.invalid".to_string()])
        .expect("certificate");
    let certificate = made.cert.der().clone();
    let key = rustls::pki_types::PrivatePkcs8KeyDer::from(made.signing_key.serialize_der());
    let server_tls = rustls::ServerConfig::builder_with_provider(provider())
        .with_safe_default_protocol_versions()
        .expect("versions")
        .with_no_client_auth()
        .with_single_cert(vec![certificate.clone()], key.into())
        .expect("server config");
    let receiver = Receiver::default();
    let server = Server::builder()
        .listener(TlsListener::new(listener().await, Arc::new(server_tls)).expect("tls"))
        .handler(receiver.clone())
        .build()
        .expect("server");
    let port = server.local_addr().port();
    let mut roots = rustls::RootCertStore::empty();
    roots.add(certificate).expect("root");
    let worker = worker(roots);

    let named = target(format!("https://webhook.invalid:{port}/hook"));
    assert_eq!(
        worker.deliver(&named, b"{}").await,
        DeliveryReport::Succeeded(200)
    );

    // The same address under another name: the certificate is not for it, and no retry helps.
    let other = target(format!("https://other.invalid:{port}/hook"));
    assert_eq!(
        worker.deliver(&other, b"{}").await,
        DeliveryReport::GaveUp(GaveUpReason::TlsRejected)
    );
    assert_eq!(receiver.0.lock().expect("lock").len(), 1);
}

#[turul_rt::test(runtime = turul_rt_tokio::Runtime)]
async fn credentials_in_the_url_are_not_sent() {
    let (_server, port, receiver) = plain().await;
    let target = target(format!("http://user:secret@webhook.invalid:{port}/hook"));
    let report = worker(rustls::RootCertStore::empty())
        .deliver(&target, b"{}")
        .await;
    assert_eq!(report, DeliveryReport::Succeeded(200));
    assert_eq!(receiver.0.lock().expect("lock")[0].1, "/hook");
}

/// An `https` delivery to a receiver that does `answer` with each connection, and how many
/// connections it was offered.
async fn deliver_to(answer: &'static [u8]) -> (DeliveryReport, usize) {
    let listener = std::net::TcpListener::bind("127.0.0.1:0").expect("bind");
    let port = listener.local_addr().expect("address").port();
    let accepted = Arc::new(Mutex::new(0));
    let count = accepted.clone();
    std::thread::spawn(move || {
        for stream in listener.incoming().flatten() {
            use std::io::{Read, Write};
            let mut stream = stream;
            *count.lock().expect("lock") += 1;
            // Read the greeting, answer it, and close.
            let _ = stream.read(&mut [0; 4096]);
            let _ = stream.write_all(answer);
        }
    });
    let report = worker(rustls::RootCertStore::empty())
        .deliver(
            &target(format!("https://webhook.invalid:{port}/hook")),
            b"{}",
        )
        .await;
    let accepted = *accepted.lock().expect("lock");
    (report, accepted)
}

#[turul_rt::test(runtime = turul_rt_tokio::Runtime)]
async fn a_connection_lost_in_the_handshake_is_retried() {
    let (report, accepted) = deliver_to(b"").await;
    assert_eq!(
        report,
        DeliveryReport::GaveUp(GaveUpReason::MaxAttemptsExhausted)
    );
    assert_eq!(accepted, 3);
}

#[turul_rt::test(runtime = turul_rt_tokio::Runtime)]
async fn a_receiver_that_does_not_speak_tls_is_not_retried() {
    let (report, accepted) = deliver_to(b"HTTP/1.1 400 Bad Request\r\n\r\n").await;
    assert_eq!(report, DeliveryReport::GaveUp(GaveUpReason::TlsRejected));
    assert_eq!(accepted, 1);
}
