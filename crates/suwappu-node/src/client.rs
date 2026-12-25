//! Client-facing intent submission protocol.
//!
//! Each validator binds [`crate::config::NodeConfig::client_listen`] in
//! parallel with its peer listen socket. External clients (typically
//! `suwappu-loadgen`) open a TCP
//! connection, length-prefixed bincode-frame their submissions, and receive
//! per-intent acknowledgements.
//!
//! Wire format: same 4-byte BE length prefix + bincode payload as the peer
//! wire (defined in [`crate::wire`]).
//!
//! Protocol:
//!
//! 1. Client connects, sends one or more [`ClientMessage::Submit`] frames.
//! 2. Validator verifies the ML-DSA-65 signature against the seated
//!    `AuthorityRegistry` and only then pushes the intent onto a
//!    `tokio::sync::mpsc::UnboundedSender` (drained by the round driver
//!    each tick — DAG-S27.2) and replies with [`ClientResponse::Ack`]
//!    containing the intent hash. Bad signature → connection rejected
//!    with [`ClientResponse::Err`] and dropped.
//!
//! ## Auth — ML-DSA-65 (Paper §3.3, Issue #28)
//!
//! `CLIENT_WIRE_VERSION` is bumped to **2**: every submission carries a
//! detached ML-DSA-65 signature and the blake3 hash of the signing
//! public key. The signing payload binds:
//!
//! ```text
//! blake3( b"SUWAPPU_INTENT_V1" || network_id_bytes || bincode(intent) )
//! ```
//!
//! - `b"SUWAPPU_INTENT_V1"` — domain separator (prevents cross-protocol replay).
//! - `network_id_bytes` — UTF-8 bytes of the manifest's `network_id`
//!   (prevents cross-network replay, e.g. perf-1 sig replayed against perf-2).
//! - `bincode(intent)` — canonical serialization of the intent.
//!
//! The signer is resolved by looking up `signer_pubkey_hash` (=
//! `blake3(pubkey_bytes)`) in the seated `AuthorityRegistry`. The
//! Validator-Ring registry does NOT carry pubkey material today
//! (`ValidatorMember` lacks the field), so for Phase 2.6 only seated
//! Authority Ring members may submit. Extending this to validator-ring
//! submitters is tracked as a follow-up.
//!
//! Authority-management intents (`AdmitAuthority`, `ExitAuthority`,
//! `EjectAuthority`) require DUAL signatures (wire v3, closing the
//! Issue #28 deferral): a SPONSOR signature from a currently-seated
//! Authority, plus a CO-SIGNATURE — for `AdmitAuthority` the candidate
//! signs with the ML-DSA key embedded in the intent (proof of
//! possession); for `ExitAuthority` / `EjectAuthority` a SECOND,
//! DISTINCT seated Authority signs. Both signatures bind the same
//! `intent_signing_digest`, preserving the network-id replay defense.
//! Single-signature submission of a governance intent is rejected on
//! BOTH ingress wires (TCP `Submit`/`SubmitBatch` and JSON-RPC) with
//! `GovernanceRequiresCoSignature` — use `SubmitGoverned`. Without
//! this, any single compromised seed key could reshape the validator
//! set.
//!
//! ### Breaking wire change
//!
//! This is a hard fork of the client wire. Pre-Phase 2.6 clients that
//! submit `ClientMessage::Submit(Intent)` will fail bincode-decode and
//! receive `ClientResponse::Err("decode: ...")`. Operators must update
//! `suwappu-loadgen` (rebuilt from this branch) and any external submitters
//! before rolling validators.

use std::{collections::HashMap, io, net::SocketAddr, sync::Arc};

use serde::{Deserialize, Serialize};
use suwappu_crypto::mldsa;
use suwappu_execution::Intent;
use tokio::{
    io::{AsyncReadExt, AsyncWriteExt},
    net::{TcpListener, TcpStream},
};
use tracing::{debug, info, warn};

use crate::{
    daemon::State,
    events::{Event, EventLog, Lane},
};

/// Client wire protocol version. Bumped from 1 → 2 in Phase 2.6 (Issue
/// #28) when ML-DSA signature enforcement landed. The version is not
/// exchanged on the wire today — bincode decode failure is the signal —
/// but is documented here so a future framed-handshake version exchange
/// has the canonical value to use.
pub const CLIENT_WIRE_VERSION: u32 = 3;

/// Domain-separation tag mixed into every signed intent payload. Bound
/// alongside the genesis `network_id` and the bincoded intent to bind
/// the signature to this protocol and this network.
pub const INTENT_DOMAIN_TAG: &[u8] = b"SUWAPPU_INTENT_V1";

/// Compute the canonical signing digest for an intent under `network_id`.
///
/// `digest = blake3( INTENT_DOMAIN_TAG || network_id_bytes || bincode(intent) )`.
///
/// Both submitter and verifier MUST compute the digest the same way;
/// any divergence rejects every signature.
pub fn intent_signing_digest(network_id: &str, intent: &Intent) -> [u8; 32] {
    let intent_bytes = crate::codec::encode(intent).expect("intent serialize");
    let mut hasher = blake3::Hasher::new();
    hasher.update(INTENT_DOMAIN_TAG);
    hasher.update(network_id.as_bytes());
    hasher.update(&intent_bytes);
    *hasher.finalize().as_bytes()
}

/// Compute the blake3 hash of an ML-DSA public key — used as the
/// `signer_pubkey_hash` on the client wire. The validator side resolves
/// the hash against the seated Authority Ring to recover the public key.
pub fn signer_pubkey_hash(pubkey_bytes: &[u8]) -> [u8; 32] {
    *blake3::hash(pubkey_bytes).as_bytes()
}

