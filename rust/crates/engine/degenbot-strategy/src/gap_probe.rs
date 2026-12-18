//! Gap-prefix hydration probes: sample the four RPC lanes the
//! quarantine task relies on (per-sender only, NEVER a full-pool scan) and
//! emit their latency/presence evidence through the JSONL trace. The honest
//! cost model of gap rescue is measured here, not retro-fitted after the FSM
//! ships.

use std::sync::Arc;
use std::time::Instant;

use alloy::eips::{BlockId, BlockNumberOrTag};
use alloy::primitives::Address;
use degenbot_rpc::provider::AlloyProvider;

/// Per-lane latency + whether the lane returned usable evidence.
#[derive(Debug, Clone, Copy, serde::Serialize)]
pub struct LaneResult {
    /// Wall-clock of the underlying JSON-RPC call.
    pub ms: u64,
    /// The lane returned valid data (`u64::MAX` sentinel means no usable value).
    pub valid: bool,
}

/// One quarantine-boundary probe: four lanes sampled against one sender.
#[derive(Debug, Clone, serde::Serialize)]
pub struct GapProbeOutcome {
    /// `eth_getTransactionCount(sender, "latest")` evidence.
    pub latest_count: LaneResult,
    /// Parent-state nonce (`u64::MAX` when the lane did not answer).
    pub latest_nonce: u64,
    /// `eth_getTransactionCount(sender, "pending")` evidence.
    pub pending_count: LaneResult,
    pub pending_nonce: u64,
    /// First gap-nonce fetch (`eth_getTransactionBySenderAndNonce`): wired
    /// fast lookup for one missing predecessor.
    pub gap_first: LaneResult,
    pub gap_first_present: bool,
    /// `txpool_contentFrom(sender)`: presence check (pending ∪ queued); the
    /// actual payload decoding lives with the quarantine task.
    pub pool_entry: LaneResult,
    pub pool_entry_present: bool,
}

/// One sender's gap-boundary probe operations. Cheap: at most one call per
/// lane per invocation.
pub struct GapProbe {
    /// The chain node the driver reads through. The probe speaks its raw
    /// methods on the same provider every other chain read uses, so a lane can
    /// never be sampled over a transport the driver does not otherwise hold.
    provider: Arc<AlloyProvider>,
}

impl GapProbe {
    /// Wrap the chain node the driver already carries (NOT the relay socket —
    /// pool evidence and nonce provisioning chain-side only).
    #[must_use]
    pub fn new(provider: Arc<AlloyProvider>) -> Self {
        Self { provider }
    }

    /// Sample all four lanes once at the boundary between the chain head's
    /// account nonce and a relayed frame's nonce. Returns each lane's latency
    /// and presence evidence. The relayed claim is not consulted: the lanes
    /// read the chain's own nonce state.
    pub async fn probe_gap(&self, sender: Address, claimed: u64) -> GapProbeOutcome {
        let _ = claimed;
        let t = Instant::now();
        let latest = self.nonce_of(sender, BlockNumberOrTag::Latest).await;
        let latest_ms = elapsed_ms(&t);
        let latest_nonce = latest.unwrap_or(u64::MAX);

        let t = Instant::now();
        let pending = self.nonce_of(sender, BlockNumberOrTag::Pending).await;
        let pending_ms = elapsed_ms(&t);
        let pending_nonce = pending.unwrap_or(u64::MAX);

        let t = Instant::now();
        let expected = latest_nonce;
        let first = self
            .provider
            .get_transaction_by_sender_nonce(sender, expected)
            .await;
        let gap_first_ms = elapsed_ms(&t);
        let gap_first_present = first.as_ref().is_ok_and(Option::is_some);

        let t = Instant::now();
        let entry = self.provider.txpool_content_from(sender).await;
        let pool_entry_ms = elapsed_ms(&t);
        let pool_entry_present = entry
            .as_ref()
            .is_ok_and(|content| !content.pending.is_empty() || !content.queued.is_empty());

        GapProbeOutcome {
            latest_count: LaneResult {
                ms: latest_ms,
                valid: latest.is_some(),
            },
            latest_nonce,
            pending_count: LaneResult {
                ms: pending_ms,
                valid: pending.is_some(),
            },
            pending_nonce,
            gap_first: LaneResult {
                ms: gap_first_ms,
                valid: first.is_ok(),
            },
            gap_first_present,
            pool_entry: LaneResult {
                ms: pool_entry_ms,
                valid: entry.is_ok(),
            },
            pool_entry_present,
        }
    }

