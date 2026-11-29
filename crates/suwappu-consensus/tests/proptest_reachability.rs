//! Perf-loop gate: the bounded reachability search the indirect rule uses
//! is exactly membership in the causal history.
//!
//! - `reaches_equals_causal_history_membership` — over sparse random DAGs
//!   (random parent subsets, omitted slots, optional pruning below a gc
//!   round), `reaches(dag, a, t) == causal_history(dag, a).contains(&t)`
//!   for every pair of held certificates.
//! - `indirect_rule_unchanged` — `decide_slot_for` over the same DAGs
//!   equals a reference that uses the full causal history, for every slot.
//! - `sweep_stopping_at_settled_commits_is_exact` — simulating a commit
//!   sequence (leaders in any order, late flips included, per-sweep depths,
//!   floors clamped up to a monotone gc round, sweeps cut short by a
//!   deferral, replay commits with no floor, the DAG growing between
//!   sweeps, pruning at or below the gc round), a sweep that stops at
//!   certificates committed under a floor at or below its own returns
//!   exactly the uncommitted certificates the full sweep would.
//! - `history_order_matches_lookup_sort` — `causal_history` and
//!   `causal_history_bounded` return exactly the (round, author, hash)
//!   order of a comparator-time-lookup sort (the pre-perf-loop code).
//!
//! Sprint-close run:
//! `PROPTEST_CASES=10000 cargo test -p suwappu-consensus --release --test proptest_reachability`.

use proptest::prelude::*;
use suwappu_consensus::{
    causal_history, causal_history_bounded, causal_history_bounded_until, cert_at, decide_slot_for,
    reaches, try_direct_decide_for, CertHash, Certificate, Committee, DagStore, LeaderStatus,
    Round,
};

/// `n` authors, `rounds` rounds. Each slot is omitted with its omit bit;
/// each present certificate references the previous round's present
/// certificates selected by its parent mask (at least one when any
/// exists, so the DAG stays connected enough to be interesting).
fn build_sparse(n: usize, rounds: u64, omit: u64, masks: &[u8], seed: u8) -> Vec<Certificate> {
    let mut certs = Vec::new();
    let mut prev: Vec<CertHash> = Vec::new();
    let mut prev2: Vec<CertHash> = Vec::new();
    let mut k = 0usize;
    for r in 0..rounds {
        let mut this = Vec::new();
        for i in 0..n {
            let bit = (r as usize * n + i) % 64;
            if r > 0 && (omit >> bit) & 1 == 1 {
                continue;
            }
            let mask = masks[k % masks.len()];
            k += 1;
            let mut parents: Vec<CertHash> = prev
                .iter()
                .enumerate()
                .filter(|(j, _)| (mask >> (j % 8)) & 1 == 1)
                .map(|(_, h)| *h)
                .collect();
            if parents.is_empty() && !prev.is_empty() {
                parents.push(prev[(mask as usize) % prev.len()]);
            }
            // A round-skipping edge (a Byzantine author may reference any
            // lower round): exercises paths that bypass round r + 1.
            if (mask >> 7) & 1 == 1 && !prev2.is_empty() {
                let p = prev2[(mask as usize / 3) % prev2.len()];
                if !parents.contains(&p) {
                    parents.push(p);
                }
            }
            let mut payload = [0u8; 32];
            payload[0] = i as u8;
            payload[1] = r as u8;
            payload[2] = seed;
            let cert = Certificate {
                author: i as u32,
                round: r,
                parents,
                payload_digest: payload,
                signature: Vec::new(),
            };
            // An equivocating twin (same author and round, different
            // payload) on some slots: exercises cert_at's smallest-hash
            // choice, the hash tie-breaker of the history order and
            // reachability through twins (perf-loop review L4).
            let twin = (mask >> 6) & 1 == 1 && r > 0;
            let twin_cert = twin.then(|| {
                let mut t = cert.clone();
                t.payload_digest[3] = 0xEE;
                t
            });
            this.push(cert.hash());
            certs.push(cert);
            if let Some(t) = twin_cert {
                this.push(t.hash());
                certs.push(t);
            }
        }
        prev2 = std::mem::replace(&mut prev, this);
    }
    certs
}