/// Client → validator messages. **Wire-version 2 (Issue #28):** every
/// submission carries an ML-DSA-65 signature and the blake3 hash of the
/// signing public key.
#[derive(Clone, Debug, Serialize, Deserialize)]
pub enum ClientMessage {
    /// Submit one intent for inclusion in the next block.
    Submit {
        /// The intent to include.
        intent: Intent,
        /// ML-DSA-65 detached signature over
        /// [`intent_signing_digest`]`(network_id, &intent)`.
        /// `Vec<u8>` rather than a fixed `[u8; 3309]` array for
        /// forward compatibility with future parameter sets.
        signature: Vec<u8>,
        /// blake3 hash of the signer's ML-DSA-65 public-key bytes
        /// (`blake3(pubkey)`). The validator resolves this against
        /// the seated `AuthorityRegistry` to recover the verifier
        /// public key.
        signer_pubkey_hash: [u8; 32],
    },
    /// Submit many intents in a single roundtrip (DAG-S29.2). Each
    /// intent carries its own signature so a single batch can mix
    /// distinct intents from one signer; the validator pushes every
    /// intent onto the same lock-free mpsc that single `Submit` uses,
    /// then returns one `AckBatch` with the full list of intent
    /// hashes. Amortises the 1-RTT-per-intent ack cost that pre-S29
    /// capped cross-region loadgens at ~88 TPS.
    SubmitBatch {
        /// The intents to include, in submission order.
        intents: Vec<Intent>,
        /// Detached ML-DSA-65 signatures, one per intent in matching
        /// order. `signatures.len()` MUST equal `intents.len()` or
        /// the validator rejects the whole batch.
        signatures: Vec<Vec<u8>>,
        /// blake3 hash of the single signer's ML-DSA-65 public-key
        /// bytes. A batch is one-signer for now; per-intent signers
        /// can be added when wallets multiplex.
        signer_pubkey_hash: [u8; 32],
    },
    /// No-op liveness probe.
    Ping(u64),
    /// Submit one GOVERNANCE intent (`AdmitAuthority` / `ExitAuthority` /
    /// `EjectAuthority`) under the dual-signature rule. Appended in wire
    /// v3; earlier variants keep their bincode indexes.
    SubmitGoverned {
        /// The governance intent.
        intent: Intent,
        /// On-chain authorization envelope (sponsor + second seated
        /// authority + optional candidate PoP). Verified at ingress AND
        /// re-verified at commit.
        auth: GovAuth,
    },
}

/// Validator → client messages.
#[derive(Clone, Debug, Serialize, Deserialize)]
pub enum ClientResponse {
    /// Intent accepted and queued. The hash is blake3 of the bincoded intent
    /// (matches what the metrics binary uses for joining client events to
    /// committed certs).
    Ack {
        /// blake3 hash of the bincoded intent — same value the daemon writes
        /// as `tx_hash` on its `submitted` event log line.
        intent_hash: [u8; 32],
    },
    /// Response to `SubmitBatch` — one intent hash per input intent,
    /// in the same order the client submitted them (DAG-S29.2).
    AckBatch {
        /// blake3 hashes of each intent in submission order.
        intent_hashes: Vec<[u8; 32]>,
    },
    /// Bincode codec failure on the validator side. Client should retry or
    /// close the connection.
    Err(String),
    /// Echo of a `Ping`.
    Pong(u64),
}

/// Hardening limits applied to every accepted client connection.
/// Plumbed in from `NodeConfig` at daemon startup so an operator can
/// tune the defaults per environment (perf testnet vs public mainnet
/// validator).
#[derive(Clone, Copy, Debug)]
pub(crate) struct ClientListenLimits {
    /// Cluster-wide cap on concurrent open connections to this
    /// listener. The N+1th accepted socket is closed immediately.
    pub max_connections: u32,
    /// Per-source-IP cap on concurrent connections. The N+1th
    /// from the same `IpAddr` is closed at accept time.
    pub per_ip_limit: u32,
    /// Idle-timeout in milliseconds — close the connection if no
    /// frame arrives in this window. `0` disables the timeout
    /// (legacy / loadgen-only mode).
    pub idle_timeout_ms: u64,
}

impl ClientListenLimits {
    pub(crate) fn from_config(cfg: &crate::config::NodeConfig) -> Self {
        Self {
            max_connections: cfg.max_client_connections,
            per_ip_limit: cfg.client_per_ip_limit,
            idle_timeout_ms: cfg.client_idle_timeout_ms,
        }
    }
}

/// Run the client listener until the process exits. Spawns one task per
/// inbound connection. Returns immediately with the bound socket address so
/// the daemon can attach the listener task to its lifecycle.
///
/// B1 hardening applied at accept time:
///   1. Global semaphore caps concurrent accepted connections at
///      `limits.max_connections`. The N+1th is dropped.
///   2. Per-IP map caps concurrent connections from any single source
///      IP at `limits.per_ip_limit`. Mitigates a single misbehaving
///      peer monopolizing the listener.
///   3. Idle-frame timeout (`limits.idle_timeout_ms`) applied inside
///      `handle_conn` — see `read_frame_with_timeout`.
///
/// Crate-private — only the [`crate::daemon::Daemon`] startup path
/// invokes this. External callers go through [`LoadGenClient`].
pub(crate) async fn run(
    listen: SocketAddr,
    self_label: String,
    log: EventLog,
    state: Arc<State>,
    network_id: String,
    limits: ClientListenLimits,
) -> io::Result<tokio::task::JoinHandle<()>> {
    let listener = TcpListener::bind(listen).await?;
    info!(
        addr = %listen,
        max_connections = limits.max_connections,
        per_ip_limit = limits.per_ip_limit,
        idle_timeout_ms = limits.idle_timeout_ms,
        "client: listening for intent submissions"
    );
    let global_sem = Arc::new(tokio::sync::Semaphore::new(limits.max_connections as usize));
    let per_ip: Arc<tokio::sync::Mutex<HashMap<std::net::IpAddr, u32>>> =
        Arc::new(tokio::sync::Mutex::new(HashMap::new()));
    let handle = tokio::spawn(async move {
        loop {
            match listener.accept().await {
                Ok((stream, addr)) => {
                    let global_sem = global_sem.clone();
                    let per_ip = per_ip.clone();
                    // Non-blocking semaphore acquire — if the cap is
                    // hit we close the new socket immediately rather
                    // than queuing it (which could lead to
                    // slow-loris-style hold attacks).
                    let permit = match global_sem.clone().try_acquire_owned() {
                        Ok(p) => p,
                        Err(_) => {
                            debug!(remote = %addr, "client: max_connections reached, closing");
                            drop(stream);
                            continue;
                        }
                    };
                    // Per-IP cap.
                    let ip = addr.ip();
                    {
                        let mut map = per_ip.lock().await;
                        let count = map.entry(ip).or_insert(0);
                        if *count >= limits.per_ip_limit {
                            debug!(remote = %addr, "client: per-IP limit reached, closing");
                            drop(stream);
                            drop(permit);
                            continue;
                        }
                        *count += 1;
                    }
                    debug!(remote = %addr, "client: inbound");
                    let _ = stream.set_nodelay(true);
                    let log = log.clone();
                    let self_label = self_label.clone();
                    let state = state.clone();
                    let network_id = network_id.clone();
                    let peer_label = addr.to_string();
                    let idle_timeout_ms = limits.idle_timeout_ms;
                    tokio::spawn(async move {
                        let _permit = permit; // dropped when this task exits
                        let result = handle_conn(
                            stream,
                            self_label,
                            peer_label,
                            log,
                            state,
                            network_id,
                            idle_timeout_ms,
                        )
                        .await;
                        // Decrement per-IP count on disconnect.
                        let mut map = per_ip.lock().await;
                        if let Some(c) = map.get_mut(&ip) {
                            if *c <= 1 {
                                map.remove(&ip);
                            } else {
                                *c -= 1;
                            }
                        }
                        drop(map);
                        if let Err(e) = result {
                            debug!(remote = %addr, err = %e, "client: conn closed");
                        }
                    });
                }
                Err(e) => {
                    warn!(err = %e, "client: accept failed");
                    tokio::time::sleep(std::time::Duration::from_millis(100)).await;
                }
            }
        }
    });
    Ok(handle)
}