    /// `eth_getTransactionCount` at `block` (a tag: `latest` or `pending`).
    /// `None` is an unanswered or unparsable lane, which the outcome reports
    /// as the `u64::MAX` sentinel rather than a nonce.
    async fn nonce_of(&self, sender: Address, block: BlockNumberOrTag) -> Option<u64> {
        self.provider
            .get_transaction_count(&sender, Some(BlockId::Number(block)))
            .await
            .ok()
    }
}

/// A JSON-RPC quantity (`"0x1f"`) as a `u64`, under the workspace's one prefix
/// rule ([`degenbot_core::hex_utils::strip_hex_prefix`]): at most one `0x`/`0X`,
/// a second refused. `trim_start_matches` stripped EVERY repeat, so `0x0x1f`
/// read as 31 — a spelling no endpoint returns, taken as evidence.
///
/// A nonce lane that answers with a value too wide for `u64` is NO evidence,
/// not a saturated one: the callers turn `None` into a skipped tick, so a
/// fabricated `u64::MAX` would read as consumption.
#[must_use]
pub fn quantity_u64(value: &serde_json::Value) -> Option<u64> {
    let body = degenbot_core::hex_utils::strip_hex_prefix(value.as_str()?).ok()?;
    u64::from_str_radix(body, 16).ok()
}

fn elapsed_ms(start: &Instant) -> u64 {
    u64::try_from(start.elapsed().as_millis()).unwrap_or(u64::MAX)
}

#[cfg(test)]
mod tests {
    use super::quantity_u64;

    /// The quantity door holds the workspace's one prefix rule: `0x`/`0X` once.
    /// `trim_start_matches` stripped EVERY repeat, so `0x0x1f` read as 31 — a
    /// nonce spelling no JSON-RPC endpoint returns, accepted as consumption
    /// evidence the probe would then act on.
    #[test]
    fn a_second_prefix_is_not_a_quantity() {
        assert_eq!(quantity_u64(&serde_json::json!("0x1f")), Some(31));
        assert_eq!(quantity_u64(&serde_json::json!("0X1f")), Some(31));
        for spelling in ["0x0x", "0x0X", "0X0x", "0X0X"] {
            let value = format!("{spelling}1f");
            assert_eq!(
                quantity_u64(&serde_json::json!(value)),
                None,
                "{value} is not a quantity"
            );
        }
        assert_eq!(quantity_u64(&serde_json::json!("latest")), None);
        assert_eq!(quantity_u64(&serde_json::json!(31)), None);
    }
}

#[cfg(test)]
#[expect(clippy::expect_used)]
mod typed_probe_tests {
    use super::*;
    use crate::test_support::recording_ipc_node;
    use std::sync::Mutex;

    fn transcript() -> Arc<Mutex<Vec<(String, serde_json::Value)>>> {
        Arc::new(Mutex::new(Vec::new()))
    }

