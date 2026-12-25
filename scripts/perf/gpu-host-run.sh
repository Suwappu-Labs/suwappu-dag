#!/usr/bin/env bash
# The whole measurement plan for a machine with a GPU, in one command:
#
#   1 inventory   what the hardware is
#   2 build       release binaries, offline
#   3 saturation  the saturation and overload runs of docs/perf, with the
#                 validators and the load generators on separate cores
#   4 profile     ML-DSA-65 verification share -> is GPU offload worth it
#   5 gpu         SP1 proving on CUDA (skipped, with the reason, if none)
#
# Usage:
#   scripts/perf/gpu-host-run.sh              run what is not done yet
#   scripts/perf/gpu-host-run.sh --check      prerequisites only
#   scripts/perf/gpu-host-run.sh --dry-run    print the plan, run nothing
#   HOST_LABEL=rtx4090 scripts/perf/gpu-host-run.sh
#
# Results go to docs/perf/<HOST_LABEL>/. Re-running continues: a finished
# step is skipped for the same commit (and local diff); a saturation run is
# counted from the rows already in that directory's local-history.csv.
#
# It installs nothing. A missing prerequisite is listed with the command
# that provides it, and the script exits 1 before measuring anything. It
# uses the loopback interface only: cargo runs offline, and the prover's
# HTTP clients are pointed at a closed local port, so a missing download
# fails instead of happening. No proving network, no paid service.
#
# Options (environment):
#   HOST_LABEL     results directory (default: host name)
#   NODE_CORES, LOADGEN_CORES   override the automatic split (whole
#                  physical cores, half each)
#   RATES          offered TPS list (default "14400 28800 46000 69120 92160 138240")
#   REPEATS        runs per rate (default 2)
#   THRESHOLD_PCT, VERIFY_US    see profile-verify-share.sh
#   PROVE_ITEMS    reserve items per proof (default "3 1000 10000")
#   SKIP_GPU=1     leave step 5 out
#
# There is no DID prover to benchmark. DAG-S17's "DID STARK pipeline"
# (crates/suwappu-ltp/src/did_stark.rs) is Phase 1: `prove_rotation` makes
# an ML-DSA-65 signature and leaves `fri_proof` empty; no guest program
# exists. The one real SP1 circuit in the repo is the reserve-coverage
# proof (zkvm/), so step 5 measures that and says so. Its times do not
# predict a DID circuit, which would verify ML-DSA inside the zkVM.

set -euo pipefail

repo_root=$(cd "$(dirname "${BASH_SOURCE[0]}")/../.." && pwd)
cd "$repo_root"

mode=run
case "${1:-}" in
  "") ;;
  --check) mode=check ;;
  --dry-run) mode=dry-run ;;
  -h | --help) sed -n '2,/^set -euo/p' "${BASH_SOURCE[0]}" | sed '$d; s/^# \{0,1\}//'; exit 0 ;;
  *) echo "error: unknown argument '$1' (try --help)" >&2; exit 2 ;;
esac

HOST_LABEL=${HOST_LABEL:-$(uname -n | cut -d. -f1)}
[[ "${HOST_LABEL}" =~ ^[A-Za-z0-9][A-Za-z0-9._-]*$ ]] ||
  { echo "error: HOST_LABEL '${HOST_LABEL}' must be letters, digits, dot, dash, underscore" >&2; exit 2; }
RATES=${RATES:-14400 28800 46000 69120 92160 138240}
REPEATS=${REPEATS:-2}
PROVE_ITEMS=${PROVE_ITEMS:-3 1000 10000}
for n in ${RATES} ${PROVE_ITEMS} "${REPEATS}"; do
  [[ "${n}" =~ ^[1-9][0-9]*$ ]] || { echo "error: '${n}' is not a positive whole number" >&2; exit 2; }
done
out="docs/perf/${HOST_LABEL}"
stamps="target/gpu-host-run/${HOST_LABEL}"
history="${out}/local-history.csv"
host_manifest=zkvm/reserve-coverage-host/Cargo.toml
host_lock=zkvm/reserve-coverage-host/Cargo.lock
gpu_server="${HOME}/.sp1/bin/sp1-gpu-server"
loadgens=4
duration=20

# rustup would otherwise install the pinned toolchain on first use; naming
# it also keeps rustup from adding the components rust-toolchain.toml lists.
toolchain=$(sed -n 's/^channel *= *"\(.*\)"/\1/p' rust-toolchain.toml)
export RUSTUP_AUTO_INSTALL=0 RUSTUP_TOOLCHAIN="${toolchain}" CARGO_NET_OFFLINE=true