/// Outcome of looking up + verifying a (`signer_pubkey_hash`, `signature`)
/// pair against the seated Authority Ring. Bumped from private to
/// `pub(crate)` in T2 so the in-crate `rpc_adapter` reuses the exact
/// gate the TCP wire uses — two ingress wires sharing one verify
/// function means a signed payload accepted by one is also accepted
/// by the other. `pub(crate)` not `pub` because `State` itself is
/// `pub(crate)`: exposing `verify_signed_intent` to external crates
/// would require exporting the daemon's whole state shape.
pub(crate) enum AuthOutcome {
    /// Signer resolved AND signature verified.
    Ok,
    /// `signer_pubkey_hash` does not match any seated Authority member.
    UnknownSigner,
    /// Signer resolved but the signature failed ML-DSA verification.
    BadSignature,
    /// The intent is a governance intent (`AdmitAuthority` /
    /// `ExitAuthority` / `EjectAuthority`), which requires the
    /// dual-signature rule — submit via `SubmitGoverned` instead.
    GovernanceRequiresCoSignature,
    /// The intent is produced only by the node itself and never accepted
    /// from a client (`EquivocationEvidence`, IQ-010 D3: the detector
    /// carries it, bounded per block; a client path would let one signer
    /// fill a block with ≈7 KB evidence entries — fifth S36 pass).
    NodeOnlyIntent,
}

/// Resolve a `signer_pubkey_hash` against the seated Authority Ring and
/// verify the detached ML-DSA-65 signature over the intent's signing
/// digest. The Validator Ring registry isn't consulted because
/// `ValidatorMember` doesn't yet carry pubkey material — extending the
/// auth surface to validator-ring submitters is tracked as a follow-up
/// (Issue #28 discussion).
///
/// Bumped to `pub(crate)` in T2 so the in-crate `rpc_adapter` reuses
/// this exact function. New ingress wires MUST call this rather than
/// reinventing the lookup + verify dance — otherwise the two wires
/// drift on what "signed intent" means and security audits get
/// nightmarish.
/// On-chain authorization envelope for a governance intent. Travels with
/// the intent inside the `BlockPayload` so EVERY committer can re-verify
/// it at the epoch-boundary apply — making governance authorization a
/// consensus rule, not just an ingress filter. A Byzantine block author
/// gains nothing by forging or omitting this: honest nodes re-verify it
/// against their own seated registry and drop the intent on failure.
#[derive(Clone, Debug, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
pub struct GovAuth {
    /// blake3 hash of the SPONSOR's ML-DSA-65 public key. Must be a
    /// seated Authority Ring member.
    pub sponsor_pubkey_hash: [u8; 32],
    /// Sponsor's detached ML-DSA-65 signature over
    /// `intent_signing_digest(network_id, &intent)`.
    pub sponsor_signature: Vec<u8>,
    /// blake3 hash of the CO-SIGNER's ML-DSA-65 public key. A SECOND,
    /// distinct seated Authority — for every governance action, including
    /// `AdmitAuthority`. (Candidate proof-of-possession is separate; see
    /// `candidate_pop_signature`.)
    pub co_signer_pubkey_hash: [u8; 32],
    /// Co-signer's detached signature over the same digest.
    pub co_signature: Vec<u8>,
    /// `AdmitAuthority` only: the CANDIDATE's proof-of-possession
    /// signature over the same digest, verified against the ML-DSA key
    /// embedded in the intent (an admit cannot be forged for a key the
    /// candidate does not hold). Empty for `ExitAuthority`/`EjectAuthority`.
    pub candidate_pop_signature: Vec<u8>,
}

/// True for the authority-management intents that require the
/// dual-signature rule.
pub(crate) fn is_governance_intent(intent: &Intent) -> bool {
    matches!(
        intent,
        Intent::AdmitAuthority { .. }
            | Intent::ExitAuthority { .. }
            | Intent::EjectAuthority { .. }
    )
}

/// True for intents only the node itself produces; no ingress wire
/// accepts them.
pub(crate) fn is_node_only_intent(intent: &Intent) -> bool {
    matches!(intent, Intent::EquivocationEvidence { .. })
}

pub(crate) async fn verify_signed_intent(
    state: &State,
    network_id: &str,
    intent: &Intent,
    signature_bytes: &[u8],
    signer_pubkey_hash: &[u8; 32],
) -> AuthOutcome {
    // Dual-signature rule (wire v3): governance intents can never be
    // authorized by a single signature — reject on this shared gate so
    // BOTH ingress wires (TCP + JSON-RPC) inherit the rule. Governed
    // submissions go through `verify_governed_intent`.
    if is_governance_intent(intent) {
        return AuthOutcome::GovernanceRequiresCoSignature;
    }
    if is_node_only_intent(intent) {
        return AuthOutcome::NodeOnlyIntent;
    }
    verify_single_signature(
        state,
        network_id,
        intent,
        signature_bytes,
        signer_pubkey_hash,
    )
    .await
}

