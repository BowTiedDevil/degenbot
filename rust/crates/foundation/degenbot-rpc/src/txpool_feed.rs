//! Node txpool pending-transaction feed.
//!
//! Connects a WebSocket to the CHAIN NODE, subscribes to
//! `newPendingTransactions`, and resolves each delivered hash with
//! `eth_getTransactionByHash` over the same socket to build the full pending
//! tx. Typed [`PendingTx`](degenbot_eventhub::PendingTx) frames are published
//! on the source kind's bounded ring by the feed's
//! [`PendingTxPublisher`](degenbot_eventhub::PendingTxPublisher) — the same
//! vocabulary the `MEVBlocker` feed publishes, so the frame pipeline is
//! feed-agnostic. The ring's one view belongs to the arm's stream
//! (`degenbot_rpc::pending_tx_stream`).
//!
//! Wire notes:
//! - subscribe: `{"jsonrpc":"2.0","id":1,"method":"eth_subscribe",
//!   "params":["newPendingTransactions"]}`; the ack mirrors `id`.
//! - hash notices: `eth_subscription` whose `params.result` is the tx hash
//!   (hash-only notice is the portable geth/erigon shape; a full-tx object
//!   result is also accepted).
//! - fetch: `eth_getTransactionByHash` with a self-incrementing request id;
//!   a `null` result means the tx mined before it could be fetched, which is
//!   counted and dropped (never fatal).
//!
//! Fee normalization: a post-London endpoint always prices via max-fee caps;
//! a pre-1559 (legacy or access-list) tx's `gasPrice` is the effective fee,
//! so it fills BOTH caps (the frame's EIP-1559 fee fields become the
//! effective ceiling).
//!
//! Robustness is the shared feed pump's (`crate::feed_pump`): a frame-silent
//! socket is torn down and reconnected, any server close reconnects with the
//! capped backoff curve that resets once a session proves it can deliver
//! events. Non-1 chain ids and malformed payloads are counted, never fatal.
//! This module owns only the txpool wire — the subscribe method, the hash
//! notice and its by-hash fetch, and the typed frame.

use std::collections::HashMap;
use std::num::NonZeroUsize;
use std::sync::Arc;
use std::time::Duration;

use alloy::primitives::{Address, Bytes, B256};
use futures_util::SinkExt;
use serde_json::Value as Json;
use tokio_tungstenite::tungstenite::Message;

use degenbot_core::{op_info, op_warn, time::unix_ms};
use degenbot_eventhub::{PendingTx, PendingTxPublisher};

use crate::feed_pump::{
    hex_u128, hex_u256, hex_u64, run_loop, str_field, Count, FeedSession, FrameVerdict, PumpConfig,
    PumpCounters, PumpShared, WsStream,
};
use crate::feed_shell::{spawn_feed_loop, DeferredFeedShell};

/// The txpool feed's production ring capacity: 4096 frames.
pub const DEFAULT_RING_CAPACITY: NonZeroUsize = NonZeroUsize::new(4096).expect("4096 is non-zero");

const SUBSCRIBE_METHOD: &str = "newPendingTransactions";
/// First auto id for a hash fetch (the subscribe ack owns `SUBSCRIBE_ID`).
const FETCH_ID_BASE: u64 = 2;

#[derive(Debug, Clone)]
pub struct TxpoolFeedConfig {
    pub ws_url: String,
    pub expected_chain_id: u64,
    /// Tear down + reconnect when no frame (the subscribe ack included)
    /// arrives within the window.
    pub watchdog: Duration,
    pub ring_capacity: NonZeroUsize,
    pub reconnect_backoff: Duration,
    pub max_backoff: Duration,
}

impl TxpoolFeedConfig {
    /// Production default: the chain node WS (resolved per-ecosystem by the
    /// driver boot), 16s stall watchdog (a healthy node streams pending txs
    /// far more often than it produces heads), 4096-event ring, 250ms initial
    /// backoff capped at 5s, chain id 1 enforced.
    #[must_use]
    pub fn defaults() -> Self {
        Self {
            ws_url: String::new(),
            expected_chain_id: 1,
            watchdog: Duration::from_secs(16),
            ring_capacity: DEFAULT_RING_CAPACITY,
            reconnect_backoff: Duration::from_millis(250),
            max_backoff: Duration::from_secs(5),
        }
    }
}