fn store(certs: &[Certificate], prune: Option<Round>) -> DagStore {
    let mut dag = DagStore::new();
    for c in certs {
        dag.insert(c.clone()).expect("topological insert");
    }
    if let Some(g) = prune {
        dag.prune_below(g);
    }
    dag
}

/// The indirect rule as it was: full causal history, then membership.
fn reference_decide(dag: &DagStore, target_round: Round, committee: &Committee) -> LeaderStatus {
    match try_direct_decide_for(dag, target_round, committee) {
        LeaderStatus::Direct(h) => return LeaderStatus::Direct(h),
        LeaderStatus::Skip => return LeaderStatus::Skip,
        LeaderStatus::Undecided => {}
    }
    let Some(max_round) = dag.max_round() else {
        return LeaderStatus::Undecided;
    };
    let mut saw_anchor = false;
    for anchor_round in (target_round + 2)..=max_round {
        if let LeaderStatus::Direct(anchor) = try_direct_decide_for(dag, anchor_round, committee) {
            saw_anchor = true;
            let Some(author) = committee.leader(target_round) else {
                continue;
            };
            let Some(target) = cert_at(dag, target_round, author) else {
                continue;
            };
            if causal_history(dag, anchor).contains(&target) {
                return LeaderStatus::Direct(target);
            }
        }
    }
    if saw_anchor {
        LeaderStatus::Skip
    } else {
        LeaderStatus::Undecided
    }
}