/// Resolve one `signer_pubkey_hash` against the seated Authority Ring
/// and verify one detached ML-DSA-65 signature over the intent's
/// signing digest. No governance gate — callers decide policy.
pub(crate) async fn verify_single_signature(
    state: &State,
    network_id: &str,
    intent: &Intent,
    signature_bytes: &[u8],
    signer_pubkey_hash: &[u8; 32],
) -> AuthOutcome {
    // Authority Ring lookup. Hold the read guard only for the lookup,
    // then drop before the (CPU-heavy) signature verify.
    let pubkey_bytes_opt: Option<Vec<u8>> = {
        let registry = state.authority_registry.read().await;
        let found = registry
            .members()
            .find(|m| blake3::hash(&m.public_key_bytes).as_bytes() == signer_pubkey_hash)
            .map(|m| m.public_key_bytes.clone());
        drop(registry);
        found
    };
    let pubkey_bytes = match pubkey_bytes_opt {
        Some(b) => b,
        None => return AuthOutcome::UnknownSigner,
    };
    let pubkey = match mldsa::PublicKey::from_bytes(&pubkey_bytes) {
        Ok(pk) => pk,
        Err(_) => return AuthOutcome::UnknownSigner,
    };
    let signature = match mldsa::Signature::from_bytes(signature_bytes) {
        Ok(s) => s,
        Err(_) => return AuthOutcome::BadSignature,
    };
    let digest = intent_signing_digest(network_id, intent);
    match mldsa::verify(&digest, &signature, &pubkey) {
        Ok(()) => AuthOutcome::Ok,
        Err(_) => AuthOutcome::BadSignature,
    }
}

/// Verify a dual-signed governance intent (wire v3).
///
/// Rules:
/// - The SPONSOR must be a seated Authority Ring member and its
///   signature must verify over `intent_signing_digest`.
/// - `AdmitAuthority`: the co-signer is the CANDIDATE — its pubkey hash
///   must equal `blake3(mldsa_public_key)` for the key embedded in the
///   intent, and the co-signature must verify against that key (proof
///   of possession; an admit cannot be forged for a key the candidate
///   doesn't hold).
/// - `ExitAuthority` / `EjectAuthority`: the co-signer must be a
///   SECOND seated Authority, DISTINCT from the sponsor.
/// - Any non-governance intent is rejected (wrong endpoint).
///
/// Both signatures bind the same digest, so the domain-separation and
/// network-id replay defenses apply to each independently.
pub(crate) async fn verify_governed_intent(
    state: &State,
    network_id: &str,
    intent: &Intent,
    auth: &GovAuth,
) -> Result<(), String> {
    if !is_governance_intent(intent) {
        return Err("governed submit: not a governance intent".to_string());
    }
    // SPONSOR: a seated authority, signature valid over the digest.
    match verify_single_signature(
        state,
        network_id,
        intent,
        &auth.sponsor_signature,
        &auth.sponsor_pubkey_hash,
    )
    .await
    {
        AuthOutcome::Ok => {}
        AuthOutcome::UnknownSigner => {
            return Err("governed submit: sponsor not a seated authority".to_string());
        }
        AuthOutcome::BadSignature => {
            return Err("governed submit: bad sponsor signature".to_string());
        }
        AuthOutcome::GovernanceRequiresCoSignature | AuthOutcome::NodeOnlyIntent => {
            unreachable!("no gate in single-sig core")
        }
    }

    // CO-SIGNER: a SECOND, distinct seated authority — for every
    // governance action. This is what stops a single compromised
    // authority key (or a single Byzantine authoring node, once this
    // envelope is re-verified at commit) from unilaterally reshaping the
    // validator set.
    if auth.co_signer_pubkey_hash == auth.sponsor_pubkey_hash {
        return Err(
            "governed submit: co-signer must be a second, distinct seated authority".to_string(),
        );
    }
    match verify_single_signature(
        state,
        network_id,
        intent,
        &auth.co_signature,
        &auth.co_signer_pubkey_hash,
    )
    .await
    {
        AuthOutcome::Ok => {}
        AuthOutcome::UnknownSigner => {
            return Err("governed submit: co-signer not a seated authority".to_string());
        }
        AuthOutcome::BadSignature => {
            return Err("governed submit: bad co-signature".to_string());
        }
        AuthOutcome::GovernanceRequiresCoSignature | AuthOutcome::NodeOnlyIntent => {
            unreachable!("no gate in single-sig core")
        }
    }

    // CANDIDATE proof-of-possession (AdmitAuthority only): the key being
    // admitted must itself sign the digest, so an admit cannot be forged
    // for a key nobody holds. This is IN ADDITION to the two seated
    // authorities above, not a substitute for the second one.
    // Every signature field is exactly one ML-DSA-65 signature
    // (`Signature::from_bytes` enforces the length for the two above and
    // the candidate's below); an Exit/Eject carries no candidate field at
    // all, so the envelope cannot be padded. Checked at ingress and again
    // at commit, since both call this function (sixth S36 pass).
    if !matches!(intent, Intent::AdmitAuthority { .. }) && !auth.candidate_pop_signature.is_empty()
    {
        return Err("governed submit: candidate PoP signature on a non-admit intent".to_string());
    }
    if let Intent::AdmitAuthority {
        mldsa_public_key, ..
    } = intent
    {
        let digest = intent_signing_digest(network_id, intent);
        let pubkey = mldsa::PublicKey::from_bytes(mldsa_public_key)
            .map_err(|_| "governed submit: malformed candidate public key".to_string())?;
        let signature = mldsa::Signature::from_bytes(&auth.candidate_pop_signature)
            .map_err(|_| "governed submit: malformed candidate PoP signature".to_string())?;
        mldsa::verify(&digest, &signature, &pubkey).map_err(|_| {
            "governed submit: candidate proof-of-possession signature invalid".to_string()
        })?;
    }
    Ok(())
}

/// Default priority for intents submitted via the TCP wire — no fee
/// market yet, so every signed submission lands at priority 0 and
/// FIFO tiebreak applies via `submit_ms`. When the fee surface lands
/// (S34+), the loadgen wire will carry a `priority: u64` field and
/// this constant will retire.
const DEFAULT_INTENT_PRIORITY: u64 = 0;

fn now_ms() -> u64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_millis() as u64)
        .unwrap_or(0)
}