/// Handle over a txpool feed pump.
///
/// [`Self::build`] provisions the pump (the publisher, the shared counters,
/// the stop channel) and spawns NOTHING; [`Self::start`] launches the
/// reconnect loop, which is the first dial. This split is what lets a host
/// mint a feed without touching the network — the deferred-I/O discipline the
/// engine's start boundary relies on.
///
/// The pump owns only the ring's publishing end: a hosted arm drains through
/// its one `PendingTxStream`, and no feed-level `drain` exists to compete with
/// that stream.
pub struct TxpoolFeed {
    /// The shared lifecycle shell (the one-shot latch, the stop channel, the
    /// launch dispatch); declared first so its `Drop` — the stop send — runs
    /// before the pump's other fields tear down.
    shell: DeferredFeedShell,
    shared: Arc<PumpShared>,
    /// The provisioning config [`Self::start`] consumes to spawn the loop.
    /// Held (not consumed at build) so provisioning stays dial-free.
    cfg: TxpoolFeedConfig,
}

#[derive(Debug, Clone, Copy, Default, PartialEq)]
pub struct TxpoolFeedStatus {
    pub connected: bool,
    pub accepted: u64,
    pub dropped_ring: u64,
    pub rejected_chain_id: u64,
    pub rejected_parse: u64,
    /// The tx mined before its hash could be fetched (`null` by-hash result).
    pub mine_misses: u64,
    pub reconnects: u64,
    pub last_event_unix_ms: u64,
}

impl From<PumpCounters> for TxpoolFeedStatus {
    fn from(c: PumpCounters) -> Self {
        Self {
            connected: c.connected,
            accepted: c.accepted,
            dropped_ring: c.dropped_ring,
            rejected_chain_id: c.rejected_chain_id,
            rejected_parse: c.rejected_parse,
            mine_misses: c.mine_misses,
            reconnects: c.reconnects,
            last_event_unix_ms: c.last_event_unix_ms,
        }
    }
}

impl TxpoolFeed {
    /// Provision the pump over its ring's publishing end, spawning nothing.
    ///
    /// The ring is opened by whoever owns the consumer end: a process host
    /// opens it on its [`degenbot_eventhub::Hub`]
    /// (`degenbot_rpc::pending_tx_stream` owns that provisioning, and is the
    /// txpool arm's only production drain). The feed owns only the publisher.
    /// [`Self::start`] launches the reconnect loop later.
    pub(crate) fn build(cfg: TxpoolFeedConfig, source: PendingTxPublisher) -> Self {
        Self {
            shell: DeferredFeedShell::new(),
            shared: Arc::new(PumpShared::new(source)),
            cfg,
        }
    }

    /// Launch the reconnect loop — the pump's first dial — exactly once. The
    /// loop's stop receiver is subscribed from the stop channel here, so a
    /// [`Self::stop`] before or after the start is honored. Spawns on the
    /// current tokio runtime when one is entered, else the crate-global
    /// runtime.
    pub(crate) fn start(&self) {
        let pump = PumpConfig::new(
            self.cfg.ws_url.clone(),
            self.cfg.watchdog,
            self.cfg.reconnect_backoff,
            self.cfg.max_backoff,
        );
        let shared = Arc::clone(&self.shared);
        let wire = TxpoolWire::new(self.cfg.expected_chain_id);
        self.shell.start_once(move |stop_rx| {
            spawn_feed_loop(async move { run_loop(pump, shared, wire, stop_rx).await });
        });
    }

    #[must_use]
    pub fn status(&self) -> TxpoolFeedStatus {
        self.shared.counters().into()
    }

    /// Politely stop the pump (idempotent).
    pub fn stop(&self) {
        self.shell.stop();
    }
}

/// The chain-node txpool wire: a hash notice resolved by an on-socket
/// `eth_getTransactionByHash` fetch (a full-tx notice needs no fetch).
struct TxpoolWire {
    expected_chain_id: u64,
    /// In-flight hash fetches: request id -> tx hash.
    fetches: HashMap<u64, B256>,
    next_fetch_id: u64,
}

impl TxpoolWire {
    fn new(expected_chain_id: u64) -> Self {
        Self {
            expected_chain_id,
            fetches: HashMap::new(),
            next_fetch_id: FETCH_ID_BASE,
        }
    }
}

impl FeedSession for TxpoolWire {
    const LABEL: &'static str = "txpool feed";
    const SUBSCRIBE_METHOD: &'static str = SUBSCRIBE_METHOD;

