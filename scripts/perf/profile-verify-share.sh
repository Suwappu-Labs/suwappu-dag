#!/usr/bin/env bash
# How much validator CPU goes to ML-DSA-65 verification under saturation,
# and whether that justifies a GPU verifier.
#
# Runs local-sat.sh once near its ceiling, samples the four validators
# while the load window is open, and prints the verification share p, the
# Amdahl bound 1/(1-p) and one line starting "DECISION:".
#
# Usage:
#   scripts/perf/profile-verify-share.sh
#   NODE_CORES=0-7 LOADGEN_CORES=8-15 RATE_PER=11500 scripts/perf/profile-verify-share.sh
#
# Options (environment), besides every local-sat.sh one:
#   THRESHOLD_PCT  share of node CPU at which offload is a GO (default 30:
#                  below it, even a free verifier gains less than 1.43x)
#   PROFILE_SECS   seconds sampled inside the window (default 10)
#   VERIFY_US      fallback without perf: microseconds per verification,
#                  measured on this host. The share is then an estimate
#                  (signatures counted x VERIFY_US) and is labelled so.
#   CHECK_ONLY=1   say which method would be used, run nothing
#
# Without perf and without VERIFY_US there is no honest number: the script
# prints "DECISION: UNMEASURED" and exits 3. It installs nothing.

set -euo pipefail

repo_root=$(cd "$(dirname "${BASH_SOURCE[0]}")/../.." && pwd)
self="${repo_root}/scripts/perf/profile-verify-share.sh"
cd "$repo_root"

ticks() {  # summed "utime stime" of the given pids
  for p in "$@"; do awk '{print $14, $15}' "/proc/${p}/stat"; done |
    awk '{u += $1; s += $2} END {print u, s}'
}

# Invoked by local-sat.sh when the window opens: record the validators.
if [ -n "${VERIFY_SHARE_DIR:-}" ]; then
  sleep 1  # past the opening burst
  ticks "$@" > "${VERIFY_SHARE_DIR}/before"
  # cpu-clock needs no hardware counters, so it also works in a VM.
  perf record -q -e cpu-clock:u -F 199 --call-graph dwarf,16384 \
    -p "$(IFS=,; echo "$*")" -o "${VERIFY_SHARE_DIR}/perf.data" -- sleep "${PROFILE_SECS:-10}"
  ticks "$@" > "${VERIFY_SHARE_DIR}/after"
  exit 0
fi

THRESHOLD_PCT=${THRESHOLD_PCT:-30}
PROFILE_SECS=${PROFILE_SECS:-10}
export PROFILE_SECS
export LOADGENS=${LOADGENS:-4} RATE_PER=${RATE_PER:-11500} CONNS=${CONNS:-64}
export PRESIGN=${PRESIGN:-1} DURATION=${DURATION:-20} ROUND_MS=${ROUND_MS:-50}
export LABEL=${LABEL:-profile-verify-share}
export OUT_DIR=${OUT_DIR:-target/perf-local}
export HISTORY=${HISTORY:-docs/perf/local-history.csv}

for n in "${THRESHOLD_PCT}" "${PROFILE_SECS}" "${DURATION}"; do
  [[ "${n}" =~ ^[0-9]+$ ]] || { echo "error: '${n}' is not a whole number" >&2; exit 2; }
done
if [ "$((PROFILE_SECS + 2))" -gt "${DURATION}" ]; then
  echo "error: PROFILE_SECS=${PROFILE_SECS} does not fit in a ${DURATION} s window (needs 2 s of margin)" >&2
  exit 2
fi

work=$(mktemp -d)
trap 'rm -rf "${work}"' EXIT
method=estimate
if command -v perf > /dev/null &&
  perf record -q -e cpu-clock:u -F 199 --call-graph dwarf -o "${work}/probe" -- true > /dev/null 2>&1; then
  method=perf
fi
echo "method: ${method} (threshold ${THRESHOLD_PCT}% of node CPU)"
if [ "${method}" = estimate ] && [ -z "${VERIFY_US:-}" ]; then
  # Known before the load runs: do not spend a minute to say so.
  exec python3 scripts/perf/verify_share.py estimate --history "${HISTORY}" --out-dir "${OUT_DIR}"
fi
[ "${CHECK_ONLY:-0}" = 1 ] && exit 0

if [ "${method}" = perf ]; then
  VERIFY_SHARE_DIR="${work}" PROFILE_HOOK="${self}" scripts/perf/local-sat.sh
  perf script --no-inline -i "${work}/perf.data" -F comm,pid,period,ip,sym > "${work}/stacks" 2> "${work}/script.err" ||
    { cat "${work}/script.err" >&2; exit 1; }
  python3 scripts/perf/verify_share.py perf --script "${work}/stacks" \
    --before "$(cat "${work}/before")" --after "$(cat "${work}/after")" --threshold "${THRESHOLD_PCT}"
else
  scripts/perf/local-sat.sh
  python3 scripts/perf/verify_share.py estimate --history "${HISTORY}" --out-dir "${OUT_DIR}" \
    --verify-us "${VERIFY_US}" --threshold "${THRESHOLD_PCT}"
fi