    /// Every probe lane travels through its typed wrapper with exactly the raw
    /// wire params: `[sender, "latest"]`, `[sender, "pending"]`,
    /// `[sender, "0x<nonce>"]`, and `[sender]`.
    #[tokio::test]
    async fn probe_gap_sends_the_exact_wire_params_and_reports_presence() {
        let dir = tempfile::tempdir().expect("temp dir");
        let sender = Address::from([0x11; 20]);
        let transcript = transcript();
        let reply_transcript = Arc::clone(&transcript);
        let (path, logged_params) = recording_ipc_node(dir.path(), move |method, params| {
            reply_transcript
                .lock()
                .expect("transcript lock")
                .push((method.to_string(), params.clone()));
            match method {
                "eth_getTransactionCount" => {
                    match params.get(1).and_then(serde_json::Value::as_str) {
                        Some("latest") => Ok(serde_json::json!("0x1e")),
                        Some("pending") => Ok(serde_json::json!("0x20")),
                        other => Err((-32_602, format!("unexpected tag: {other:?}"))),
                    }
                }
                "eth_getTransactionBySenderAndNonce" => {
                    Ok(serde_json::json!({"hash": "0x00", "nonce": "0x1e"}))
                }
                "txpool_contentFrom" => Ok(serde_json::json!({
                    "pending": {"0x1e": {"hash": "0xdead"}},
                    "queued": {},
                })),
                other => Err((-32_601, format!("unexpected method: {other}"))),
            }
        });
        let provider = Arc::new(
            AlloyProvider::new(&format!("ipc://{}", path.display()), 0)
                .await
                .expect("provider builds over the scripted IPC node"),
        );

        let outcome = GapProbe::new(provider).probe_gap(sender, 0x1e).await;

        assert_eq!(outcome.latest_nonce, 0x1e);
        assert_eq!(outcome.pending_nonce, 0x20);
        assert!(outcome.latest_count.valid && outcome.pending_count.valid);
        assert!(outcome.gap_first.valid && outcome.gap_first_present);
        assert!(outcome.pool_entry.valid && outcome.pool_entry_present);

        let transcript = transcript.lock().expect("transcript lock").clone();
        let methods: Vec<&str> = transcript
            .iter()
            .map(|(method, _)| method.as_str())
            .collect();
        assert_eq!(
            methods,
            vec![
                "eth_getTransactionCount",
                "eth_getTransactionCount",
                "eth_getTransactionBySenderAndNonce",
                "txpool_contentFrom",
            ]
        );
        let sender_wire = format!("0x{}", alloy::hex::encode(sender.as_slice()));
        assert_eq!(
            transcript[0].1,
            serde_json::json!([sender_wire.clone(), "latest"])
        );
        assert_eq!(
            transcript[1].1,
            serde_json::json!([sender_wire.clone(), "pending"])
        );
        assert_eq!(
            transcript[2].1,
            serde_json::json!([sender_wire.clone(), "0x1e"])
        );
        assert_eq!(transcript[3].1, serde_json::json!([sender_wire]));
        assert_eq!(logged_params.lock().expect("log lock").len(), 4);
    }

    /// A null predecessor and an empty pool are answered lanes with no
    /// presence, never lane failures; the pending nonce is still decoded.
    #[tokio::test]
    async fn probe_gap_reports_absent_predecessor_and_empty_pool_without_lane_failure() {
        let dir = tempfile::tempdir().expect("temp dir");
        let sender = Address::from([0x22; 20]);
        let transcript = transcript();
        let reply_transcript = Arc::clone(&transcript);
        let (path, _) = recording_ipc_node(dir.path(), move |method, params| {
            reply_transcript
                .lock()
                .expect("transcript lock")
                .push((method.to_string(), params.clone()));
            match method {
                "eth_getTransactionCount" => {
                    match params.get(1).and_then(serde_json::Value::as_str) {
                        Some("latest") => Ok(serde_json::json!("0x5")),
                        Some("pending") => Ok(serde_json::json!("0x6")),
                        other => Err((-32_602, format!("unexpected tag: {other:?}"))),
                    }
                }
                "eth_getTransactionBySenderAndNonce" => Ok(serde_json::Value::Null),
                "txpool_contentFrom" => Ok(serde_json::json!({"pending": {}, "queued": {}})),
                other => Err((-32_601, format!("unexpected method: {other}"))),
            }
        });
        let provider = Arc::new(
            AlloyProvider::new(&format!("ipc://{}", path.display()), 0)
                .await
                .expect("provider builds over the scripted IPC node"),
        );

        let outcome = GapProbe::new(provider).probe_gap(sender, 0x5).await;

        assert_eq!(outcome.latest_nonce, 5);
        assert_eq!(outcome.pending_nonce, 6);
        assert!(outcome.latest_count.valid && outcome.pending_count.valid);
        assert!(
            outcome.gap_first.valid && !outcome.gap_first_present,
            "a null predecessor is a valid absent lane"
        );
        assert!(
            outcome.pool_entry.valid && !outcome.pool_entry_present,
            "an empty pool is a valid absent lane"
        );
        let transcript = transcript.lock().expect("transcript lock").clone();
        assert_eq!(
            transcript[2].1,
            serde_json::json!([
                format!("0x{}", alloy::hex::encode(sender.as_slice())),
                "0x5"
            ])
        );
    }
}
