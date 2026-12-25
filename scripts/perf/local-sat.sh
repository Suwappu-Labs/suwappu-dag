#!/usr/bin/env bash
# Local saturation benchmark for the performance loop.
#
# Launches a 4-node loopback devnet, drives it with LOADGENS concurrent
# suwappu-loadgen processes (each opens one connection per validator, so
# the mempool's per-connection 50 tok/s bucket stops being the ceiling),
# then reports committed TPS, end-to-end latency percentiles, round time
# and node CPU cost per committed intent, and appends one row to
# docs/perf/local-history.csv.
#
# Usage:
#   LABEL=baseline ./scripts/perf/local-sat.sh
#   LOADGENS=6 RATE_PER=190 DURATION=30 LABEL=x ./scripts/perf/local-sat.sh
#   LOADGENS=4 CONNS=32 PRESIGN=1 RATE_PER=5000 DURATION=20 LABEL=x ./scripts/perf/local-sat.sh
#     (several connections per generator lift the per-connection mempool
#      rate limit; pre-signing keeps generator CPU out of the window)
#   WAN_DELAY_MS=20 ...   validator links through a 20 ms one-way relay
#   MIN_ROUND_MS=10 GC_DEPTH=3000 ...   responsive rounds (min_round_ms;
#                                       needs >= 30 s of retention)
#   NODE_CORES=0-7 LOADGEN_CORES=8-15 ...   pin the validators and the load
#     generators (taskset cpu lists) so neither steals the other's cycles;
#     NODE_CORES may name one list per validator: "0-1;2-3;4-5;6-7". The
#     delay relay runs with the generators. Pinned rows carry
#     "-pin-n<cores>-l<cores>" in their label. Unset = unpinned, as before.
#   PROFILE_HOOK=cmd ...   run "cmd <node pid>..." when the window opens
#   DRY_RUN=1 ...          check the options, print the plan, start nothing
#
# Requires release binaries:
#   cargo build --release -p suwappu-crypto --bin suwappu-keygen -p suwappu-node --bins
#
# This is a single-host number on a shared box: compare rows against each
# other (same LOADGENS/RATE_PER/DURATION/ROUND_MS), not against a WAN
# testnet.

set -euo pipefail

repo_root=$(cd "$(dirname "${BASH_SOURCE[0]}")/../.." && pwd)
cd "$repo_root"

LOADGENS=${LOADGENS:-4}
RATE_PER=${RATE_PER:-190}
DURATION=${DURATION:-30}
BATCH_SIZE=${BATCH_SIZE:-20}
ROUND_MS=${ROUND_MS:-250}
LABEL=${LABEL:-run}
CONNS=${CONNS:-1}
PRESIGN=${PRESIGN:-0}
PRESIGN_FLAG=""
[ "${PRESIGN}" = "1" ] && PRESIGN_FLAG="--presign"
OUT_DIR=${OUT_DIR:-target/perf-local}
HISTORY=${HISTORY:-docs/perf/local-history.csv}
BASE_PORT=${BASE_PORT:-9300}
PROXY_PORT=${PROXY_PORT:-9500}

NODE_CORES=${NODE_CORES:-}
LOADGEN_CORES=${LOADGEN_CORES:-}
PROFILE_HOOK=${PROFILE_HOOK:-}

# "0-3,8" -> one cpu id per line; fails on anything that is not a cpu list.
expand_cores() {
  local part parts
  [[ "$1" =~ ^[0-9]+(-[0-9]+)?(,[0-9]+(-[0-9]+)?)*$ ]] || return 1
  IFS=, read -ra parts <<< "$1"
  for part in "${parts[@]}"; do seq "${part%-*}" "${part#*-}"; done
}

