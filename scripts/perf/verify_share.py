#!/usr/bin/env python3
"""Share of validator CPU spent verifying ML-DSA-65 signatures, and what
offloading it could buy at most. Driven by profile-verify-share.sh.

    verify_share.py perf --script FILE --before "U S" --after "U S"
        FILE is `perf script --no-inline -F comm,pid,period,ip,sym` over
        cpu-clock:u samples with call stacks; U and S are the validators'
        summed user and system clock ticks around the recording.

    verify_share.py estimate --history CSV --out-dir DIR --verify-us US
        No profiler: signatures counted x a unit cost the caller measured.
"""
import argparse
import csv
import glob
import json
import os
import re
import sys

# The verification entry points: PQClean's C (reference and AVX2), the
# suwappu-crypto wrapper, and RustCrypto's `ml-dsa` (PR #77).
VERIFY = re.compile(r"MLDSA65_\w*crypto_sign(_verify|_open)|\bmldsa\W+verify|\bml_dsa\b.*verif")
SIGN = re.compile(r"MLDSA65_\w*crypto_sign_signature|\bmldsa\W+sign|\bml_dsa\b.*sign")
# Lattice and Keccak code. In a stack with neither entry point above, the
# unwinder lost the caller: counted only in the upper bound.
ORPHAN = re.compile(r"MLDSA65_|\bml_dsa\b|[Kk]eccak|shake(128|256)|sha3_")


def stacks(lines):
    """Yield (period, [symbol, ...]) per sample of `perf script` output."""
    period, syms = None, []
    for line in lines:
        if not line.strip():
            continue
        if line[0] in " \t" and period is not None:
            parts = line.split(None, 1)
            syms.append(parts[1].strip() if len(parts) > 1 else "[unknown]")
            continue
        if period is not None:
            yield period, syms
        m = re.search(r"(\d+)\s*:?\s*$", line)
        period, syms = (int(m.group(1)) if m else 1), []
    if period is not None:
        yield period, syms


def decide(low, high, threshold):
    def bound(p):
        return float("inf") if p >= 1 else 1 / (1 - p)

    print(f"  verification share p     : {low:.1%}" + ("" if high == low else f" to {high:.1%}"))
    print(f"  Amdahl bound 1/(1-p)     : {bound(low):.2f}x" + ("" if high == low else f" to {bound(high):.2f}x"))
    print("    (throughput gain if verification cost the CPU nothing at all; batching,")
    print("     PCIe transfers and the GPU itself only bring the real gain below it)")
    print(f"  threshold                : p >= {threshold:.0%}, a bound of {bound(threshold):.2f}x")
    if low >= threshold:
        verdict = f"GO: {low:.1%} >= {threshold:.0%}; a GPU verifier prototype is worth building"
    elif high < threshold:
        verdict = f"NO-GO: {high:.1%} < {threshold:.0%}; offload cannot reach {bound(threshold):.2f}x"
    else:
        verdict = f"INCONCLUSIVE: {threshold:.0%} lies between the bounds; re-run with perf that unwinds the crypto symbols"
    print(f"DECISION: {verdict}")


def from_perf(a):
    total = verify = sign = orphan = 0
    with open(a.script, errors="replace") as f:
        for period, syms in stacks(f):
            total += period
            if any(VERIFY.search(s) for s in syms):
                verify += period
            elif any(SIGN.search(s) for s in syms):
                sign += period
            elif any(ORPHAN.search(s) for s in syms):
                orphan += period
    u0, s0 = map(int, a.before.split())
    u1, s1 = map(int, a.after.split())
    user, system = u1 - u0, s1 - s0
    if total == 0 or user <= 0:
        print("DECISION: UNMEASURED: perf recorded no validator samples")
        return 3
    # Samples cover user time only, so weigh them by the user part of the
    # CPU time the kernel charged to the validators.
    user_part = user / (user + system)
    print(f"  user samples (weighted)  : {total}; verify {verify}, sign {sign}, unattributed lattice/Keccak {orphan}")
    print(f"  user part of node CPU    : {user}/({user}+{system}) ticks = {user_part:.1%}")
    print(f"  p = verify/samples x user part = {verify / total:.1%} x {user_part:.1%}")
    decide(verify / total * user_part, (verify + orphan) / total * user_part, a.threshold / 100)
    return 0


def estimate(a):
    if a.verify_us is None:
        print("DECISION: UNMEASURED: no usable perf on this host and no VERIFY_US given.")
        print("  Install perf (or lower kernel.perf_event_paranoid to 2) and re-run, or pass")
        print("  VERIFY_US=<microseconds per ML-DSA-65 verify, measured on this host>.")
        return 3
    with open(a.history) as f:
        row = list(csv.DictReader(f))[-1]
    certs = 0
    for path in glob.glob(os.path.join(a.out_dir, "v*", "events.ndjson")):
        with open(path, errors="replace") as f:
            for line in f:
                try:
                    e = json.loads(line)
                except ValueError:
                    continue
                certs += e.get("lane") == "main" and e.get("event") == "received"
    intents = int(row["acked"])
    cpu_ms = float(row["cpu_ms_per_1k"]) * int(row["committed"]) / 1000
    if cpu_ms <= 0:
        print("DECISION: UNMEASURED: the run committed nothing")
        return 3
    share = (intents + certs) * a.verify_us / 1000 / cpu_ms
    print("  ESTIMATE, not a profile: signatures counted x the unit cost you gave.")
    print(f"  signatures verified      : {intents} intents (once each, at ingress) + {certs} received certificates")
    print("    (rejected intents and checkpoint signatures are left out, warm-up certificates are in)")
    print(f"  node CPU, all validators : {cpu_ms:.0f} ms")
    print(f"  p = {intents + certs} x {a.verify_us} us / {cpu_ms:.0f} ms = {share:.1%}")
    if share > 1:
        print("DECISION: UNMEASURED: p > 100%, so VERIFY_US is not this build's cost on this host")
        return 3
    decide(share, share, a.threshold / 100)
    return 0


def main():
    ap = argparse.ArgumentParser(description=__doc__, formatter_class=argparse.RawDescriptionHelpFormatter)
    sub = ap.add_subparsers(dest="mode", required=True)
    p = sub.add_parser("perf")
    p.add_argument("--script", required=True)
    p.add_argument("--before", required=True)
    p.add_argument("--after", required=True)
    e = sub.add_parser("estimate")
    e.add_argument("--history", required=True)
    e.add_argument("--out-dir", required=True)
    e.add_argument("--verify-us", type=float)
    for x in (p, e):
        x.add_argument("--threshold", type=float, default=30.0, help="percent of node CPU")
    a = ap.parse_args()
    sys.exit(from_perf(a) if a.mode == "perf" else estimate(a))


if __name__ == "__main__":
    main()