step() { printf '\n== %s\n' "$*"; }
gpu_present() { command -v nvidia-smi > /dev/null && [ -n "$(nvidia-smi -L 2> /dev/null)" ]; }
want_gpu() { [ "${SKIP_GPU:-0}" != 1 ] && gpu_present; }

# Validators on the first half of the physical cores, generators on the
# rest; SMT siblings stay on one side.
if [ -z "${NODE_CORES:-}${LOADGEN_CORES:-}" ]; then
  split=$(python3 - <<'PY'
import collections, os, subprocess
ok = os.sched_getaffinity(0)
cores = collections.OrderedDict()
try:
    for line in subprocess.run(["lscpu", "-p=CPU,CORE,SOCKET"], capture_output=True, text=True, check=True).stdout.splitlines():
        if not line.startswith("#"):
            cpu, core, socket = line.split(",")[:3]
            if int(cpu) in ok:
                cores.setdefault((socket, core), []).append(int(cpu))
except (OSError, subprocess.CalledProcessError, ValueError):
    cores = collections.OrderedDict((c, [c]) for c in sorted(ok))
sets = list(cores.values())
half = (len(sets) + 1) // 2
if len(sets) >= 2:
    print(*(",".join(map(str, sorted(c for s in part for c in s))) for part in (sets[:half], sets[half:])))
PY
  ) || split=""
  read -r NODE_CORES LOADGEN_CORES <<< "${split}" || true
fi
export NODE_CORES LOADGEN_CORES

# ---- prerequisites: collect everything missing, then say it once -------
missing=()
need() { missing+=("$1"$'\n'"      $2"); }
check_prereqs() {
  local c v sp1
  for c in git python3 awk taskset lscpu; do
    command -v "$c" > /dev/null || need "$c" "install it from your distribution (util-linux has taskset and lscpu)"
  done
  for c in cc make perl; do
    command -v "$c" > /dev/null || need "$c" "needed to compile blst, PQClean and the vendored OpenSSL"
  done
  [ -n "${NODE_CORES}" ] && [ -n "${LOADGEN_CORES}" ] ||
    need "two physical cores" "validators and generators need separate cores; or set NODE_CORES and LOADGEN_CORES"

  local rust_ok=0
  if ! command -v cargo > /dev/null; then
    need "Rust ${toolchain}" "https://rustup.rs, then: rustup toolchain install ${toolchain}"
  elif v=$(rustc --version 2> /dev/null) && [[ "$v" == "rustc ${toolchain} "* ]]; then
    rust_ok=1
  else
    need "Rust ${toolchain} (pinned by rust-toolchain.toml)" "rustup toolchain install ${toolchain}"
  fi
  if [ "${rust_ok}" = 1 ]; then
    local triple
    triple=$(rustc -vV | sed -n 's/^host: //p')
    cargo metadata --offline --locked --filter-platform "${triple}" --format-version 1 > /dev/null 2>&1 ||
      need "workspace dependencies in the local cargo cache" "cargo fetch --locked   (suwappu-db is a private repository: git must be able to read it)"
    if want_gpu; then
      cargo metadata --offline --manifest-path "${host_manifest}" --features cuda \
        --filter-platform "${triple}" --format-version 1 > /dev/null 2>&1 ||
        need "SP1 host dependencies in the local cargo cache" "cargo fetch --manifest-path ${host_manifest}"
    fi
  fi

  if want_gpu; then
    sp1=$(sp1_version)
    if [ -z "${sp1}" ]; then
      need "${host_lock}" "written by the cargo fetch of ${host_manifest}; it fixes the SP1 version"
    elif [ ! -x "${gpu_server}" ]; then
      need "sp1-gpu-server ${sp1} at ${gpu_server}" "from the SP1 release v${sp1} (asset sp1_gpu_server_v${sp1}_x86_64.tar.gz); checked here because the SDK would download it by itself"
    elif ! server_matches "${sp1}"; then
      need "sp1-gpu-server ${sp1} (found: $("${gpu_server}" --version 2>&1 | head -1))" "the SDK would replace it with the v${sp1} release; put that version at ${gpu_server}"
    fi
  fi
}
sp1_version() {
  [ -f "${host_lock}" ] || return 0
  awk '/^name = "sp1-cuda"$/ {hit = 1; next} hit && /^version/ {gsub(/"/, "", $3); print $3; exit}' "${host_lock}"
}
server_matches() {
  local v
  v=$("${gpu_server}" --version 2> /dev/null | tr -d '[:space:]')
  [ "${v#v}" = "$1" ]
}