async fn handle_conn(
    mut stream: TcpStream,
    self_label: String,
    peer_label: String,
    log: EventLog,
    state: Arc<State>,
    network_id: String,
    idle_timeout_ms: u64,
) -> io::Result<()> {
    'conn: loop {
        let bytes = match read_frame_with_timeout(&mut stream, idle_timeout_ms).await {
            Ok(b) => b,
            Err(e) if e.kind() == io::ErrorKind::UnexpectedEof => return Ok(()),
            Err(e) => return Err(e),
        };
        let msg: ClientMessage = match crate::codec::decode_frame(&bytes) {
            Ok(m) => m,
            Err(e) => {
                let resp = ClientResponse::Err(format!("decode: {}", e));
                let _ = write_response(&mut stream, &resp).await;
                continue;
            }
        };
        match msg {
            ClientMessage::Submit {
                intent,
                signature,
                signer_pubkey_hash,
            } => {
                // Admission precheck before the signature (see SubmitBatch).
                if let Err(e) =
                    state
                        .mempool
                        .precheck(1, DEFAULT_INTENT_PRIORITY, Some(&peer_label), now_ms())
                {
                    let resp = ClientResponse::Err(format!("mempool: {}", e));
                    write_response(&mut stream, &resp).await?;
                    continue 'conn;
                }
                match verify_signed_intent(
                    &state,
                    &network_id,
                    &intent,
                    &signature,
                    &signer_pubkey_hash,
                )
                .await
                {
                    AuthOutcome::Ok => {}
                    AuthOutcome::UnknownSigner => {
                        let resp = ClientResponse::Err(
                            "auth: unknown signer (pubkey hash not in Authority Ring)".to_string(),
                        );
                        let _ = write_response(&mut stream, &resp).await;
                        return Ok(());
                    }
                    AuthOutcome::BadSignature => {
                        let resp = ClientResponse::Err("auth: bad ML-DSA-65 signature".to_string());
                        let _ = write_response(&mut stream, &resp).await;
                        return Ok(());
                    }
                    AuthOutcome::GovernanceRequiresCoSignature => {
                        let resp = ClientResponse::Err(
                            "auth: governance intents require dual signatures (SubmitGoverned)"
                                .to_string(),
                        );
                        let _ = write_response(&mut stream, &resp).await;
                        return Ok(());
                    }
                    AuthOutcome::NodeOnlyIntent => {
                        let resp = ClientResponse::Err(
                            "auth: equivocation evidence is node-generated, not client-submittable"
                                .to_string(),
                        );
                        let _ = write_response(&mut stream, &resp).await;
                        return Ok(());
                    }
                }
                let intent_hash: [u8; 32] =
                    blake3::hash(&crate::codec::encode(&intent).expect("intent serialize")).into();
                match state.mempool.submit(
                    intent,
                    DEFAULT_INTENT_PRIORITY,
                    Some(peer_label.clone()),
                    now_ms(),
                ) {
                    Ok(_) => {}
                    Err(e) => {
                        // Backpressure, not abuse: the connection stays open
                        // so the client can retry without reconnecting (at
                        // overload, closing it cost ~1k reconnects per second
                        // per validator).
                        let resp = ClientResponse::Err(format!("mempool: {}", e));
                        write_response(&mut stream, &resp).await?;
                        continue 'conn;
                    }
                }
                log.emit(
                    Event::now(&self_label, Lane::Client, "submitted").with_tx_hash(&intent_hash),
                );
                write_response(&mut stream, &ClientResponse::Ack { intent_hash }).await?;
            }
            ClientMessage::SubmitBatch {
                intents,
                signatures,
                signer_pubkey_hash,
            } => {
                if signatures.len() != intents.len() {
                    let resp = ClientResponse::Err(format!(
                        "auth: batch length mismatch ({} intents vs {} signatures)",
                        intents.len(),
                        signatures.len()
                    ));
                    let _ = write_response(&mut stream, &resp).await;
                    return Ok(());
                }
                // Admission precheck BEFORE any signature work: a batch the
                // mempool would refuse costs no ML-DSA verification (load
                // shedding at overload; the connection stays open).
                if let Err(e) = state.mempool.precheck(
                    intents.len(),
                    DEFAULT_INTENT_PRIORITY,
                    Some(&peer_label),
                    now_ms(),
                ) {
                    let resp = ClientResponse::Err(format!("mempool: {}", e));
                    write_response(&mut stream, &resp).await?;
                    continue 'conn;
                }
                // Verify every signature BEFORE pushing any intent so a
                // bad sig anywhere in the batch rejects the whole batch
                // (no partial-application surprise on the client side).
                for (intent, sig) in intents.iter().zip(signatures.iter()) {
                    match verify_signed_intent(
                        &state,
                        &network_id,
                        intent,
                        sig,
                        &signer_pubkey_hash,
                    )
                    .await
                    {
                        AuthOutcome::Ok => {}
                        AuthOutcome::UnknownSigner => {
                            let resp = ClientResponse::Err(
                                "auth: unknown signer (pubkey hash not in Authority Ring)"
                                    .to_string(),
                            );
                            let _ = write_response(&mut stream, &resp).await;
                            return Ok(());
                        }
                        AuthOutcome::BadSignature => {
                            let resp = ClientResponse::Err(
                                "auth: bad ML-DSA-65 signature in batch".to_string(),
                            );
                            let _ = write_response(&mut stream, &resp).await;
                            return Ok(());
                        }
                        AuthOutcome::GovernanceRequiresCoSignature => {
                            let resp = ClientResponse::Err(
                                "auth: governance intents require dual signatures (SubmitGoverned)"
                                    .to_string(),
                            );
                            let _ = write_response(&mut stream, &resp).await;
                            return Ok(());
                        }
                        AuthOutcome::NodeOnlyIntent => {
                            let resp = ClientResponse::Err(
                                "auth: equivocation evidence is node-generated, not client-submittable"
                                    .to_string(),
                            );
                            let _ = write_response(&mut stream, &resp).await;
                            return Ok(());
                        }
                    }
                }
                // DAG-S29.2 + A3: amortise the ack roundtrip across N
                // intents; each intent flows through `state.mempool.submit`
                // for priority/dedup/rate-limit accounting.
                let mut hashes: Vec<[u8; 32]> = Vec::with_capacity(intents.len());
                for intent in intents {
                    let intent_hash: [u8; 32] =
                        blake3::hash(&crate::codec::encode(&intent).expect("intent serialize"))
                            .into();
                    match state.mempool.submit(
                        intent,
                        DEFAULT_INTENT_PRIORITY,
                        Some(peer_label.clone()),
                        now_ms(),
                    ) {
                        Ok(_) => {}
                        Err(e) => {
                            // Backpressure: reply and keep the connection
                            // (see the single-intent path). Intents ahead of
                            // the refused one stay admitted.
                            let resp = ClientResponse::Err(format!("mempool (mid-batch): {}", e));
                            write_response(&mut stream, &resp).await?;
                            continue 'conn;
                        }
                    }
                    log.emit(
                        Event::now(&self_label, Lane::Client, "submitted")
                            .with_tx_hash(&intent_hash),
                    );
                    hashes.push(intent_hash);
                }
                write_response(
                    &mut stream,
                    &ClientResponse::AckBatch {
                        intent_hashes: hashes,
                    },
                )
                .await?;
            }
            ClientMessage::SubmitGoverned { intent, auth } => {
                if let Err(msg) = verify_governed_intent(&state, &network_id, &intent, &auth).await
                {
                    let resp = ClientResponse::Err(msg);
                    let _ = write_response(&mut stream, &resp).await;
                    return Ok(());
                }
                let intent_hash: [u8; 32] =
                    blake3::hash(&crate::codec::encode(&intent).expect("intent serialize")).into();
                // Retain the verified envelope so THIS node — the one that
                // will author the block for this intent — can attach it to
                // the BlockPayload for every committer to re-verify.
                state.remember_governance_envelope(intent_hash, auth);
                match state.mempool.submit(
                    intent,
                    DEFAULT_INTENT_PRIORITY,
                    Some(peer_label.clone()),
                    now_ms(),
                ) {
                    Ok(_) => {}
                    Err(e) => {
                        // Backpressure, not abuse: the connection stays open
                        // so the client can retry without reconnecting (at
                        // overload, closing it cost ~1k reconnects per second
                        // per validator).
                        let resp = ClientResponse::Err(format!("mempool: {}", e));
                        write_response(&mut stream, &resp).await?;
                        continue 'conn;
                    }
                }
                log.emit(
                    Event::now(&self_label, Lane::Client, "submitted").with_tx_hash(&intent_hash),
                );
                write_response(&mut stream, &ClientResponse::Ack { intent_hash }).await?;
            }
            ClientMessage::Ping(t) => {
                write_response(&mut stream, &ClientResponse::Pong(t)).await?;
            }
        }
    }
}

