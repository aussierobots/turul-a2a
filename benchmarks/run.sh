#!/usr/bin/env bash
# Measures one or more server binaries and writes one row per run.
#
#   benchmarks/run.sh OUT.tsv LABEL=SERVER_BINARY...
#
# The server runs on SERVER_CPUS and the load on LOAD_CPUS; keep them on separate physical cores. Each row has a fresh
# server. Repeats go round the servers and start at a different case each time, so a drift of the machine does not fall
# on one server or one case. REPEATS defaults to 5. Any failed row fails the run.
set -euo pipefail

out=$1
shift
root=$(cd "$(dirname "$0")/.." && pwd)
server_cpus=${SERVER_CPUS:?for example 0-3}
load_cpus=${LOAD_CPUS:?for example 6-11,18-23}
repeats=${REPEATS:-5}

# Shape, connections, operations. The operations are chosen to take one to three seconds.
cases=(
  "card 64 300000"
  "get 64 300000"
  "send 1 15000"
  "send 64 60000"
  "send 512 60000"
  "send-jsonrpc 64 60000"
  "stream 1 5000"
  "stream 64 10000"
  "stream 512 10000"
  "cancel 64 1200"
  "subscribe 64 100"
  "subscribe 512 100"
)

cargo build --quiet --release --manifest-path "$root/benchmarks/load/Cargo.toml"
load=${CARGO_TARGET_DIR:-$root/benchmarks/load/target}/release/a2a-load

{
  echo "date=$(date -u +%FT%TZ)"
  echo "harness=$(git -C "$root" rev-parse HEAD)$(git -C "$root" diff --quiet HEAD -- benchmarks || echo +dirty)"
  echo "kernel=$(uname -sr)"
  echo "processor=$(lscpu | sed -n 's/^Model name: *//p')"
  echo "governor=$(cat /sys/devices/system/cpu/cpu0/cpufreq/scaling_governor 2>/dev/null || echo unknown)"
  echo "rustc=$(rustc --version)"
  echo "server_cpus=$server_cpus"
  echo "load_cpus=$load_cpus"
  echo "load_average_before=$(cut -d' ' -f1-3 /proc/loadavg)"
  for server in "$@"; do
    echo "server=$server sha256=$(sha256sum "${server#*=}" | cut -c1-16)"
  done
} > "${out%.tsv}.env"

printf 'server\trepeat\t%s\n' "$("$load" header)" > "$out"
ready=$(mktemp)
trap 'rm -f "$ready"; [ -z "${pid:-}" ] || kill "$pid" 2>/dev/null || true' EXIT
for ((repeat = 0; repeat < repeats; repeat++)); do
  for ((i = 0; i < ${#cases[@]}; i++)); do
    read -r shape connections ops <<< "${cases[$(((i + repeat * 5) % ${#cases[@]}))]}"
    for ((s = 0; s < $#; s++)); do
      at=$(((s + repeat) % $# + 1))
      server=${!at}
      : > "$ready"
      taskset -c "$server_cpus" "${server#*=}" > "$ready" &
      pid=$!
      until grep -q '^listening ' "$ready"; do
        kill -0 "$pid"
        sleep 0.02
      done
      address=$(sed -n 's/^listening //p' "$ready")
      row=$(taskset -c "$load_cpus" "$load" "$address" "$shape" "$connections" "$ops" "$pid")
      printf '%s\t%s\t%s\n' "${server%%=*}" "$repeat" "$row" >> "$out"
      kill "$pid"
      wait "$pid" 2>/dev/null || true
      pid=
    done
  done
done
echo "load_average_after=$(cut -d' ' -f1-3 /proc/loadavg)" >> "${out%.tsv}.env"
