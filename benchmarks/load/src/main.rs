//! Loads an `a2a-bench-server` with one shape of traffic and prints one row.
//!
//! `a2a-load ADDR SHAPE CONNECTIONS OPS SERVER_PID`
//!
//! The number of operations is fixed, so two servers given the same arguments do the same work. Each connection sends
//! its next request when the last is answered. Any reply that fails its check makes the exit status 1.

mod check;

use std::collections::VecDeque;
use std::process::ExitCode;
use std::sync::Arc;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use bytes::Bytes;
use http_body_util::{BodyExt, Full};
use hyper::body::Incoming;
use hyper::client::conn::http1::{self, SendRequest};
use hyper::{Method, Request, Response};
use hyper_util::rt::TokioIo;
use serde_json::{Value, json};
use tokio::net::TcpStream;
use tokio::sync::Barrier;

type Outcome<T> = Result<T, String>;

pub const HEADER: &str = "shape\tconnections\tops\terrors\tseconds\tper_s\tp50_us\tp99_us\tserver_cpu_us_per_op\tserver_peak_kib";

struct Connection {
    sender: SendRequest<Full<Bytes>>,
    host: String,
}

impl Connection {
    async fn open(addr: &str) -> Outcome<Self> {
        let stream = TcpStream::connect(addr).await.map_err(text)?;
        stream.set_nodelay(true).map_err(text)?;
        let (sender, connection) = http1::handshake(TokioIo::new(stream)).await.map_err(text)?;
        tokio::spawn(connection);
        Ok(Self {
            sender,
            host: addr.to_owned(),
        })
    }

    async fn send(&mut self, method: Method, path: &str, body: Option<Value>) -> Outcome<Response<Incoming>> {
        let mut request = Request::builder()
            .method(method)
            .uri(path)
            .header("host", &self.host)
            .header("a2a-version", "1.0");
        if body.is_some() {
            request = request.header("content-type", "application/json");
        }
        let body = body.map(|b| b.to_string()).unwrap_or_default();
        self.sender.ready().await.map_err(text)?;
        let response = self
            .sender
            .send_request(request.body(Full::from(body)).map_err(text)?)
            .await
            .map_err(text)?;
        if response.status() != 200 {
            return Err(format!("{path}: status {}", response.status()));
        }
        Ok(response)
    }

    async fn json(&mut self, method: Method, path: &str, body: Option<Value>) -> Outcome<Value> {
        let body = self.send(method, path, body).await?.into_body();
        let bytes = body.collect().await.map_err(text)?.to_bytes();
        serde_json::from_slice(&bytes).map_err(text)
    }

    /// Starts a task and returns its id without waiting for it to end.
    async fn start(&mut self, nonce: &str, what: &str) -> Outcome<String> {
        let mut request = message(nonce, what);
        request["configuration"] = json!({"returnImmediately": true});
        let reply = self.json(Method::POST, "/message:send", Some(request)).await?;
        reply["task"]["id"]
            .as_str()
            .map(str::to_owned)
            .ok_or_else(|| format!("no task id: {reply}"))
    }
}

/// The events of a server-sent event stream.
struct Events {
    body: Incoming,
    buffer: Vec<u8>,
    ready: VecDeque<Value>,
}

impl Events {
    fn new(response: Response<Incoming>) -> Self {
        Self {
            body: response.into_body(),
            buffer: Vec::new(),
            ready: VecDeque::new(),
        }
    }

    async fn next(&mut self) -> Outcome<Option<Value>> {
        loop {
            if let Some(event) = self.ready.pop_front() {
                return Ok(Some(event));
            }
            let Some(frame) = self.body.frame().await else {
                return Ok(None);
            };
            let Ok(data) = frame.map_err(text)?.into_data() else {
                continue;
            };
            self.buffer.extend_from_slice(&data);
            while let Some(end) = self.buffer.windows(2).position(|w| w == b"\n\n") {
                let block: Vec<u8> = self.buffer.drain(..end + 2).collect();
                let block = String::from_utf8(block).map_err(text)?;
                let data: String = block
                    .lines()
                    .filter_map(|line| line.strip_prefix("data:"))
                    .map(str::trim_start)
                    .collect();
                if !data.is_empty() {
                    self.ready.push_back(serde_json::from_str(&data).map_err(text)?);
                }
            }
        }
    }
}