gpu_reason() {
  if [ "${SKIP_GPU:-0}" = 1 ]; then echo "SKIP_GPU=1"
  elif ! command -v nvidia-smi > /dev/null; then echo "no nvidia-smi: no NVIDIA driver on this host, and SP1 proves on CUDA only"
  else echo "nvidia-smi lists no GPU, and SP1 proves on CUDA only"; fi
}

rate_run() {  # rate_run <offered tps>: one pinned run through local-sat.sh
  local rate=$1 per=$(($1 / loadgens))
  # The mempool refills 50 intents/s per connection and there are four
  # validators; a quarter more connections than that needs keeps the
  # limiter out of the way. (The history does not record the CONNS of the
  # unpinned runs.)
  local conns=$(((per * 5 / 4 + 199) / 200))
  env LABEL="presign-${rate}-50ms" LOADGENS="${loadgens}" RATE_PER="${per}" CONNS="${conns}" \
    PRESIGN=1 DURATION="${duration}" ROUND_MS=50 HISTORY="${history}" scripts/perf/local-sat.sh
}
run_label() { DRY_RUN=1 rate_run "$1" | sed -n 's/^label=\([^ ]*\) .*/\1/p'; }
sha() { echo "$(git rev-parse --short HEAD)$(git diff --quiet || echo '+dirty')"; }
rows_done() {  # rows of this label measured at this commit
  [ -f "${history}" ] || { echo 0; return; }
  awk -F, -v l="$1" -v s="$(sha)" '$2 == l && $3 == s {n++} END {print n + 0}' "${history}"
}
# A pre-signed intent holds about 4 KB in the generator.
presign_fits() {
  local need_kb=$(($1 * duration * 4)) avail
  avail=$(awk '/^MemAvailable/ {print $2}' /proc/meminfo)
  [ "$((need_kb * 2))" -le "${avail}" ]
}

check_prereqs
if [ "${mode}" = dry-run ]; then
  step "plan for ${HOST_LABEL} (results in ${out}/)"
  echo "validators on cpus ${NODE_CORES:-none}, load generators on ${LOADGEN_CORES:-none}"
  echo "1 inventory"
  echo "2 build: cargo build --release --offline --locked"
  for r in ${RATES}; do
    presign_fits "${r}" && note="" || note="  SKIPPED here: pre-signing needs over half the free memory"
    [ -n "${NODE_CORES}" ] && [ -n "${LOADGEN_CORES}" ] && label=$(run_label "${r}") || label="presign-${r}-50ms"
    echo "3 saturation: ${label}, $(rows_done "${label}")/${REPEATS} done${note}"
  done
  echo "4 profile: verification share at the highest rate that commits >= 99%"
  if want_gpu; then echo "5 gpu: reserve-coverage proof, items ${PROVE_ITEMS} (no DID prover exists)"
  else echo "5 gpu: skipped: $(gpu_reason)"; fi
fi
if [ "${#missing[@]}" -gt 0 ]; then
  echo >&2
  echo "missing prerequisites (nothing was installed):" >&2
  printf '  - %s\n' "${missing[@]}" >&2
  exit 1
fi
[ "${mode}" = run ] || { echo "prerequisites: ok"; exit 0; }

# ---- steps -------------------------------------------------------------
mkdir -p "${out}" "${stamps}"
rev="$(git rev-parse HEAD)-$(git diff HEAD | git hash-object --stdin | cut -c1-12)"
finished() { [ "$(cat "${stamps}/$1" 2> /dev/null)" = "${rev}" ] && echo "$1: already done for this commit"; }
finish() { echo "${rev}" > "${stamps}/$1"; }

step "1 inventory"
if ! finished inventory; then
  {
    echo "date: $(date -u +%Y-%m-%dT%H:%M:%SZ)"
    echo "commit: $(sha)"
    echo "kernel: $(uname -srm)"
    lscpu | grep -E '^(Architecture|CPU\(s\)|Model name|Thread|Core|Socket|CPU max MHz|L[123]|NUMA node\(s\))'
    echo "avx2: $(grep -qw avx2 /proc/cpuinfo && echo yes || echo no)"
    awk '/^MemTotal/ {printf "memory: %.1f GiB\n", $2 / 1048576}' /proc/meminfo
    echo "governor: $(cat /sys/devices/system/cpu/cpu0/cpufreq/scaling_governor 2> /dev/null || echo unknown)"
    echo "rust: $(rustc --version)"
    echo "node cpus: ${NODE_CORES}"
    echo "loadgen cpus: ${LOADGEN_CORES}"
    if gpu_present; then
      nvidia-smi --query-gpu=index,name,memory.total,driver_version,power.limit --format=csv
    else
      echo "gpu: $(SKIP_GPU=0 gpu_reason)"
    fi
  } | tee "${out}/inventory.txt"
  finish inventory