async fn read_frame(stream: &mut TcpStream) -> io::Result<Vec<u8>> {
    let mut len_buf = [0u8; 4];
    stream.read_exact(&mut len_buf).await?;
    let len = u32::from_be_bytes(len_buf) as usize;
    if len > crate::wire::MAX_FRAME_BYTES {
        return Err(io::Error::new(
            io::ErrorKind::InvalidData,
            format!("client frame too large: {} bytes", len),
        ));
    }
    let mut buf = vec![0u8; len];
    stream.read_exact(&mut buf).await?;
    Ok(buf)
}

/// B1 hardening: read a single frame with an idle timeout. If
/// `idle_timeout_ms == 0`, no timeout is applied (legacy behavior).
/// Otherwise the read awaits at most `idle_timeout_ms` milliseconds
/// for the next byte; on expiry returns an `io::Error` of kind
/// `TimedOut`, which the caller treats as a disconnect.
///
/// Idle timeout applies between frames, not within a frame: once the
/// 4-byte length prefix arrives we read the body to completion without
/// re-arming the timer. A patient attacker that sent the prefix and
/// then dribbled body bytes is bounded by the `MAX_FRAME_BYTES` cap
/// and tokio's default TCP read buffering — not unbounded.
async fn read_frame_with_timeout(
    stream: &mut TcpStream,
    idle_timeout_ms: u64,
) -> io::Result<Vec<u8>> {
    if idle_timeout_ms == 0 {
        return read_frame(stream).await;
    }
    match tokio::time::timeout(
        std::time::Duration::from_millis(idle_timeout_ms),
        read_frame(stream),
    )
    .await
    {
        Ok(r) => r,
        Err(_) => Err(io::Error::new(
            io::ErrorKind::TimedOut,
            format!("client: idle for >{}ms, closing", idle_timeout_ms),
        )),
    }
}

async fn write_response(stream: &mut TcpStream, resp: &ClientResponse) -> io::Result<()> {
    let bytes = crate::codec::encode_frame(resp)
        .map_err(|e| io::Error::new(io::ErrorKind::InvalidData, e.to_string()))?;
    let len = (bytes.len() as u32).to_be_bytes();
    stream.write_all(&len).await?;
    stream.write_all(&bytes).await?;
    stream.flush().await?;
    Ok(())
}

/// Client-side helper used by `suwappu-loadgen`. Wraps a single TCP
/// connection, owns an ML-DSA-65 signing key, and frames signed
/// submissions per Issue #28.
pub struct LoadGenClient {
    stream: TcpStream,
    secret_key: mldsa::SecretKey,
    public_key: mldsa::PublicKey,
    network_id: String,
}

impl LoadGenClient {
    /// Open a connection to a validator's client listen address.
    /// The submitter's ML-DSA-65 keypair MUST correspond to an
    /// `AuthorityRegistry` member on the server side; otherwise every
    /// submission will be rejected with `auth: unknown signer`.
    pub async fn connect(
        addr: SocketAddr,
        secret_key: mldsa::SecretKey,
        public_key: mldsa::PublicKey,
        network_id: String,
    ) -> io::Result<Self> {
        let stream = TcpStream::connect(addr).await?;
        let _ = stream.set_nodelay(true);
        Ok(Self {
            stream,
            secret_key,
            public_key,
            network_id,
        })
    }

    /// blake3 hash of the loadgen's ML-DSA-65 public key (the
    /// `signer_pubkey_hash` carried on every submission).
    pub fn signer_pubkey_hash(&self) -> [u8; 32] {
        signer_pubkey_hash(self.public_key.as_bytes())
    }