fn text(error: impl std::fmt::Display) -> String {
    error.to_string()
}

fn message(nonce: &str, what: &str) -> Value {
    json!({"message": {"messageId": nonce, "role": "ROLE_USER", "parts": [{"text": format!("{what} {nonce}")}]}})
}

#[derive(Clone, Copy, PartialEq)]
enum Shape {
    Card,
    Get,
    Send,
    SendJsonRpc,
    Stream,
    Cancel,
    Subscribe,
}

impl Shape {
    fn parse(name: &str) -> Option<Self> {
        Some(match name {
            "card" => Self::Card,
            "get" => Self::Get,
            "send" => Self::Send,
            "send-jsonrpc" => Self::SendJsonRpc,
            "stream" => Self::Stream,
            "cancel" => Self::Cancel,
            "subscribe" => Self::Subscribe,
            _ => return None,
        })
    }

    /// Does one operation and returns the time of the part that is measured.
    async fn operate(self, connection: &mut Connection, nonce: &str, shared: &str) -> Outcome<Duration> {
        let mut began = Instant::now();
        match self {
            Self::Card => {
                let card = connection
                    .json(Method::GET, "/.well-known/agent-card.json", None)
                    .await?;
                if card["name"] != "bench" {
                    return Err(format!("another agent's card: {card}"));
                }
            }
            Self::Get => {
                let task = connection
                    .json(Method::GET, &format!("/tasks/{shared}"), None)
                    .await?;
                check::completed(&task, "shared")?;
            }
            Self::Send => {
                let reply = connection
                    .json(Method::POST, "/message:send", Some(message(nonce, "echo")))
                    .await?;
                check::completed(&reply["task"], nonce)?;
            }
            Self::SendJsonRpc => {
                let request = json!({"jsonrpc": "2.0", "id": nonce, "method": "SendMessage", "params": message(nonce, "echo")});
                let reply = connection.json(Method::POST, "/jsonrpc", Some(request)).await?;
                if reply["id"] != nonce {
                    return Err(format!("another request's reply: {reply}"));
                }
                check::completed(&reply["result"]["task"], nonce)?;
            }
            Self::Stream => {
                let response = connection
                    .send(Method::POST, "/message:stream", Some(message(nonce, "stream")))
                    .await?;
                let mut events = Events::new(response);
                let mut stream = check::Stream::new(nonce);
                while let Some(event) = events.next().await? {
                    stream.event(&event)?;
                }
                stream.finish()?;
            }
            Self::Cancel => {
                let id = connection.start(nonce, "wait").await?;
                began = Instant::now();
                let task = connection
                    .json(Method::POST, &format!("/tasks/{id}:cancel"), None)
                    .await?;
                check::canceled(&task, &id)?;
            }
            Self::Subscribe => unreachable!("measured by `subscribe`"),
        }
        Ok(began.elapsed())
    }
}

/// Processor time the server has used, in microseconds, and its peak resident memory in KiB.
fn server_usage(pid: u32) -> Outcome<(u64, u64)> {
    let stat = std::fs::read_to_string(format!("/proc/{pid}/stat")).map_err(text)?;
    let after_name = stat.rsplit(')').next().unwrap_or_default();
    // `utime` and `stime` are the 14th and 15th fields; the name is the 2nd. A tick is 10 ms on Linux.
    let ticks: u64 = after_name
        .split_whitespace()
        .skip(11)
        .take(2)
        .filter_map(|field| field.parse::<u64>().ok())
        .sum();
    let status = std::fs::read_to_string(format!("/proc/{pid}/status")).map_err(text)?;
    let peak = status
        .lines()
        .find_map(|line| line.strip_prefix("VmHWM:"))
        .and_then(|value| value.split_whitespace().next())
        .and_then(|value| value.parse().ok())
        .ok_or("no VmHWM")?;
    Ok((ticks * 10_000, peak))
}

