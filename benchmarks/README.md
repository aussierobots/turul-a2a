# Load harness

Measures an A2A server under the traffic its clients send, so that two versions of it can be compared.

- `server/`: an in-memory agent, `a2a-bench-server`. It prints `listening ADDRESS`. It runs on the Tokio backend, or on the native one when built with `--features native`. With `A2A_BENCH_TTL_SECS` set it expires finished tasks and old events, which bounds what its in-memory store holds. `run.sh` asks `/held` at the end of each run and writes the answers beside the rows.
- `load/`: the client, `a2a-load`. It is a workspace of its own, so a change to the server's dependencies cannot change it.
- `rates.tsv`: for each shape, the two rates it is offered at. Every server gets the same rates.
- `rates-nodelay.tsv`: higher rates for `stream`, which only a server with `TCP_NODELAY` can carry.
- `run.sh`: runs every case ten times on separate processors and writes one row per run.
- `summary.py`: prints the medians, with the lowest and highest run beside each.

| Shape | One operation |
| --- | --- |
| `card` | Fetch the agent card |
| `get` | Fetch a completed task |
| `list` | List tasks in a store that holds one |
| `send`, `send-jsonrpc` | Blocking send that returns the completed task |
| `stream` | Streaming send with 16 artifacts, read to its last event |
| `cancel` | Cancel a running task, timed from sending the cancel to its CANCELED reply |
| `subscribe` | 64 subscribers of one task that commits an event every 10 ms, timed from each commit to its arrival. Its rate is always 6400: 100 a second for each subscriber |

Requests fall due at a fixed rate on 64 connections, and a latency counts from the moment its request was due. Beside them a probe fetches a task 500 times a second on 4 connections: it shows how the load delays a status request. Two seconds of warm-up are followed by eight measured.

Every reply is checked: that it answers this request, the state and artifacts of a returned task, and the order and number of events in a stream. A run with a wrong reply, or below 99 in a hundred of its rate, is refused and does not reach the results.

The rates were chosen on the released axum server, held to four processors:

- `card`, `get` and `list` use about 40 and 60 in a hundred of them.
- `send` and `send-jsonrpc` use less, about 15 and 30. Every task stays in the in-memory store, and at higher rates its growth stops the server for a third of a second at a time, so runs are refused. The slowest sends show these pauses at the chosen rates too.
- `stream` in `rates.tsv` is what 64 connections carry without `TCP_NODELAY`.
- `cancel` is held down by the 100 ms wait described below.

`server_cpu_percent` is of one processor, so 400 is all of four. `server_cpu_us_per_op` includes the probe's share, and for `cancel` the send that starts the task.

A cancel usually waits one `cancel_handler_poll_interval`, 100 ms by default, so its latency shows that setting before anything else, and 64 connections carry at most about 640 a second.

```bash
cargo build --release -p a2a-bench-server
benchmarks/run.sh results.tsv axum=target/release/a2a-bench-server
benchmarks/summary.py results.tsv
```

A server can be given only some shapes: `LABEL=BINARY@stream,subscribe`. The axum server leaves `TCP_NODELAY` off, which delays each event of a stream; its `nodelay` variant wraps the listener in `axum::serve::ListenerExt::tap_io` and sets the option on every accepted socket, and is otherwise the same.

`summary.py` stops if a run was refused or missing.

`SERVER_CPUS`, `LOAD_CPUS`, `REPEATS` and `RATES` change the defaults, and `A2A_LOAD_MEASURED_SECS` the eight measured seconds. Nothing else may run on the machine meanwhile.

The workspace checks do not cover `load/`: run `cargo fmt`, `cargo clippy --all-targets -- -D warnings` and `cargo test` with `--manifest-path benchmarks/load/Cargo.toml`.