    /// Submit one intent and wait for the Ack.
    pub async fn submit(&mut self, intent: Intent) -> io::Result<[u8; 32]> {
        let digest = intent_signing_digest(&self.network_id, &intent);
        let signature = mldsa::sign(&digest, &self.secret_key)
            .map_err(|e| io::Error::other(format!("sign: {:?}", e)))?;
        let pkh = self.signer_pubkey_hash();
        let msg = ClientMessage::Submit {
            intent,
            signature: signature.as_bytes().to_vec(),
            signer_pubkey_hash: pkh,
        };
        let bytes = crate::codec::encode_frame(&msg)
            .map_err(|e| io::Error::new(io::ErrorKind::InvalidData, e.to_string()))?;
        let len = (bytes.len() as u32).to_be_bytes();
        self.stream.write_all(&len).await?;
        self.stream.write_all(&bytes).await?;
        self.stream.flush().await?;

        let resp_bytes = read_frame(&mut self.stream).await?;
        let resp: ClientResponse = crate::codec::decode_frame(&resp_bytes)
            .map_err(|e| io::Error::new(io::ErrorKind::InvalidData, e.to_string()))?;
        match resp {
            ClientResponse::Ack { intent_hash } => Ok(intent_hash),
            ClientResponse::Err(e) => Err(io::Error::new(io::ErrorKind::InvalidData, e)),
            ClientResponse::AckBatch { .. } | ClientResponse::Pong(_) => Err(io::Error::new(
                io::ErrorKind::InvalidData,
                "unexpected response for Submit",
            )),
        }
    }

    /// Submit one GOVERNANCE intent under the dual-signature rule.
    /// `self` signs as the SPONSOR; `co_public_key`/`co_secret_key` sign
    /// the co-signature — the candidate's keypair for `AdmitAuthority`,
    /// or a second seated authority's keypair for Exit/Eject.
    pub async fn submit_governed(
        &mut self,
        intent: Intent,
        co_public_key: &mldsa::PublicKey,
        co_secret_key: &mldsa::SecretKey,
        candidate: Option<(&mldsa::PublicKey, &mldsa::SecretKey)>,
    ) -> io::Result<[u8; 32]> {
        let digest = intent_signing_digest(&self.network_id, &intent);
        let signature = mldsa::sign(&digest, &self.secret_key)
            .map_err(|e| io::Error::other(format!("sign: {:?}", e)))?;
        let co_signature = mldsa::sign(&digest, co_secret_key)
            .map_err(|e| io::Error::other(format!("co-sign: {:?}", e)))?;
        // AdmitAuthority additionally needs the candidate's PoP signature.
        let candidate_pop_signature = match candidate {
            Some((_pk, sk)) => mldsa::sign(&digest, sk)
                .map_err(|e| io::Error::other(format!("candidate PoP sign: {:?}", e)))?
                .as_bytes()
                .to_vec(),
            None => Vec::new(),
        };
        let auth = GovAuth {
            sponsor_pubkey_hash: self.signer_pubkey_hash(),
            sponsor_signature: signature.as_bytes().to_vec(),
            co_signer_pubkey_hash: signer_pubkey_hash(co_public_key.as_bytes()),
            co_signature: co_signature.as_bytes().to_vec(),
            candidate_pop_signature,
        };
        let msg = ClientMessage::SubmitGoverned { intent, auth };
        let bytes = crate::codec::encode_frame(&msg)
            .map_err(|e| io::Error::new(io::ErrorKind::InvalidData, e.to_string()))?;
        let len = (bytes.len() as u32).to_be_bytes();
        self.stream.write_all(&len).await?;
        self.stream.write_all(&bytes).await?;
        self.stream.flush().await?;

        let resp_bytes = read_frame(&mut self.stream).await?;
        let resp: ClientResponse = crate::codec::decode_frame(&resp_bytes)
            .map_err(|e| io::Error::new(io::ErrorKind::InvalidData, e.to_string()))?;
        match resp {
            ClientResponse::Ack { intent_hash } => Ok(intent_hash),
            ClientResponse::Err(e) => Err(io::Error::new(io::ErrorKind::InvalidData, e)),
            ClientResponse::AckBatch { .. } | ClientResponse::Pong(_) => Err(io::Error::new(
                io::ErrorKind::InvalidData,
                "unexpected response for SubmitGoverned",
            )),
        }
    }

    /// Submit N intents as a single batched roundtrip (DAG-S29.2).
    /// Returns the per-intent hashes in submission order. Replaces N
    /// individual `submit` calls with one length-prefixed wire roundtrip,
    /// amortising the ack-RTT cost across the batch.
    pub async fn submit_batch(&mut self, intents: Vec<Intent>) -> io::Result<Vec<[u8; 32]>> {
        let mut signatures: Vec<Vec<u8>> = Vec::with_capacity(intents.len());
        for intent in intents.iter() {
            signatures.push(self.sign_intent(intent)?);
        }
        self.submit_signed_batch(intents, signatures).await
    }

    /// Detached ML-DSA-65 signature over `intent`'s signing digest, as
    /// `submit_batch` produces it. Lets a load generator sign ahead of a
    /// measurement window (`submit_signed_batch`).
    pub fn sign_intent(&self, intent: &Intent) -> io::Result<Vec<u8>> {
        let digest = intent_signing_digest(&self.network_id, intent);
        mldsa::sign(&digest, &self.secret_key)
            .map(|s| s.as_bytes().to_vec())
            .map_err(|e| io::Error::other(format!("sign: {:?}", e)))
    }

    /// Submit intents with signatures made earlier by `sign_intent`.
    pub async fn submit_signed_batch(
        &mut self,
        intents: Vec<Intent>,
        signatures: Vec<Vec<u8>>,
    ) -> io::Result<Vec<[u8; 32]>> {
        let pkh = self.signer_pubkey_hash();
        let msg = ClientMessage::SubmitBatch {
            intents,
            signatures,
            signer_pubkey_hash: pkh,
        };
        let bytes = crate::codec::encode_frame(&msg)
            .map_err(|e| io::Error::new(io::ErrorKind::InvalidData, e.to_string()))?;
        let len = (bytes.len() as u32).to_be_bytes();
        self.stream.write_all(&len).await?;
        self.stream.write_all(&bytes).await?;
        self.stream.flush().await?;

        let resp_bytes = read_frame(&mut self.stream).await?;
        let resp: ClientResponse = crate::codec::decode_frame(&resp_bytes)
            .map_err(|e| io::Error::new(io::ErrorKind::InvalidData, e.to_string()))?;
        match resp {
            ClientResponse::AckBatch { intent_hashes } => Ok(intent_hashes),
            ClientResponse::Err(e) => Err(io::Error::new(io::ErrorKind::InvalidData, e)),
            ClientResponse::Ack { .. } | ClientResponse::Pong(_) => Err(io::Error::new(
                io::ErrorKind::InvalidData,
                "unexpected response for SubmitBatch",
            )),
        }
    }
}