proptest! {
    #[test]
    fn reaches_equals_causal_history_membership(
        n in 4usize..=7,
        rounds in 2u64..=12,
        omit in any::<u64>(),
        masks in proptest::collection::vec(any::<u8>(), 1..32),
        seed in any::<u8>(),
        prune in proptest::option::of(0u64..6),
    ) {
        let certs = build_sparse(n, rounds, omit, &masks, seed);
        let dag = store(&certs, prune);
        let all: Vec<CertHash> = certs.iter().map(|c| c.hash()).collect();
        // Every generated certificate, pruned ones included (they must
        // answer `false` on both sides).
        for a in &all {
            let history = causal_history(&dag, *a);
            for t in &all {
                prop_assert_eq!(reaches(&dag, *a, *t), history.contains(t));
            }
        }
    }

    #[test]
    fn indirect_rule_unchanged(
        n in 4usize..=7,
        rounds in 3u64..=12,
        omit in any::<u64>(),
        masks in proptest::collection::vec(any::<u8>(), 1..32),
        seed in any::<u8>(),
        prune in proptest::option::of(0u64..4),
    ) {
        let certs = build_sparse(n, rounds, omit, &masks, seed);
        let dag = store(&certs, prune);
        let committee = Committee::contiguous(n as u32);
        for r in 0..rounds {
            prop_assert_eq!(
                decide_slot_for(&dag, r, &committee),
                reference_decide(&dag, r, &committee),
                "slot {}", r
            );
        }
    }

    #[test]
    fn history_order_matches_lookup_sort(
        n in 4usize..=7,
        rounds in 2u64..=12,
        omit in any::<u64>(),
        masks in proptest::collection::vec(any::<u8>(), 1..32),
        seed in any::<u8>(),
        prune in proptest::option::of(0u64..6),
        floor in proptest::option::of(0u64..8),
    ) {
        let certs = build_sparse(n, rounds, omit, &masks, seed);
        let dag = store(&certs, prune);
        let reference = |mut v: Vec<CertHash>| {
            v.sort_by_key(|h| {
                let c = dag.get(h).expect("held");
                (c.round, c.author, *h)
            });
            v
        };
        for c in &certs {
            let a = c.hash();
            let full = causal_history(&dag, a);
            prop_assert_eq!(&full, &reference(full.clone()));
            let bounded = causal_history_bounded(&dag, a, floor);
            prop_assert_eq!(&bounded, &reference(bounded.clone()));
            let expected: Vec<CertHash> = full
                .iter()
                .copied()
                .filter(|h| floor.map_or(true, |f| dag.get(h).expect("held").round > f))
                .collect();
            prop_assert_eq!(bounded, expected);
        }
    }

    #[test]
    fn sweep_stopping_at_settled_commits_is_exact(
        n in 4usize..=6,
        rounds in 4u64..=14,
        omit in any::<u64>(),
        masks in proptest::collection::vec(any::<u8>(), 1..32),
        seed in any::<u8>(),
        // Per step: (leader pick, depth, prefix cut, grow by, gc step, kind)
        steps in proptest::collection::vec(
            (any::<u16>(), 1u64..8, any::<u8>(), 0usize..12, 0u64..3, any::<u8>()),
            1..16,
        ),
    ) {
        use std::collections::{HashMap, HashSet};
        let certs = build_sparse(n, rounds, omit, &masks, seed);
        // The DAG grows between sweeps (topological admission order);
        // inserts refused below the gc round are dropped, as the daemon
        // drops obsolete certificates.
        let mut dag = DagStore::new();
        let mut admitted = 0usize;
        let admit = |dag: &mut DagStore, upto: usize, admitted: &mut usize| {
            while *admitted < upto.min(certs.len()) {
                let _ = dag.insert(certs[*admitted].clone());
                *admitted += 1;
            }
        };
        admit(&mut dag, certs.len() / 2 + 1, &mut admitted);
        let mut committed: HashSet<CertHash> = HashSet::new();
        // committed hash -> floor of the sweep that committed it (absent
        // for certificates marked committed by recovery replay)
        let mut floors: HashMap<CertHash, Option<Round>> = HashMap::new();
        let mut gc: Option<Round> = None;
        for (pick, depth, cut, grow, gc_step, kind) in steps {
            admit(&mut dag, admitted + grow, &mut admitted);
            // Occasionally the simulated gc round advances (monotone) and
            // everything at or below it is pruned, with its commit state.
            if gc_step > 0 {
                let g = gc.map_or(gc_step - 1, |g| g + gc_step);
                gc = Some(g);
                dag.prune_below(g);
                committed.retain(|h| dag.get(h).is_some());
                floors.retain(|h, _| dag.get(h).is_some());
            }
            let live: Vec<&Certificate> = certs[..admitted]
                .iter()
                .filter(|c| dag.get(&c.hash()).is_some())
                .collect();
            if live.is_empty() {
                continue;
            }
            let leader = live[pick as usize % live.len()];
            let lh = leader.hash();
            // The daemon's floor: leader round minus depth, clamped up to
            // the gc round (a late flip below gc).
            let floor = leader.round.checked_sub(depth).max(gc);
            let full: Vec<CertHash> = causal_history_bounded(&dag, lh, floor)
                .into_iter()
                .filter(|h| !committed.contains(h))
                .collect();
            let fast: Vec<CertHash> = causal_history_bounded_until(&dag, lh, floor, |h| {
                floors.get(h).is_some_and(|f| *f <= floor)
            })
            .into_iter()
            .filter(|h| !committed.contains(h))
            .collect();
            prop_assert_eq!(&fast, &full);
            // Commit a prefix of the sweep (a missing block defers the
            // rest), recording its floor; or, for a replay step, mark the
            // whole sweep committed with no floor.
            if kind % 5 == 0 {
                committed.extend(full);
            } else {
                let take = if kind % 3 == 0 { cut as usize % (full.len() + 1) } else { full.len() };
                for h in full.into_iter().take(take) {
                    committed.insert(h);
                    floors.insert(h, floor);
                }
            }
        }
    }
}