struct Measured {
    seconds: f64,
    cpu_us: u64,
    peak_kib: u64,
    times: Vec<Duration>,
    errors: usize,
}

/// `connections` clients share `ops` operations, after two unmeasured ones each.
async fn closed_loop(addr: &str, shape: Shape, connections: usize, ops: usize, pid: u32) -> Outcome<Measured> {
    let shared: Arc<str> = {
        let mut connection = Connection::open(addr).await?;
        let reply = connection
            .json(Method::POST, "/message:send", Some(message("shared", "echo")))
            .await?;
        reply["task"]["id"].as_str().ok_or("no shared task")?.into()
    };
    let next = Arc::new(AtomicUsize::new(0));
    let warm = Arc::new(Barrier::new(connections + 1));
    let start = Arc::new(Barrier::new(connections + 1));
    let clients: Vec<_> = (0..connections)
        .map(|client| {
            let (addr, shared) = (addr.to_owned(), Arc::clone(&shared));
            let (next, warm, start) = (Arc::clone(&next), Arc::clone(&warm), Arc::clone(&start));
            tokio::spawn(async move {
                let mut connection = Connection::open(&addr).await;
                for i in 0..2 {
                    if let Ok(open) = &mut connection
                        && let Err(error) = shape.operate(open, &format!("warm-{client}-{i}"), &shared).await
                    {
                        connection = Err(error);
                    }
                }
                // Every client arrives at both barriers, or the rest would wait for ever.
                warm.wait().await;
                start.wait().await;
                let mut connection = connection?;
                let (mut times, mut errors) = (Vec::new(), Vec::new());
                loop {
                    let op = next.fetch_add(1, Ordering::Relaxed);
                    if op >= ops {
                        return Ok::<_, String>((times, errors));
                    }
                    match shape.operate(&mut connection, &format!("op-{op}"), &shared).await {
                        Ok(time) => times.push(time),
                        Err(error) => {
                            errors.push(error);
                            connection = Connection::open(&addr).await?;
                        }
                    }
                }
            })
        })
        .collect();
    warm.wait().await;
    let (cpu_before, _) = server_usage(pid)?;
    let began = Instant::now();
    start.wait().await;
    let (mut times, mut errors) = (Vec::with_capacity(ops), 0);
    for client in clients {
        let (mine, failed) = client.await.map_err(text)??;
        times.extend(mine);
        if let Some(error) = failed.first() {
            eprintln!("{error}");
        }
        errors += failed.len();
    }
    let seconds = began.elapsed().as_secs_f64();
    let (cpu_after, peak_kib) = server_usage(pid)?;
    Ok(Measured {
        seconds,
        cpu_us: cpu_after - cpu_before,
        peak_kib,
        times,
        errors,
    })
}

fn wall_us() -> u64 {
    let now = SystemTime::now().duration_since(UNIX_EPOCH).expect("after 1970");
    u64::try_from(now.as_micros()).expect("fits")
}