// Suppress dead-code complaints. The `outbound` HashMap import stays around
// for symmetry with future fast-path/LTP submission paths.
#[allow(dead_code)]
fn _shape_hint() -> Option<HashMap<u32, u32>> {
    None
}

#[cfg(test)]
mod tests {
    use suwappu_execution::Intent;

    use super::*;

    #[test]
    fn signing_digest_is_deterministic() {
        let intent = Intent::Transfer {
            from: [1u8; 20],
            to: [2u8; 20],
            amount: 99,
        };
        let d1 = intent_signing_digest("perf-7r", &intent);
        let d2 = intent_signing_digest("perf-7r", &intent);
        assert_eq!(d1, d2);
    }

    #[test]
    fn signing_digest_changes_with_network_id() {
        let intent = Intent::Transfer {
            from: [1u8; 20],
            to: [2u8; 20],
            amount: 99,
        };
        let d1 = intent_signing_digest("perf-7r", &intent);
        let d2 = intent_signing_digest("perf-8r", &intent);
        assert_ne!(d1, d2, "cross-network signing digests MUST differ");
    }

    #[test]
    fn signing_digest_changes_with_intent() {
        let i1 = Intent::Transfer {
            from: [1u8; 20],
            to: [2u8; 20],
            amount: 99,
        };
        let i2 = Intent::Transfer {
            from: [1u8; 20],
            to: [2u8; 20],
            amount: 100,
        };
        let d1 = intent_signing_digest("perf", &i1);
        let d2 = intent_signing_digest("perf", &i2);
        assert_ne!(d1, d2);
    }

    #[test]
    fn signing_digest_domain_tag_is_versioned() {
        // The on-wire digest is hash(DOMAIN || network_id || intent).
        // Verify the domain tag is at the front by manually computing
        // and comparing.
        let intent = Intent::Transfer {
            from: [0u8; 20],
            to: [0u8; 20],
            amount: 0,
        };
        let network_id = "n";
        let intent_bytes = crate::codec::encode(&intent).unwrap();
        let mut h = blake3::Hasher::new();
        h.update(b"SUWAPPU_INTENT_V1");
        h.update(network_id.as_bytes());
        h.update(&intent_bytes);
        let expected = *h.finalize().as_bytes();
        assert_eq!(expected, intent_signing_digest(network_id, &intent));
    }

    #[test]
    fn sign_then_verify_roundtrip() {
        let (pk, sk) = mldsa::keypair();
        let intent = Intent::Transfer {
            from: [3u8; 20],
            to: [4u8; 20],
            amount: 7,
        };
        let digest = intent_signing_digest("rt-net", &intent);
        let sig = mldsa::sign(&digest, &sk).unwrap();
        mldsa::verify(&digest, &sig, &pk).expect("genuine signature must verify");
    }

    // ----- Property tests (Issue #28) ---------------------------------
    //
    // The 10k-case proptest stays at the verify-digest boundary
    // rather than spinning up a daemon per case (which would be
    // O(seconds) per case and infeasible at 10k). The end-to-end
    // signature-gate behaviour is exercised by the dedicated
    // `client_listener_rejects_*` tokio tests in `daemon::tests`.

    use proptest::prelude::*;

    proptest! {
        // Garbage / empty signatures never verify against any keypair's
        // signing digest. This is the wire-side rejection contract:
        // `verify_signed_intent` returns BadSignature for any sig bytes
        // that aren't a genuine ML-DSA-65 output over the correct digest.
        #![proptest_config(ProptestConfig::with_cases(10_000))]
        #[test]
        fn unsigned_intent_rejected(
            sig_bytes in proptest::collection::vec(any::<u8>(), 0..256),
            from in any::<[u8; 20]>(),
            to in any::<[u8; 20]>(),
            amount in any::<u128>(),
            network_id in "[a-z0-9]{1,16}",
        ) {
            // Fresh keypair per case — proves rejection isn't an artifact
            // of one specific key.
            let (pk, _sk) = mldsa::keypair();
            let intent = Intent::Transfer { from, to, amount };
            let digest = intent_signing_digest(&network_id, &intent);
            // The random sig is essentially never a genuine signature
            // over this digest under this pubkey. A genuine ML-DSA-65
            // signature is ≥ 3000 bytes of structured output; the
            // probability of a uniform random bytestring of length
            // ≤256 being a valid signature is effectively zero.
            let sig = match mldsa::Signature::from_bytes(&sig_bytes) {
                Ok(s) => s,
                Err(_) => {
                    // Malformed signature bytes — rejection is already
                    // guaranteed at the decode step. Continue.
                    return Ok(());
                }
            };
            prop_assert!(
                mldsa::verify(&digest, &sig, &pk).is_err(),
                "garbage signature must not verify"
            );
        }
    }

    proptest! {
        // Cross-network replay: a signature made for network_id A must
        // not verify under network_id B.
        #![proptest_config(ProptestConfig::with_cases(1_000))]
        #[test]
        fn cross_network_replay_rejected(
            from in any::<[u8; 20]>(),
            to in any::<[u8; 20]>(),
            amount in any::<u128>(),
            net_a in "[a-z]{1,8}",
            net_b in "[a-z]{1,8}",
        ) {
            prop_assume!(net_a != net_b);
            let (pk, sk) = mldsa::keypair();
            let intent = Intent::Transfer { from, to, amount };
            let digest_a = intent_signing_digest(&net_a, &intent);
            let digest_b = intent_signing_digest(&net_b, &intent);
            let sig_a = mldsa::sign(&digest_a, &sk).expect("sign");
            // Genuine signature verifies on its own network.
            prop_assert!(mldsa::verify(&digest_a, &sig_a, &pk).is_ok());
            // Same signature fails verification on a different network.
            prop_assert!(mldsa::verify(&digest_b, &sig_a, &pk).is_err());
        }
    }
}
