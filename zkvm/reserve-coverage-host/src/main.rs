//! CLI: exercise the reserve-coverage circuit against a hardcoded demo
//! composition. `cargo run --release -- execute` (fast, no proof) or
//! `cargo run --release -- prove` (real proof, RAM-heavy — see lib.rs).
//! `bench-cpu [items]` / `bench-cuda [items]` prove a composition of that
//! many reserve items, verify the proof, and print one JSON line with the
//! wall-clock times (`bench-cuda` needs `--features cuda`).

use std::time::Instant;

use reserve_coverage_host::{compute_reference, execute, prove, verify};

/// Prove, verify, print timings. The proving time includes client start
/// and key setup, which a long-lived prover pays once.
async fn bench(backend: &str) {
    let items: usize = std::env::args().nth(2).map_or(3, |a| {
        a.parse().expect("items must be a positive whole number")
    });
    let salt = [0x5Au8; 32];
    let amounts: Vec<u128> = (1..=items as u128).map(|i| i * 1_000).collect();
    let (total, commitment) = compute_reference(salt, &amounts);

    let start = Instant::now();
    let proved = match backend {
        #[cfg(feature = "cuda")]
        "cuda" => reserve_coverage_host::prove_cuda(salt, &amounts).await,
        "cpu" => prove(salt, &amounts).await,
        other => panic!("the {other} prover is not compiled in; rebuild with --features {other}"),
    };
    let (proof, vk) = proved.expect("prove failed");
    let prove_ms = start.elapsed().as_millis();

    let start = Instant::now();
    verify(&proof, &vk, total, commitment)
        .await
        .expect("verify failed");
    println!(
        "{{\"circuit\":\"reserve-coverage\",\"backend\":\"{backend}\",\"items\":{items},\"setup_and_prove_ms\":{prove_ms},\"verify_ms\":{}}}",
        start.elapsed().as_millis()
    );
}

#[tokio::main]
async fn main() {
    let mode = std::env::args()
        .nth(1)
        .unwrap_or_else(|| "execute".to_string());

    if let Some(backend) = mode.strip_prefix("bench-") {
        return bench(backend).await;
    }

    let salt = [0x5Au8; 32];
    let amounts: Vec<u128> = vec![10_000_000, 25_000_000, 7_500_000];
    let (expected_total, expected_commitment) = compute_reference(salt, &amounts);
    eprintln!(
        "reference: total_reserves={expected_total} commitment={}",
        hex::encode(expected_commitment)
    );

    match mode.as_str() {
        "execute" => {
            let (total_reserves, commitment) =
                execute(salt, &amounts).await.expect("execute failed");
            eprintln!(
                "execute:   total_reserves={total_reserves} commitment={}",
                hex::encode(commitment)
            );
            assert_eq!(total_reserves, expected_total);
            assert_eq!(commitment, expected_commitment);
            eprintln!("Real SP1 execution matches the reference computation. OK");
        }
        "prove" => {
            let (proof, vk) = prove(salt, &amounts).await.expect("prove failed");
            eprintln!("Proof generated. Verifying...");
            verify(&proof, &vk, expected_total, expected_commitment)
                .await
                .expect("verify failed");
            eprintln!("Real STARK proof generated and verified. OK");
        }
        other => {
            eprintln!("unknown mode {other:?}; use 'execute', 'prove', 'bench-cpu' or 'bench-cuda'")
        }
    }
}