    async fn handle_frame(
        &mut self,
        ws: &mut WsStream,
        shared: &PumpShared,
        sub_id: Option<&str>,
        v: Json,
    ) -> FrameVerdict {
        // By-hash fetch response: the tx object (or null = mined first).
        if v.get("method").is_none() {
            let resolved = v
                .get("id")
                .and_then(Json::as_u64)
                .and_then(|id| self.fetches.remove(&id).map(|hash| (id, hash)));
            if let Some((_, hash)) = resolved {
                match v.get("result") {
                    Some(Json::Null) | None => {
                        shared.count(Count::MineMisses);
                    }
                    Some(result) => {
                        if let Some(ev) =
                            parse_full_tx(result, hash, self.expected_chain_id, shared)
                        {
                            op_info!(
                                domain = rpc,
                                hash = %ev.hash,
                                from = %ev.from,
                                to = ?ev.to,
                                chain_id = ev.chain_id,
                                gas = ev.gas,
                                nonce = ev.nonce,
                                "{}: pending tx", Self::LABEL
                            );
                            shared.push(ev);
                        }
                    }
                }
                return FrameVerdict::Continue;
            }
            shared.count(Count::RejectedParse);
            return FrameVerdict::Continue;
        }
        // Subscription notice: the hash (or, on nodes that send full
        // bodies, the tx object itself).
        let is_sub_notif = v.get("method").and_then(Json::as_str) == Some("eth_subscription");
        let sub_matches = sub_id
            .zip(v.pointer("/params/subscription").and_then(Json::as_str))
            .is_some_and(|(a, b)| a == b);
        if !(is_sub_notif && sub_matches) {
            shared.count(Count::RejectedParse);
            return FrameVerdict::Continue;
        }
        let Some(result) = v.pointer("/params/result") else {
            shared.count(Count::RejectedParse);
            return FrameVerdict::Continue;
        };
        match result {
            Json::String(hash_str) => {
                let Ok(hash) = hash_str.parse::<B256>() else {
                    shared.count(Count::RejectedParse);
                    return FrameVerdict::Continue;
                };
                let id = self.next_fetch_id;
                self.next_fetch_id = self.next_fetch_id.wrapping_add(1).max(FETCH_ID_BASE);
                self.fetches.insert(id, hash);
                let fetch_req = serde_json::json!({
                    "jsonrpc": "2.0",
                    "id": id,
                    "method": "eth_getTransactionByHash",
                    "params": [hash]
                });
                if let Err(e) = ws.send(Message::Text(fetch_req.to_string().into())).await {
                    op_warn!(domain = rpc, %e, "{}: fetch send failed", Self::LABEL);
                    return FrameVerdict::Closed;
                }
            }
            // A node delivering full bodies straight on the sub: parse it.
            Json::Object(_) => {
                let Some(hash) = result
                    .get("hash")
                    .and_then(|h| h.as_str().and_then(|s| s.parse::<B256>().ok()))
                else {
                    shared.count(Count::RejectedParse);
                    return FrameVerdict::Continue;
                };
                if let Some(ev) = parse_full_tx(result, hash, self.expected_chain_id, shared) {
                    shared.push(ev);
                }
            }
            _ => shared.count(Count::RejectedParse),
        }
        FrameVerdict::Continue
    }
}

