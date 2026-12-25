# SUWAPPU perf campaign scripts

Drives the 7-region perf testnet from local laptop to publishable CDF.

## End-to-end run

```sh
# 1. Set up AWS profile, SSH key, and operator IP.
export AWS_PROFILE=gsn
export SSH_PUB=~/.ssh/suwappu-perf.pub
ssh-keygen -t ed25519 -f ~/.ssh/suwappu-perf -N "" -C "suwappu-perf"

# 2. Provision (builds binaries, generates keys, terraform apply, uploads
#    artifacts). Prompts before spending money — type 'y' to continue.
scripts/perf/provision.sh

# 3. Wait ~2 min for cloud-init + systemd to start the daemons. Sanity check
#    one instance:
ssh -i ~/.ssh/suwappu-perf ubuntu@$(cd terraform/perf && terraform output -json validators | jq -r '."us-east-1".public_ip') \
  sudo journalctl -u suwappu-node -n 50

# 4. Run the load generator from your laptop.
scripts/perf/run.sh                 # default: 100 tps for 60s
# or: RATE=500 DURATION=300 scripts/perf/run.sh

# 5. Collect logs.
scripts/perf/collect.sh

# 6. Plot.
scripts/perf/analyze.sh
open target/perf/run/cdf_main_lane.png

# 7. Stop the EC2 meter.
scripts/perf/teardown.sh
```

## Script index

| Script | Purpose |
|---|---|
| `build.sh` | Cross-compile `suwappu-node` / `suwappu-loadgen` / `suwappu-metrics` for `x86_64-unknown-linux-musl` via `cross`. |
| `gen-genesis.py` | Generate placeholder ML-DSA/BLS keypairs and the genesis manifest. **Placeholder keys are only valid for the closed perf testnet.** |
| `render-configs.sh` | Read EIPs from `terraform output` and write one `node.toml` per region. |
| `provision.sh` | Build → keygen → terraform apply → render configs → upload to S3. Prompts before spending. |
| `run.sh` | Run `suwappu-loadgen` against one region's client port. |
| `collect.sh` | SCP `events.ndjson` back from every validator. |
| `analyze.sh` | Run `suwappu-metrics` to join logs into a CSV, then plot. |
| `plot.py` | Matplotlib CDF + p50/p95/p99 summary. |
| `teardown.sh` | `terraform destroy`. |

## Requirements (local)

- AWS CLI configured for the `gsn` profile (account `492042618949`).
- `terraform >= 1.5`.
- `cross` (https://github.com/cross-rs/cross) for the musl build.
- `jq`, `python3` with `matplotlib`.

## Cost

7 × t3.small + EIPs ≈ $0.15/hr ≈ $3.50/day. A complete capture run is
under an hour.

# Local performance loop

One host, four validators on loopback, no AWS and no cost. Rows go to
`docs/perf/local-history.csv`; compare rows with the same options only.

| Script | Purpose |
|---|---|
| `local-sat.sh` | One saturation run; options in its header. `DRY_RUN=1` prints the plan. |
| `profile-verify-share.sh` | Share of validator CPU spent on ML-DSA-65 verification, the Amdahl bound, and a GO / NO-GO line for GPU offload (threshold 30%). Needs `perf`; without it, `VERIFY_US` gives a labelled estimate, and with neither it reports UNMEASURED. |
| `gpu-host-run.sh` | Everything below on a machine with a GPU, in one resumable command. |
| `render_history.py` | History CSV to an HTML page. |

`NODE_CORES` and `LOADGEN_CORES` pin the two sides to separate cores
(`taskset` lists; both or neither). Pinned rows end in
`-pin-n<cores>-l<cores>`. The recorded 44.6k TPS ceiling is unpinned:
validators and generators shared four cores.

## On a machine with a GPU

```sh
scripts/perf/gpu-host-run.sh --check          # lists what is missing, installs nothing
HOST_LABEL=my-gpu-box scripts/perf/gpu-host-run.sh
```

Inventory, offline release build, pinned saturation and overload runs,
verification share, then GPU proving; results in `docs/perf/<HOST_LABEL>/`.
Run it again to continue.

The GPU step benchmarks the SP1 **reserve-coverage** proof (`zkvm/`), the
only real circuit in the repo. The cross-chain DID STARK pipeline (DAG-S17)
has no prover: `did_stark.rs` carries an ML-DSA-65 signature and an empty
`fri_proof`, so there is nothing to run on a GPU until a guest is written.
The commit walk and execution have no GPU mapping either.
