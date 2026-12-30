//! Offers an `a2a-bench-server` one shape of traffic at a fixed rate and prints one row.
//!
//! `a2a-load ADDR SHAPE RATE SERVER_PID`
//!
//! Requests fall due at even intervals, whether or not earlier ones were answered, and go out on 64 connections. A
//! latency counts from the moment its request was due, so a server that falls behind cannot hide it. Beside them a probe
//! reads one task's status 500 times a second on 4 connections. Two seconds of warm-up are followed by eight measured.
//!
//! Any reply that fails its check, or a rate that is not reached, makes the exit status 1.

mod check;

use std::collections::VecDeque;
use std::process::ExitCode;
use std::sync::Arc;
use std::sync::LazyLock;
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
use tokio::sync::Semaphore;

type Outcome<T> = Result<T, String>;

const HEADER: &str = "shape	rate	errors	achieved	p50_us	p99_us	probe_achieved	probe_p50_us	probe_p99_us	server_cpu_percent	server_cpu_us_per_op	server_peak_kib";

const CONNECTIONS: usize = 64;
const PROBE_CONNECTIONS: usize = 4;
const PROBE_RATE: u32 = 500;
const WARM_UP: Duration = Duration::from_secs(2);
/// Eight seconds, or `A2A_LOAD_MEASURED_SECS`, which changes how much the server's store holds at a given
/// rate. `subscribe` is timed for eight seconds of ticks and needs the default.
static MEASURED: LazyLock<Duration> = LazyLock::new(|| {
    Duration::from_secs(
        std::env::var("A2A_LOAD_MEASURED_SECS")
            .ok()
            .and_then(|s| s.parse().ok())
            .unwrap_or(8),
    )
});
/// An operation that takes longer is an error, so a server that hangs ends the run.
const LIMIT: Duration = Duration::from_secs(10);
/// Events of the task that `subscribe` follows. The server waits two seconds and then commits one every 10 ms, so the last
/// comes after the measured time, in which every subscriber gets a hundred a second.
const TICKS: usize = 900;
/// The whole run, set-up included.
const RUN_LIMIT: Duration = Duration::from_secs(60);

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

    async fn send(
        &mut self,
        method: Method,
        path: &str,
        body: Option<Value>,
    ) -> Outcome<Response<Incoming>> {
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
        let reply = self
            .json(Method::POST, "/message:send", Some(request))
            .await?;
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
                    self.ready
                        .push_back(serde_json::from_str(&data).map_err(text)?);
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
    List,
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
            "list" => Self::List,
            "send" => Self::Send,
            "send-jsonrpc" => Self::SendJsonRpc,
            "stream" => Self::Stream,
            "cancel" => Self::Cancel,
            "subscribe" => Self::Subscribe,
            _ => return None,
        })
    }

    /// Does one operation that fell due at `due` and returns the time from then. `Cancel` has to start a task first and
    /// counts from sending the cancel.
    async fn operate(
        self,
        connection: &mut Connection,
        nonce: &str,
        shared: &str,
        due: Instant,
    ) -> Outcome<Duration> {
        let mut began = due;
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
                if task["id"] != shared {
                    return Err(format!("another task: {task}"));
                }
            }
            Self::List => {
                let page = connection
                    .json(Method::GET, "/tasks?pageSize=10", None)
                    .await?;
                if page["tasks"][0]["id"] != shared {
                    return Err(format!("another list: {page}"));
                }
            }
            Self::Send => {
                let reply = connection
                    .json(Method::POST, "/message:send", Some(message(nonce, "echo")))
                    .await?;
                check::completed(&reply["task"], nonce)?;
            }
            Self::SendJsonRpc => {
                let request = json!({"jsonrpc": "2.0", "id": nonce, "method": "SendMessage", "params": message(nonce, "echo")});
                let reply = connection
                    .json(Method::POST, "/jsonrpc", Some(request))
                    .await?;
                if reply["id"] != nonce {
                    return Err(format!("another request's reply: {reply}"));
                }
                check::completed(&reply["result"]["task"], nonce)?;
            }
            Self::Stream => {
                let response = connection
                    .send(
                        Method::POST,
                        "/message:stream",
                        Some(message(nonce, "stream")),
                    )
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

/// What a stream of operations came to.
#[derive(Default)]
struct Offered {
    /// Latencies of the operations that fell due in the measured time.
    times: Vec<Duration>,
    /// Operations that ended in the measured time.
    ended: usize,
    errors: usize,
}

impl Offered {
    fn add(&mut self, other: Self) {
        self.times.extend(other.times);
        self.ended += other.ended;
        self.errors += other.errors;
    }

    fn per_second(&self) -> f64 {
        self.ended as f64 / MEASURED.as_secs_f64()
    }

    /// Whether something was measured, at 99 in a hundred of `rate` or more.
    fn reached(&self, rate: u32) -> bool {
        !self.times.is_empty() && self.per_second() >= f64::from(rate) * 0.99
    }
}

/// Waits without the runtime's timer, whose steps of a millisecond would be counted as latency.
fn wait_until(due: Instant) {
    const SPIN: Duration = Duration::from_micros(200);
    if let Some(sleep) = due
        .saturating_duration_since(Instant::now())
        .checked_sub(SPIN)
    {
        std::thread::sleep(sleep);
    }
    while Instant::now() < due {
        std::hint::spin_loop();
    }
}

/// Offers `rate` operations a second from `start`, on connections that are already open.
async fn offer(
    addr: &str,
    shape: Shape,
    rate: u32,
    mut open: Vec<Connection>,
    shared: Arc<str>,
    start: Instant,
) -> Outcome<Offered> {
    let ops = usize::try_from(u64::from(rate) * (WARM_UP + *MEASURED).as_secs()).map_err(text)?;
    let due = move |op: usize| start + Duration::from_secs_f64(op as f64 / f64::from(rate));
    let permits = Arc::new(Semaphore::new(0));
    let next = Arc::new(AtomicUsize::new(0));
    let pacer = {
        let (permits, connections) = (Arc::clone(&permits), open.len());
        std::thread::spawn(move || {
            for op in 0..ops {
                wait_until(due(op));
                permits.add_permits(1);
            }
            // One more for each connection, to end it.
            permits.add_permits(connections);
        })
    };
    let clients: Vec<_> = open
        .drain(..)
        .map(|mut connection| {
            let (addr, shared) = (addr.to_owned(), Arc::clone(&shared));
            let (permits, next) = (Arc::clone(&permits), Arc::clone(&next));
            tokio::spawn(async move {
                let measured = start + WARM_UP..start + WARM_UP + *MEASURED;
                let mut mine = Offered::default();
                loop {
                    permits.acquire().await.map_err(text)?.forget();
                    let op = next.fetch_add(1, Ordering::Relaxed);
                    if op >= ops {
                        return Ok::<_, String>(mine);
                    }
                    let due = due(op);
                    let nonce = format!("op-{op}");
                    let outcome = tokio::time::timeout(
                        LIMIT,
                        shape.operate(&mut connection, &nonce, &shared, due),
                    )
                    .await
                    .unwrap_or_else(|_| Err(format!("{nonce}: no answer in {LIMIT:?}")));
                    match outcome {
                        Ok(time) => {
                            mine.ended += usize::from(measured.contains(&Instant::now()));
                            if measured.contains(&due) {
                                mine.times.push(time);
                            }
                        }
                        Err(error) => {
                            if mine.errors == 0 {
                                eprintln!("{error}");
                            }
                            mine.errors += 1;
                            connection = Connection::open(&addr).await?;
                        }
                    }
                }
            })
        })
        .collect();
    let mut all = Offered::default();
    for client in clients {
        all.add(client.await.map_err(text)??);
    }
    pacer.join().map_err(|_| "the pacer panicked")?;
    Ok(all)
}

async fn open(addr: &str, connections: usize) -> Outcome<Vec<Connection>> {
    let mut open = Vec::with_capacity(connections);
    for _ in 0..connections {
        open.push(Connection::open(addr).await?);
    }
    Ok(open)
}

/// Processor time the server uses in the measured time, and its peak memory at the end of it.
async fn watch(pid: u32, start: Instant) -> Outcome<(u64, u64)> {
    tokio::time::sleep_until((start + WARM_UP).into()).await;
    let (before, _) = server_usage(pid)?;
    tokio::time::sleep_until((start + WARM_UP + *MEASURED).into()).await;
    let (after, peak_kib) = server_usage(pid)?;
    Ok((after - before, peak_kib))
}

fn wall_us() -> u64 {
    let now = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .expect("after 1970");
    u64::try_from(now.as_micros()).expect("fits")
}

/// `CONNECTIONS` subscribers of one task, which commits `TICKS` events. The time is from just before the server commits an
/// event until a subscriber has read it; both read this machine's clock.
async fn subscribe(addr: &str, start: Instant) -> Outcome<Offered> {
    let id = Connection::open(addr)
        .await?
        .start(&TICKS.to_string(), "tick")
        .await?;
    let clients: Vec<_> = (0..CONNECTIONS)
        .map(|_| {
            let (addr, path) = (addr.to_owned(), format!("/tasks/{id}:subscribe"));
            tokio::spawn(async move {
                let measured = start + WARM_UP..start + WARM_UP + *MEASURED;
                let mut connection = Connection::open(&addr).await?;
                let mut events = Events::new(connection.send(Method::GET, &path, None).await?);
                let first = events.next().await?.ok_or("no first event")?;
                if first["task"]["artifacts"]
                    .as_array()
                    .is_some_and(|a| !a.is_empty())
                {
                    return Err("subscribed after the first tick".to_owned());
                }
                let (mut mine, mut seen, mut completed) = (Offered::default(), 0, false);
                while let Some(event) = events.next().await? {
                    if event["statusUpdate"]["status"]["state"] == "TASK_STATE_COMPLETED" {
                        completed = true;
                    }
                    let Some(stamp) =
                        event["artifactUpdate"]["artifact"]["parts"][0]["text"].as_str()
                    else {
                        continue;
                    };
                    let (tick, sent) = stamp.split_once(':').ok_or("a tick without a stamp")?;
                    if tick != seen.to_string() {
                        return Err(format!("wanted tick {seen}, found {tick}"));
                    }
                    seen += 1;
                    let sent: u64 = sent.parse().map_err(text)?;
                    let taken = wall_us()
                        .checked_sub(sent)
                        .ok_or("the clock was set back")?;
                    if measured.contains(&Instant::now()) {
                        mine.ended += 1;
                        mine.times.push(Duration::from_micros(taken));
                    }
                }
                if seen != TICKS || !completed {
                    return Err(format!("{seen} ticks of {TICKS}, completed: {completed}"));
                }
                Ok(mine)
            })
        })
        .collect();
    let mut all = Offered::default();
    for client in clients {
        match client.await.map_err(text)? {
            Ok(mine) => all.add(mine),
            Err(error) => {
                eprintln!("{error}");
                all.errors += 1;
            }
        }
    }
    Ok(all)
}

fn quantile(sorted: &[Duration], q: f64) -> u128 {
    let at = ((sorted.len() as f64 * q).ceil() as usize).clamp(1, sorted.len().max(1)) - 1;
    sorted.get(at).map_or(0, Duration::as_micros)
}

/// Runs the shape and the probe side by side and prints the row. Returns whether it can count as a measurement.
async fn run(addr: &str, name: &str, shape: Shape, rate: u32, pid: u32) -> Outcome<bool> {
    let shared: Arc<str> = {
        let reply = Connection::open(addr)
            .await?
            .json(
                Method::POST,
                "/message:send",
                Some(message("shared", "echo")),
            )
            .await?;
        reply["task"]["id"].as_str().ok_or("no shared task")?.into()
    };
    let connections = if shape == Shape::Subscribe {
        Vec::new()
    } else {
        open(addr, CONNECTIONS).await?
    };
    let probes = open(addr, PROBE_CONNECTIONS).await?;
    let start = Instant::now() + Duration::from_millis(50);
    let load = async {
        if shape == Shape::Subscribe {
            subscribe(addr, start).await
        } else {
            offer(addr, shape, rate, connections, Arc::clone(&shared), start).await
        }
    };
    let probe = offer(
        addr,
        Shape::Get,
        PROBE_RATE,
        probes,
        Arc::clone(&shared),
        start,
    );
    let (load, probe, usage) = tokio::join!(load, probe, watch(pid, start));
    let (mut load, mut probe, (cpu_us, peak_kib)) = (load?, probe?, usage?);
    load.times.sort_unstable();
    probe.times.sort_unstable();
    let errors = load.errors + probe.errors;
    println!(
        "{name}\t{rate}\t{errors}\t{:.0}\t{}\t{}\t{:.0}\t{}\t{}\t{:.1}\t{:.2}\t{peak_kib}",
        load.per_second(),
        quantile(&load.times, 0.5),
        quantile(&load.times, 0.99),
        probe.per_second(),
        quantile(&probe.times, 0.5),
        quantile(&probe.times, 0.99),
        // Of one processor, so a server held to four reaches 400.
        cpu_us as f64 / MEASURED.as_micros() as f64 * 100.0,
        cpu_us as f64 / load.ended.max(1) as f64,
    );
    let accepted = errors == 0 && load.reached(rate) && probe.reached(PROBE_RATE);
    if !accepted {
        eprintln!("{name}: refused: {errors} errors, or a rate that was not reached");
    }
    Ok(accepted)
}

// Fewer workers than the processors it is given: the pacers spin on two of them at high rates.
#[tokio::main(worker_threads = 8)]
async fn main() -> ExitCode {
    let args: Vec<String> = std::env::args().skip(1).collect();
    if args.first().is_some_and(|a| a == "header") {
        println!("{HEADER}");
        return ExitCode::SUCCESS;
    }
    let parsed = (|| {
        let [addr, shape, rate, pid] = args.as_slice() else {
            return None;
        };
        let rate = rate.parse::<u32>().ok().filter(|rate| *rate > 0)?;
        Some((
            addr,
            shape,
            Shape::parse(shape)?,
            rate,
            pid.parse::<u32>().ok()?,
        ))
    })();
    let Some((addr, name, shape, rate, pid)) = parsed else {
        eprintln!(
            "a2a-load ADDR card|get|list|send|send-jsonrpc|stream|cancel|subscribe RATE SERVER_PID"
        );
        return ExitCode::from(2);
    };
    let row = tokio::time::timeout(RUN_LIMIT, run(addr, name, shape, rate, pid));
    match row
        .await
        .unwrap_or_else(|_| Err(format!("not done in {RUN_LIMIT:?}")))
    {
        Ok(true) => ExitCode::SUCCESS,
        Ok(false) => ExitCode::FAILURE,
        Err(error) => {
            eprintln!("{name}: {error}");
            ExitCode::FAILURE
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn ended(ended: usize) -> Offered {
        Offered {
            times: vec![Duration::from_micros(1)],
            ended,
            errors: 0,
        }
    }

    #[test]
    fn a_rate_is_reached_at_99_in_a_hundred() {
        assert!(ended(7920).reached(1000));
        assert!(!ended(7919).reached(1000));
    }

    #[test]
    fn a_run_without_a_measurement_is_refused() {
        assert!(!Offered::default().reached(0));
    }
}