fn parse_full_tx(
    v: &Json,
    hash: B256,
    expected_chain_id: u64,
    shared: &PumpShared,
) -> Option<PendingTx> {
    let Some(from) = str_field(v, "from").and_then(|x| x.parse::<Address>().ok()) else {
        shared.count(Count::RejectedParse);
        return None;
    };
    let chain_id = hex_u64(v.get("chainId")).unwrap_or_default();
    if chain_id != expected_chain_id {
        shared.count(Count::RejectedChainId);
        return None;
    }
    let data = v
        .get("input")
        .or_else(|| v.get("data"))
        .and_then(Json::as_str)
        .and_then(|raw| alloy::hex::decode(raw).ok())
        .map_or_default(Bytes::from);
    // `raw` is the feed's own extension (a node's tx object has no such field)
    // and it feeds the signed bytes a bundle carries. A zero-length spelling
    // ("0x", "") carries none: it is the same fact as an absent `raw` — the
    // frame reveals no signed transaction — so it lands as `None` rather than
    // `Some(empty)`, which the capture pair's loader refuses ("zero bytes are
    // present but are not a transaction") and would drop the whole captured
    // frame from reload. Every OTHER present spelling must read: the loader
    // refuses a present non-string or undecodable `raw_signed_tx` and drops that
    // line too, so folding one into the omission would capture a frame the
    // corpus then refuses — silent loss either way. The present/present-but-
    // unreadable split is the sibling `to`/`value` arms': reject the frame.
    let raw_signed_tx = match v.get("raw") {
        None | Some(Json::Null) => None,
        Some(x) => {
            let Some(bytes) = x.as_str().and_then(|s| alloy::hex::decode(s).ok()) else {
                shared.count(Count::RejectedParse);
                return None;
            };
            Some(Bytes::from(bytes)).filter(|bytes: &Bytes| !bytes.is_empty())
        }
    };
    // The access list is a FACT the frame vocabulary carries, and the capture
    // loader preserves it only in its readable shape (a JSON array: a present
    // non-array drops the whole captured line). Passing a node's spelling
    // through verbatim therefore let a live frame vanish at reload. Keep the
    // same absent/present split as `to`/`value`: absent (or null) is the
    // documented omission, an array is delivered verbatim, anything else present
    // rejects the frame.
    let access_list = match v.get("accessList") {
        None | Some(Json::Null) => Json::Null,
        Some(x) if x.is_array() => x.clone(),
        Some(_) => {
            shared.count(Count::RejectedParse);
            return None;
        }
    };
    // Fee normalization: resource pricing collapses to the EIP-1559 caps.
    // 1559 -> direct; legacy/access-list -> the gas price IS the effective
    // fee, so it fills both caps.
    let max_fee = hex_u128(v.get("maxFeePerGas"));
    let max_priority = hex_u128(v.get("maxPriorityFeePerGas"));
    let (max_fee, max_priority) = if let (Some(f), Some(p)) = (max_fee, max_priority) {
        (f, p)
    } else {
        let Some(price) = hex_u128(v.get("gasPrice")) else {
            shared.count(Count::RejectedParse);
            return None;
        };
        (price, price)
    };
    Some(PendingTx {
        chain_id,
        from,
        to: str_field(v, "to").and_then(|x| x.parse::<Address>().ok()),
        value: v
            .get("value")
            .and_then(Json::as_str)
            .map_or_default(hex_u256)
            .unwrap_or_default(),
        data,
        gas: hex_u64(v.get("gas")).unwrap_or_default(),
        max_fee_per_gas: max_fee,
        max_priority_fee_per_gas: max_priority,
        nonce: hex_u64(v.get("nonce")).unwrap_or_default(),
        hash,
        access_list,
        tx_type: hex_u64(v.get("type"))
            .and_then(|t| u8::try_from(t).ok())
            .unwrap_or_default(),
        received_unix_ms: unix_ms(),
        raw_signed_tx,
    })
}

#[cfg(test)]
mod tests {
    use super::parse_full_tx;
    use crate::feed_pump::PumpShared;
    use alloy::primitives::{Bytes, B256};
    use degenbot_eventhub::detached_pending_ring;
    use serde_json::Value as Json;
    use std::num::NonZeroUsize;

    /// One `eth_getTransactionByHash` body in the node's own shape, with the
    /// feed's `raw` extension spelled by the caller.
    fn body(raw: Option<&str>) -> Json {
        let mut obj = serde_json::json!({
            "from": "0x5c603b8a137a40426e0ddfa981ec10c245af080e",
            "to": "0x30b28ed8aa581fbc0191c3b532b0697773070e97",
            "chainId": "0x1",
            "gasPrice": "0x3b9aca00",
            "gas": "0x33450",
            "nonce": "0x7",
            "value": "0x5",
            "input": "0xdeadbeef",
            "type": "0x2",
        });
        if let Some(raw) = raw {
            obj["raw"] = Json::from(raw);
        }
        obj
    }

    /// Counters over a ring nobody drains: `parse_full_tx` only classifies, so
    /// the smallest legal capacity carries the whole test.
    fn shared() -> PumpShared {
        let (publisher, _view) = detached_pending_ring(NonZeroUsize::MIN);
        PumpShared::new(publisher)
    }

    /// A zero-byte `raw` spelling carries no wire bytes, and the capture pair's
    /// loader refuses zero bytes ("zero bytes are present but are not a
    /// transaction"), so leaving it as `Some(empty)` made a captured frame
    /// vanish from reload. An empty spelling is the same fact as an absent
    /// `raw` — the frame reveals no signed bytes — so it lands as the omission.
    #[test]
    #[expect(clippy::expect_used, reason = "test fixtures fail loudly")]
    fn an_empty_raw_spelling_is_the_unsigned_omission_not_zero_bytes() {
        let hash = B256::repeat_byte(0x33);

        // Absent, and the two spellings of zero bytes.
        for raw in [None, Some(""), Some("0x")] {
            let shared = shared();
            let ev = parse_full_tx(&body(raw), hash, 1, &shared)
                .expect("a frame whose raw spelling carries no bytes still parses");
            assert_eq!(
                ev.raw_signed_tx, None,
                "raw {raw:?} reveals no signed bytes: it is the omission, not Some(empty)"
            );
            assert_eq!(
                shared.counters().rejected_parse,
                0,
                "raw {raw:?} is a fact about the frame, not a malformed payload"
            );
        }

        // A non-empty encoding is the target's wire bytes, verbatim.
        let shared = shared();
        let ev = parse_full_tx(&body(Some("0x02f872")), hash, 1, &shared).expect("a signed frame");
        assert_eq!(ev.raw_signed_tx, Some(Bytes::from(vec![0x02, 0xf8, 0x72])));
    }