fi

step "2 build"
if ! finished build || [ ! -x target/release/suwappu-node ]; then
  cargo build --release --offline --locked \
    -p suwappu-crypto --bin suwappu-keygen -p suwappu-node --bins
  finish build
fi

step "3 saturation and overload, validators on ${NODE_CORES}, generators on ${LOADGEN_CORES}"
for r in ${RATES}; do
  if ! presign_fits "${r}"; then
    echo "${r} TPS: skipped, pre-signing it needs over half the free memory"
    continue
  fi
  label=$(run_label "${r}")
  done_rows=$(rows_done "${label}")
  [ "${done_rows}" -lt "${REPEATS}" ] || { echo "${label}: ${done_rows} run(s) already recorded"; continue; }
  for ((k = done_rows; k < REPEATS; k++)); do
    echo "-- ${label} ($((k + 1))/${REPEATS})"
    # An overload run that commits nothing is a result to look at, not a
    # reason to lose the remaining rates.
    rate_run "${r}" || echo "${label}: run failed, continuing" >&2
  done
done

step "4 ML-DSA-65 verification share"
if ! finished profile; then
  # Highest offered rate this host still commits in full: past it, the
  # profile would show overload shedding rather than the steady state.
  rate=$(awk -F, -v s="$(sha)" '$2 ~ /^presign-/ && $3 == s && $8 > 0 && $9 >= 0.99 * $8 && $5 > best {best = $5} END {print best + 0}' "${history}")
  [ "${rate}" -gt 0 ] || { echo "error: no run committed 99% of its intents; see ${history}" >&2; exit 1; }
  per=$((rate / loadgens))
  rc=0
  env LABEL="profile-${rate}-50ms" LOADGENS="${loadgens}" RATE_PER="${per}" \
    CONNS="$(((per * 5 / 4 + 199) / 200))" DURATION="${duration}" HISTORY="${history}" \
    scripts/perf/profile-verify-share.sh > "${out}/verify-share.txt" || rc=$?
  cat "${out}/verify-share.txt"
  case ${rc} in
    0) finish profile ;;
    3) echo "step 4 stays open: provide perf or VERIFY_US and re-run this script" ;;
    *) exit "${rc}" ;;
  esac
fi

step "5 GPU proving"
if ! want_gpu; then
  echo "skipped: $(gpu_reason)"
elif ! finished gpu; then
  echo "circuit: SP1 reserve-coverage (zkvm/). The repo has no DID STARK prover to"
  echo "benchmark: did_stark.rs signs with ML-DSA-65 and leaves its FRI proof empty."
  results="${out}/sp1-reserve-coverage.jsonl"
  vram=$(nvidia-smi --query-gpu=memory.total --format=csv,noheader,nounits | head -1)
  [ "${vram}" -ge 24000 ] || echo "note: ${vram} MiB of GPU memory; SP1 recommends 24 GB for core proofs"
  cargo build --release --offline --features cuda --manifest-path "${host_manifest}"
  # Nothing may be fetched or bought from here on.
  unset SP1_PROVER SP1_PRIVATE_KEY NETWORK_PRIVATE_KEY NETWORK_RPC_URL DEV_GITHUB_TOKEN
  export HTTP_PROXY=http://127.0.0.1:9 HTTPS_PROXY=http://127.0.0.1:9 ALL_PROXY=http://127.0.0.1:9
  export http_proxy=${HTTP_PROXY} https_proxy=${HTTPS_PROXY} all_proxy=${ALL_PROXY} NO_PROXY=127.0.0.1,localhost
  bench=zkvm/reserve-coverage-host/target/release/reserve-coverage-host
  mem_gib=$(awk '/^MemTotal/ {print int($2 / 1048576)}' /proc/meminfo)
  : > "${results}.tmp"
  for items in ${PROVE_ITEMS}; do
    "${bench}" bench-cuda "${items}" | tee -a "${results}.tmp"
    if [ "${mem_gib}" -ge 30 ]; then
      "${bench}" bench-cpu "${items}" | tee -a "${results}.tmp"
    else
      echo "CPU baseline skipped: ${mem_gib} GiB of memory, SP1 needs about 32"
    fi
  done
  mv "${results}.tmp" "${results}"
  finish gpu
fi

step "done"
echo "results: ${out}/"