/// `connections` subscribers of one task, which commits `ticks` events 10 ms apart. The time is from just before the
/// server commits an event until a subscriber has read it; both read this machine's clock.
async fn subscribe(addr: &str, connections: usize, ticks: usize, pid: u32) -> Outcome<Measured> {
    let id = Connection::open(addr).await?.start(&ticks.to_string(), "tick").await?;
    let subscribed = Arc::new(Barrier::new(connections + 1));
    let clients: Vec<_> = (0..connections)
        .map(|_| {
            let (addr, path) = (addr.to_owned(), format!("/tasks/{id}:subscribe"));
            let subscribed = Arc::clone(&subscribed);
            tokio::spawn(async move {
                let opened = async {
                    let mut connection = Connection::open(&addr).await?;
                    let mut events = Events::new(connection.send(Method::GET, &path, None).await?);
                    let first = events.next().await?.ok_or("no first event")?;
                    if first["task"]["artifacts"].as_array().is_some_and(|a| !a.is_empty()) {
                        return Err("subscribed after the first tick".to_owned());
                    }
                    Ok((connection, events))
                }
                .await;
                subscribed.wait().await;
                let (_connection, mut events) = opened?;
                let mut times = Vec::with_capacity(ticks);
                while let Some(event) = events.next().await? {
                    let Some(stamp) = event["artifactUpdate"]["artifact"]["parts"][0]["text"].as_str() else {
                        continue;
                    };
                    let (tick, sent) = stamp.split_once(':').ok_or("a tick without a stamp")?;
                    if tick != times.len().to_string() {
                        return Err(format!("wanted tick {}, found {tick}", times.len()));
                    }
                    let sent: u64 = sent.parse().map_err(text)?;
                    times.push(Duration::from_micros(wall_us().saturating_sub(sent)));
                }
                if times.len() != ticks {
                    return Err(format!("{} ticks of {ticks}", times.len()));
                }
                Ok(times)
            })
        })
        .collect();
    subscribed.wait().await;
    let (cpu_before, _) = server_usage(pid)?;
    let began = Instant::now();
    let (mut times, mut errors) = (Vec::new(), 0);
    for client in clients {
        match client.await.map_err(text)? {
            Ok(mine) => times.extend(mine),
            Err(error) => {
                eprintln!("{error}");
                errors += ticks;
            }
        }
    }
    let seconds = began.elapsed().as_secs_f64();
    let (cpu_after, peak_kib) = server_usage(pid)?;
    Ok(Measured {
        seconds,
        cpu_us: cpu_after - cpu_before,
        peak_kib,
        times,
        errors,
    })
}

fn quantile(sorted: &[Duration], q: f64) -> u128 {
    let at = ((sorted.len() as f64 * q).ceil() as usize).clamp(1, sorted.len().max(1)) - 1;
    sorted.get(at).map_or(0, Duration::as_micros)
}

#[tokio::main]
async fn main() -> ExitCode {
    let args: Vec<String> = std::env::args().skip(1).collect();
    if args.first().is_some_and(|a| a == "header") {
        println!("{HEADER}");
        return ExitCode::SUCCESS;
    }
    let parsed = (|| {
        let [addr, shape, connections, ops, pid] = args.as_slice() else {
            return None;
        };
        Some((
            addr.clone(),
            (shape.clone(), Shape::parse(shape)?),
            connections.parse::<usize>().ok()?,
            ops.parse::<usize>().ok()?,
            pid.parse::<u32>().ok()?,
        ))
    })();
    let Some((addr, (name, shape), connections, ops, pid)) = parsed else {
        eprintln!("a2a-load ADDR card|get|send|send-jsonrpc|stream|cancel|subscribe CONNECTIONS OPS SERVER_PID");
        return ExitCode::from(2);
    };
    let measured = if shape == Shape::Subscribe {
        subscribe(&addr, connections, ops, pid).await
    } else {
        closed_loop(&addr, shape, connections, ops, pid).await
    };
    let mut m = match measured {
        Ok(measured) => measured,
        Err(error) => {
            eprintln!("{name}: {error}");
            return ExitCode::FAILURE;
        }
    };
    m.times.sort_unstable();
    let done = m.times.len();
    println!(
        "{name}\t{connections}\t{done}\t{}\t{:.3}\t{:.0}\t{}\t{}\t{:.2}\t{}",
        m.errors,
        m.seconds,
        done as f64 / m.seconds,
        quantile(&m.times, 0.5),
        quantile(&m.times, 0.99),
        m.cpu_us as f64 / done.max(1) as f64,
        m.peak_kib,
    );
    if m.errors == 0 && done > 0 {
        ExitCode::SUCCESS
    } else {
        ExitCode::FAILURE
    }
}
