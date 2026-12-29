#!/usr/bin/env bash
# Measures one or more server binaries and writes one row per accepted run.
#
#   benchmarks/run.sh OUT.tsv LABEL=SERVER_BINARY[@SHAPE,SHAPE]...
#
# LABEL should name the revision and variant the binary was built from; its checksum is recorded beside it.
#
# Each shape in rates.tsv is offered at its two rates; a server with a list of shapes gets only those. The server runs
# on SERVER_CPUS and the load on LOAD_CPUS, on separate physical cores. Each run has a fresh server. Repeats go round the
# servers and start at a different case each time, so a drift of the machine does not fall on one server or one case.
#
# A run with an error, or below 99 in a hundred of its rate, is not in OUT.tsv: its row goes to OUT.refused.tsv, and the
# exit status is 1.
set -euo pipefail

out=$1
shift
root=$(cd "$(dirname "$0")/.." && pwd)
server_cpus=${SERVER_CPUS:-0-3}
load_cpus=${LOAD_CPUS:-6-11,18-23}
repeats=${REPEATS:-10}
rates=${RATES:-$root/benchmarks/rates.tsv}
refused=${out%.tsv}.refused.tsv
rm -f "${out%.tsv}.held"

cases=()
[ -r "$rates" ]
while read -r shape low high || [ -n "$shape" ]; do
  cases+=("$shape $low")
  [ "$high" = "$low" ] || cases+=("$shape $high")
done < <(tail -n +2 "$rates")
[ "${#cases[@]}" -gt 0 ]

cargo build --locked --quiet --release --manifest-path "$root/benchmarks/load/Cargo.toml"
load=${CARGO_TARGET_DIR:-$root/benchmarks/load/target}/release/a2a-load

{
  echo "date=$(date -u +%FT%TZ)"
  echo "harness=$(git -C "$root" rev-parse HEAD)$(git -C "$root" diff --quiet HEAD || echo +dirty)"
  echo "kernel=$(uname -sr)"
  echo "processor=$(lscpu | sed -n 's/^Model name: *//p')"
  echo "governor=$(cat /sys/devices/system/cpu/cpu0/cpufreq/scaling_governor 2>/dev/null || echo unknown)"
  echo "rustc=$(rustc --version)"
  echo "server_cpus=$server_cpus"
  echo "load_cpus=$load_cpus"
  echo "repeats=$repeats"
  echo "cases=${cases[*]}"
  echo "load_average_before=$(cut -d' ' -f1-3 /proc/loadavg)"
  for server in "$@"; do
    binary=${server#*=}
    echo "server=${server%%=*} shapes=$([[ $binary == *@* ]] && echo "${binary#*@}" || echo all) sha256=$(sha256sum "${binary%@*}" | cut -c1-16)"
  done
} > "${out%.tsv}.env"

printf 'server\trepeat\t%s\n' "$("$load" header)" | tee "$refused" > "$out"
ready=$(mktemp)
trap 'rm -f "$ready"; [ -z "${pid:-}" ] || kill "$pid" 2>/dev/null || true' EXIT
status=0
for ((repeat = 0; repeat < repeats; repeat++)); do
  for ((i = 0; i < ${#cases[@]}; i++)); do
    read -r shape rate <<< "${cases[$(((i + repeat) % ${#cases[@]}))]}"
    for ((s = 0; s < $#; s++)); do
      at=$(((s + repeat) % $# + 1))
      label=${!at%%=*}
      binary=${!at#*=}
      if [[ $binary == *@* && ,${binary#*@}, != *",$shape,"* ]]; then
        continue
      fi
      : > "$ready"
      taskset -c "$server_cpus" "${binary%@*}" > "$ready" &
      pid=$!
      until grep -q '^listening ' "$ready"; do
        kill -0 "$pid"
        sleep 0.02
      done
      address=$(sed -n 's/^listening //p' "$ready")
      to=$out
      row=$(taskset -c "$load_cpus" "$load" "$address" "$shape" "$rate" "$pid") || { to=$refused; status=1; }
      printf '%s\t%s\t%s\n' "$label" "$repeat" "${row:-$shape	$rate	no result}" >> "$to"
      # What the server's store holds at the end of the run.
      printf '%s\t%s\t%s\t%s\t%s\n' "$label" "$repeat" "$shape" "$rate" \
        "$(curl -sf -m 60 "http://$address/held" || echo unknown)" >> "${out%.tsv}.held"
      kill "$pid"
      wait "$pid" 2>/dev/null || true
      pid=
    done
  done
done
{
  echo "load_average_after=$(cut -d' ' -f1-3 /proc/loadavg)"
  echo "finished=$(date -u +%FT%TZ)"
} >> "${out%.tsv}.env"
[ "$status" -ne 0 ] || rm "$refused"
exit "$status"