# One command prefix per validator, one for the generators; empty = unpinned.
node_pin=("" "" "" "")
loadgen_pin=""
if [ -n "${NODE_CORES}${LOADGEN_CORES}" ]; then
  if [ -z "${NODE_CORES}" ] || [ -z "${LOADGEN_CORES}" ]; then
    echo "error: set both NODE_CORES and LOADGEN_CORES (pinning one side leaves the other free to share its cores)" >&2
    exit 2
  fi
  command -v taskset > /dev/null || { echo "error: core pinning needs taskset (util-linux)" >&2; exit 2; }
  IFS=';' read -ra node_sets <<< "${NODE_CORES}"
  case ${#node_sets[@]} in
    1) node_sets=("${node_sets[0]}" "${node_sets[0]}" "${node_sets[0]}" "${node_sets[0]}") ;;
    4) ;;
    *) echo "error: NODE_CORES takes one cpu list, or four separated by ';' (got ${#node_sets[@]})" >&2; exit 2 ;;
  esac
  for set in "${node_sets[@]}" "${LOADGEN_CORES}"; do
    # Each cpu on its own: the kernel accepts a list with some cpus missing
    # and the run would then be narrower than its label says.
    ok=1
    cpus=$(expand_cores "${set}") || ok=0
    for cpu in ${cpus}; do taskset -c "${cpu}" true 2> /dev/null || ok=0; done
    if [ "${ok}" = 0 ] || [ -z "${cpus}" ]; then
      echo "error: '${set}' is not a cpu list this host can run on" >&2
      exit 2
    fi
  done
  shared=$(comm -12 <(for set in "${node_sets[@]}"; do expand_cores "${set}"; done | sort -u) \
    <(expand_cores "${LOADGEN_CORES}" | sort -u) | paste -sd, -)
  if [ -n "${shared}" ]; then
    echo "error: NODE_CORES and LOADGEN_CORES share cpu(s) ${shared}" >&2
    exit 2
  fi
  for i in 0 1 2 3; do node_pin[i]="taskset -c ${node_sets[i]}"; done
  loadgen_pin="taskset -c ${LOADGEN_CORES}"
  pin_label="pin-n${NODE_CORES}-l${LOADGEN_CORES}"
  pin_label=${pin_label//,/+}
  LABEL="${LABEL}-${pin_label//;/_}"
fi

if [ "${DRY_RUN:-0}" = "1" ]; then
  echo "label=${LABEL} loadgens=${LOADGENS} rate_per=${RATE_PER} conns=${CONNS} presign=${PRESIGN} duration=${DURATION}s round_ms=${ROUND_MS} history=${HISTORY}"
  for i in 0 1 2 3; do echo "  ${node_pin[i]:+${node_pin[i]} }suwappu-node v${i}"; done
  echo "  ${loadgen_pin:+${loadgen_pin} }suwappu-loadgen x${LOADGENS}${PROFILE_HOOK:+, profile hook: ${PROFILE_HOOK}}"
  exit 0
fi

for bin in suwappu-keygen suwappu-node suwappu-loadgen; do
  if [ ! -x "target/release/${bin}" ]; then
    echo "error: target/release/${bin} missing; build with:" >&2
    echo "  cargo build --release -p suwappu-crypto --bin suwappu-keygen -p suwappu-node --bins" >&2
    exit 1
  fi
done
export PATH="${repo_root}/target/release:${PATH}"

rm -rf "${OUT_DIR}"
python3 scripts/gen-devnet-genesis.py --num-nodes 4 --out-dir "${OUT_DIR}" > /dev/null 2>&1
mkdir -p "${OUT_DIR}/logs" "${OUT_DIR}/loadgen"
# Responsive rounds need a retention window of at least 30 s in wall-clock
# time (the node refuses to start otherwise): GC_DEPTH sets the manifest's
# gc_depth_rounds, e.g. 3000 for MIN_ROUND_MS=10.
if [ -n "${GC_DEPTH:-}" ]; then
  sed -i "1i gc_depth_rounds = ${GC_DEPTH}" "${OUT_DIR}/genesis.toml"
fi

for i in 0 1 2 3; do
  base=$((BASE_PORT + i * 10))
  {
    echo "self_id = \"v${i}\""
    echo "authority_id = ${i}"
    echo "listen = \"127.0.0.1:${base}\""
    echo "client_listen = \"127.0.0.1:$((base + 1))\""
    echo "round_ms = ${ROUND_MS}"
    [ -n "${MIN_ROUND_MS:-}" ] && echo "min_round_ms = ${MIN_ROUND_MS}"
    echo "checkpoint_cadence_rounds = 1"
    echo "mldsa_secret_key_path = \"${repo_root}/${OUT_DIR}/v${i}/mldsa.sk\""
    echo "bls_secret_key_path = \"${repo_root}/${OUT_DIR}/v${i}/bls.sk\""
    echo "genesis_manifest_path = \"${repo_root}/${OUT_DIR}/genesis.toml\""
    echo "event_log_path = \"${repo_root}/${OUT_DIR}/v${i}/events.ndjson\""
    echo "max_client_connections = ${MAX_CONNS:-1024}"
    echo "client_idle_timeout_ms = 30000"
    echo "client_per_ip_limit = ${PER_IP_LIMIT:-1024}"
    for j in 0 1 2 3; do
      if [ "$j" != "$i" ]; then
        echo "[[peers]]"
        echo "id = \"v${j}\""
        if [ -n "${WAN_DELAY_MS:-}" ]; then
          echo "addr = \"127.0.0.1:$((PROXY_PORT + i * 10 + j))\""
        else
          echo "addr = \"127.0.0.1:$((BASE_PORT + j * 10))\""
        fi
      fi
    done
  } > "${OUT_DIR}/v${i}/node.toml"
done

pids=()
proxy_pid=""
if [ -n "${WAN_DELAY_MS:-}" ]; then
  # Validator-to-validator links through a fixed-delay relay (one port per
  # directed pair); client traffic stays direct.
  pairs=""
  for i in 0 1 2 3; do for j in 0 1 2 3; do
    [ "$i" != "$j" ] && pairs+=" $((PROXY_PORT + i * 10 + j)):$((BASE_PORT + j * 10))"
  done; done
  # shellcheck disable=SC2086  # word splitting intended: prefix and pairs
  ${loadgen_pin} python3 scripts/perf/delay_proxy.py "${WAN_DELAY_MS}" ${pairs} &
  proxy_pid=$!
  sleep 0.5
fi
for i in 0 1 2 3; do
  # shellcheck disable=SC2086  # an empty prefix must vanish
  ${node_pin[i]} suwappu-node --config "${OUT_DIR}/v${i}/node.toml" > "${OUT_DIR}/logs/v${i}.log" 2>&1 &
  pids+=($!)
done
cleanup() { kill "${pids[@]}" ${proxy_pid} 2>/dev/null || true; wait 2>/dev/null || true; }
trap cleanup EXIT

# Warm-up: let the mesh connect and commit a few rounds.
sleep 6

cpu_ticks() {  # utime+stime of each node, space separated
  for p in "${pids[@]}"; do awk '{print $14+$15}' "/proc/${p}/stat"; done | paste -sd' '
}

targets=""
for i in 0 1 2 3; do targets+="127.0.0.1:$((BASE_PORT + i * 10 + 1)),"; done
targets=${targets%,}
lg_pids=()
for k in $(seq 1 "${LOADGENS}"); do
  # shellcheck disable=SC2086  # empty prefix and flag must vanish
  ${loadgen_pin} suwappu-loadgen --targets "${targets}" --rate "${RATE_PER}" --duration "${DURATION}" \
    --batch-size "${BATCH_SIZE}" --seed "$((k * 7919 + $(date +%s)))" \
    --mldsa-secret-key "${OUT_DIR}/v0/mldsa.sk" --mldsa-public-key "${OUT_DIR}/v0/mldsa.pk" \
    --network-id suwappu-devnet-local --conns-per-target "${CONNS}" ${PRESIGN_FLAG} \
    > "${OUT_DIR}/loadgen/${k}.csv" 2> "${OUT_DIR}/loadgen/${k}.err" &
  lg_pids+=($!)
done
# The window opens once every generator has connected (and pre-signed):
# CPU and time are measured from there, never across the signing.
for _ in $(seq 1 600); do
  open=$( (grep -l "window open" "${OUT_DIR}"/loadgen/*.err 2>/dev/null || true) | wc -l)
  [ "${open}" -ge "${LOADGENS}" ] && break
  sleep 0.5
done
cpu_start=$(cpu_ticks)
t_start=$(date +%s%3N)
hook_pid=""
hook_rc=0
if [ -n "${PROFILE_HOOK}" ]; then
  "${PROFILE_HOOK}" "${pids[@]}" &
  hook_pid=$!
fi
wait "${lg_pids[@]}" || true
t_end=$(date +%s%3N)
cpu_end=$(cpu_ticks)
if [ -n "${hook_pid}" ]; then wait "${hook_pid}" || hook_rc=$?; fi
# Drain: let in-flight intents commit.
sleep 4
cleanup
trap - EXIT

python3 scripts/perf/local_report.py \
  --out-dir "${OUT_DIR}" --history "${HISTORY}" --label "${LABEL}" \
  --loadgens "${LOADGENS}" --rate-per "${RATE_PER}" --duration "${DURATION}" \
  --round-ms "${ROUND_MS}" --t-start "${t_start}" --t-end "${t_end}" \
  --cpu-start "${cpu_start}" --cpu-end "${cpu_end}" \
  --sha "$(git rev-parse --short HEAD)$(git diff --quiet || echo '+dirty')"

if [ "${hook_rc}" != 0 ]; then
  echo "error: profile hook exited with ${hook_rc}" >&2
  exit "${hook_rc}"
fi