    /// The same body with one slot PRESENT and spelled by the caller.
    fn with_slot(mut obj: Json, slot: &str, value: Json) -> Json {
        obj[slot] = value;
        obj
    }

    /// The capture pair's loader (`frame_pipeline::parse_frame_line`) keeps one
    /// absent/present split for the access list: absent (or null) is the
    /// documented omission, a JSON ARRAY is the readable shape, and ANY other
    /// present spelling drops the whole line. A live frame carrying one would
    /// therefore be captured and then vanish at reload — silent corpus loss — so
    /// the feed rejects it by count, exactly as the sibling `to`/`value` arms do.
    #[test]
    #[expect(clippy::expect_used, reason = "test fixtures fail loudly")]
    fn a_present_but_unreadable_access_list_is_rejected_not_captured() {
        let hash = B256::repeat_byte(0x44);

        // The readable shapes: absent, null, and arrays (empty included).
        for slot in [
            None,
            Some(Json::Null),
            Some(serde_json::json!([])),
            Some(serde_json::json!([{
                "address": "0x30b28ed8aa581fbc0191c3b532b0697773070e97",
                "storageKeys": [],
            }])),
        ] {
            let shared = shared();
            let obj = match slot.clone() {
                None => body(None),
                Some(value) => with_slot(body(None), "accessList", value),
            };
            let ev = parse_full_tx(&obj, hash, 1, &shared).expect("a readable access list parses");
            assert_eq!(
                ev.access_list,
                slot.unwrap_or(Json::Null),
                "a readable access list is preserved as delivered"
            );
            assert_eq!(
                shared.counters().rejected_parse,
                0,
                "a readable access list is a fact about the frame, not a malformed payload"
            );
        }

        // Every other present spelling is unreadable on the capture line.
        for bad in [
            serde_json::json!("0x"),
            serde_json::json!("[]"),
            serde_json::json!(7),
            serde_json::json!({ "address": "0x30b28ed8aa581fbc0191c3b532b0697773070e97" }),
            serde_json::json!(true),
        ] {
            let shared = shared();
            let ev = parse_full_tx(
                &with_slot(body(None), "accessList", bad.clone()),
                hash,
                1,
                &shared,
            );
            assert!(
                ev.is_none(),
                "accessList {bad} is present but unreadable: the frame must be rejected, not captured"
            );
            assert_eq!(
                shared.counters().rejected_parse,
                1,
                "accessList {bad} is a parse reject"
            );
        }
    }

    /// A `raw` that is present and does not decode is not an unsigned frame.
    /// Reading it as the omission would capture a signed-transaction frame as one
    /// that reveals no bytes — the same silent corpus loss the empty spelling
    /// above avoids — so any present-but-unreadable spelling rejects the frame.
    #[test]
    #[expect(clippy::expect_used, reason = "test fixtures fail loudly")]
    fn a_present_but_unreadable_raw_is_rejected_not_the_omission() {
        let hash = B256::repeat_byte(0x55);

        for bad in [
            serde_json::json!(1234),
            serde_json::json!({}),
            serde_json::json!(["0x02f872"]),
            serde_json::json!(true),
            serde_json::json!("0x02f87"),
            serde_json::json!("0x0x02f872"),
            serde_json::json!("0xzz"),
        ] {
            let shared = shared();
            let ev = parse_full_tx(&with_slot(body(None), "raw", bad.clone()), hash, 1, &shared);
            assert!(
                ev.is_none(),
                "raw {bad} is present but unreadable: the frame must be rejected, not read as unsigned"
            );
            assert_eq!(
                shared.counters().rejected_parse,
                1,
                "raw {bad} is a parse reject"
            );
        }

        // A bare (prefix-free) encoding still decodes: the spelling is the
        // caller's, the bytes are the fact.
        let shared = shared();
        let ev = parse_full_tx(
            &with_slot(body(None), "raw", serde_json::json!("02f872")),
            hash,
            1,
            &shared,
        )
        .expect("a bare hex spelling decodes");
        assert_eq!(ev.raw_signed_tx, Some(Bytes::from(vec![0x02, 0xf8, 0x72])));
    }
}
