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
//!   counted and dropped (never fatal). A reply with no `result` at all — a
//!   JSON-RPC error — states no such thing and is counted as a parse reject.
//! - the gas limit and the EIP-2718 `type` are REQUIRED: the frame vocabulary
//!   carries no sound default for either, so a body that omits one is refused
//!   and counted, never captured as the zero the wire did not send.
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

use alloy::primitives::{Address, Bytes, B256, U256};
use futures_util::SinkExt;
use serde_json::Value as Json;
use tokio_tungstenite::tungstenite::Message;

use degenbot_core::{op_info, op_warn, time::unix_ms};
use degenbot_eventhub::{PendingTx, PendingTxPublisher};

use crate::feed_pump::{
    hex_u128, hex_u256, hex_u64, raw_wire_bytes, run_loop, str_field, Count, FeedSession,
    FrameVerdict, PumpConfig, PumpCounters, PumpShared, WsStream,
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

    /// Whether this frame is a JSON-RPC error, which the wire REFUSES before any
    /// arm reads its `result`: an upstream can echo a partial body alongside the
    /// `error`, and reading that result publishes a transaction — or spends the
    /// mine-miss counter — on a lookup that failed. A failed fetch retires its id
    /// here too, so no reply can match a request the node already refused.
    fn refuse_error_frame(&mut self, shared: &PumpShared, v: &Json) -> bool {
        if v.get("error").is_none_or(Json::is_null) {
            return false;
        }
        if let Some(id) = v.get("id").and_then(Json::as_u64) {
            self.fetches.remove(&id);
        }
        op_warn!(
            domain = rpc,
            error = ?v
                .get("error")
                .and_then(|e| e.get("message"))
                .and_then(Json::as_str),
            result_present = v.get("result").is_some(),
            "{}: error frame refused",
            Self::LABEL
        );
        shared.count(Count::RejectedParse);
        true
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
        // The error refusal is the FIRST classification: no arm may read past it.
        if self.refuse_error_frame(shared, &v) {
            return FrameVerdict::Continue;
        }
        // By-hash fetch response: the tx object (or null = mined first).
        if v.get("method").is_none() {
            let resolved = v
                .get("id")
                .and_then(Json::as_u64)
                .and_then(|id| self.fetches.remove(&id).map(|hash| (id, hash)));
            if let Some((_, hash)) = resolved {
                match v.get("result") {
                    // `null` is the node's own statement that the hash is no
                    // longer pending: the tx mined before the fetch arrived.
                    Some(Json::Null) => {
                        shared.count(Count::MineMisses);
                    }
                    // No `result` at all is NOT that statement. A JSON-RPC
                    // error reply carries only `error`, so counting it as a
                    // mine miss manufactured "mined first" from a failed fetch.
                    None => {
                        shared.count(Count::RejectedParse);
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

/// One frame quantity under the capture pair's whole absent/present split:
/// ABSENT (or JSON null) is the documented omission and keeps `default`, a
/// PRESENT spelling must read through `read`, and one that does not REFUSES the
/// frame — counted here so no arm can forget it.
///
/// The omission and the refusal are separate outcomes because folding them
/// together is exactly the silent-default family: `frame_pipeline::parse_frame_line`
/// keeps this same split, so a spelling folded into the default would emit a
/// value the wire never sent, and the replay corpus would carry a transaction
/// that never existed.
fn quantity_field<T>(
    shared: &PumpShared,
    v: &Json,
    key: &str,
    default: T,
    read: impl FnOnce(&Json) -> Option<T>,
) -> Option<T> {
    let Some(present) = v.get(key).filter(|value| !value.is_null()) else {
        return Some(default);
    };
    let Some(value) = read(present) else {
        shared.count(Count::RejectedParse);
        return None;
    };
    Some(value)
}

/// A frame quantity's wire spelling: at most one `0x` prefix and a NON-EMPTY
/// body. The empty body needs its own refuse because `ruint`'s
/// `from_str_radix("", 16)` answers ZERO: without this, `"value": ""` and
/// `"value": "0x"` would land as the quantity zero the wire never sent.
/// `frame_pipeline::quantity` refuses the empty body for exactly this reason.
fn hex_quantity(s: &str) -> Option<U256> {
    if s.strip_prefix("0x").unwrap_or(s).is_empty() {
        return None;
    }
    hex_u256(s)
}

/// One frame fee CAP under the capture pair's absent/present split, with the
/// ABSENCE kept distinct from the refusal: `Ok(None)` is the omission a
/// pre-1559 (legacy or access-list) transaction makes and that the `gasPrice`
/// fallback prices, `Ok(Some(cap))` is a stated cap, and `Err(())` is a
/// present spelling that does not read — a malformed frame, never the sibling
/// fee's value wearing the cap's name.
fn cap_field(v: &Json, key: &str) -> Result<Option<u128>, ()> {
    let Some(present) = v.get(key).filter(|value| !value.is_null()) else {
        return Ok(None);
    };
    hex_u128(Some(present)).map(Some).ok_or(())
}

/// One frame quantity the wire MUST state. The frame vocabulary has no sound
/// default for these — a gas limit the wire never sent is not zero gas, and a
/// missing EIP-2718 type is not legacy 0 — so an ABSENT (or null) spelling is
/// refused exactly as an unreadable one is, the direction the chain statement
/// already takes. The capture loader's defaults for such keys therefore describe
/// hand-authored lines only: a frame a feed emits always carries both, so a
/// fabricated zero can never reach the replay corpus.
fn required_quantity_field<T>(
    shared: &PumpShared,
    v: &Json,
    key: &str,
    read: impl FnOnce(&Json) -> Option<T>,
) -> Option<T> {
    let Some(present) = v.get(key).filter(|value| !value.is_null()) else {
        shared.count(Count::RejectedParse);
        return None;
    };
    let Some(value) = read(present) else {
        shared.count(Count::RejectedParse);
        return None;
    };
    Some(value)
}

/// A frame byte (the EIP-2718 type): the wire must state one, and a value wider
/// than its byte is a malformed frame, not legacy type 0.
fn required_byte_field(shared: &PumpShared, v: &Json, key: &str) -> Option<u8> {
    let value = required_quantity_field(shared, v, key, |x| hex_u64(Some(x)))?;
    let Ok(byte) = u8::try_from(value) else {
        shared.count(Count::RejectedParse);
        return None;
    };
    Some(byte)
}

/// The frame's calldata: `input` and `data` are one fact under two spellings,
/// and a node may spell it either way. `input` SHADOWS `data` when present, so
/// an unreadable spelling refuses the frame instead of emitting the shadowed
/// field's bytes. The readable shapes are the capture loader's `data` ones:
/// absent (or null) is empty calldata, and the empty string IS empty calldata.
fn calldata(v: &Json, shared: &PumpShared) -> Option<Bytes> {
    let selected = match v.get("input") {
        None | Some(Json::Null) => v.get("data"),
        Some(input) => Some(input),
    };
    let Some(x) = selected.filter(|value| !value.is_null()) else {
        return Some(Bytes::new());
    };
    let Some(bytes) = x.as_str().and_then(|s| alloy::hex::decode(s).ok()) else {
        shared.count(Count::RejectedParse);
        return None;
    };
    Some(Bytes::from(bytes))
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
    // A chain statement is what attributes the frame to this feed's chain:
    // absent, null and every unreadable present spelling are malformed frames,
    // while a readable id that is not this feed's is the chain gate's own reject.
    // No sentinel stands in for the omission — a chain id the wire never stated
    // is not chain 0.
    let chain_id = match v.get("chainId") {
        None | Some(Json::Null) => {
            shared.count(Count::RejectedParse);
            return None;
        }
        Some(x) => {
            let Some(id) = hex_u64(Some(x)) else {
                shared.count(Count::RejectedParse);
                return None;
            };
            id
        }
    };
    if chain_id != expected_chain_id {
        shared.count(Count::RejectedChainId);
        return None;
    }
    // `to` has three states and each one replays as a DIFFERENT transaction: an
    // ABSENT target (no key, or JSON null) is a contract creation — the
    // capture's own spelling of one — a readable address is the call target, and
    // any OTHER present spelling (a number, or the empty string, which names no
    // account) is a malformed frame. Folding one into the creation arm would
    // capture a transaction the wire never sent.
    let to = match v.get("to") {
        None | Some(Json::Null) => None,
        Some(x) => {
            let Some(address) = x.as_str().and_then(|s| s.parse::<Address>().ok()) else {
                shared.count(Count::RejectedParse);
                return None;
            };
            Some(address)
        }
    };
    let data = calldata(v, shared)?;
    // The zero-byte rule's one home is `feed_pump::raw_wire_bytes`, shared with
    // the backrun feed: `""`/`"0x"` ARE the unsigned omission, and any other
    // present but unreadable spelling refuses the frame.
    let raw_signed_tx = raw_wire_bytes(shared, v)?;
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
    // fee, so it fills both caps. The fallback is for an ABSENT cap only: a cap
    // the wire spelled and that does not read is a malformed frame, and reading
    // it as absent replaced one field's spelling with another field's value.
    let (Ok(max_fee), Ok(max_priority)) = (
        cap_field(v, "maxFeePerGas"),
        cap_field(v, "maxPriorityFeePerGas"),
    ) else {
        shared.count(Count::RejectedParse);
        return None;
    };
    let (max_fee, max_priority) = if let (Some(f), Some(p)) = (max_fee, max_priority) {
        (f, p)
    } else {
        let Some(price) = hex_u128(v.get("gasPrice")) else {
            shared.count(Count::RejectedParse);
            return None;
        };
        (price, price)
    };
    // Every remaining quantity keeps that same split: absent (or null) is the
    // documented omission and keeps the frame's default, a present one must read
    // — never a default standing in for a spelling the wire did send.
    let value = quantity_field(shared, v, "value", U256::ZERO, |x| {
        x.as_str().and_then(hex_quantity)
    })?;
    let gas = required_quantity_field(shared, v, "gas", |x| hex_u64(Some(x)))?;
    let nonce = quantity_field(shared, v, "nonce", 0_u64, |x| hex_u64(Some(x)))?;
    let tx_type = required_byte_field(shared, v, "type")?;
    Some(PendingTx {
        chain_id,
        from,
        to,
        value,
        data,
        gas,
        max_fee_per_gas: max_fee,
        max_priority_fee_per_gas: max_priority,
        nonce,
        hash,
        access_list,
        tx_type,
        received_unix_ms: unix_ms(),
        raw_signed_tx,
    })
}

/// The feed-parse probe for a DOWNSTREAM crate's tests (crate feature
/// `test-utils`): one wire body through this feed's own arms, with the
/// parse-reject count the arms spent. A library crate's `#[cfg(test)]` is
/// invisible to its consumers, so this is the seam that lets the capture pair's
/// cross-crate round trip drive the REAL feed parse instead of a copy of it.
#[cfg(any(test, feature = "test-utils"))]
#[must_use]
pub fn probe_wire_parse(v: &Json, hash: B256, expected_chain_id: u64) -> (Option<PendingTx>, u64) {
    let shared = PumpShared::new(degenbot_eventhub::detached_pending_ring(NonZeroUsize::MIN).0);
    let tx = parse_full_tx(v, hash, expected_chain_id, &shared);
    (tx, shared.counters().rejected_parse)
}

#[cfg(test)]
mod tests {
    use super::{parse_full_tx, TxpoolWire};
    use crate::feed_pump::{FeedSession as _, FrameVerdict, PumpShared, WsStream};
    use alloy::primitives::{Bytes, B256, U256};
    use degenbot_eventhub::detached_pending_ring;
    use serde_json::Value as Json;
    use std::num::NonZeroUsize;
    use tokio_tungstenite::tungstenite::client::IntoClientRequest;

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

    /// The zero-byte rule's one home is `feed_pump::raw_wire_bytes`: `""` and
    /// `"0x"` ARE the unsigned omission, the same fact as an absent `raw`. This
    /// pins the feed side of that rule; the loader's guard over the same
    /// spelling is pinned in `frame_pipeline`.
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

    /// The same body with one slot ABSENT — no key at all, which is the
    /// omission; JSON null is the other spelling of it.
    fn without_slot(mut obj: Json, slot: &str) -> Json {
        if let Some(map) = obj.as_object_mut() {
            map.remove(slot);
        }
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

    /// `to` has three states and each one replays as a DIFFERENT transaction:
    /// absent (no key, or JSON null) is a contract creation, a readable address
    /// is the call target, and every other PRESENT spelling is a malformed frame
    /// — never a creation the wire did not state.
    /// `str_field(..).and_then(|x| x.parse().ok())` collapsed the last two, so a
    /// numeric or garbage-spelled target was captured as a creation and
    /// simulated as a call to the zero address.
    #[test]
    #[expect(clippy::expect_used, reason = "test fixtures fail loudly")]
    fn a_present_but_unreadable_to_is_rejected_not_a_creation() {
        let hash = B256::repeat_byte(0x66);

        for bad in [
            serde_json::json!(1234),
            serde_json::json!(true),
            serde_json::json!({}),
            serde_json::json!(""),
            serde_json::json!("0xzz"),
            serde_json::json!("0x0x1"),
        ] {
            let shared = shared();
            let ev = parse_full_tx(&with_slot(body(None), "to", bad.clone()), hash, 1, &shared);
            assert!(
                ev.is_none(),
                "to {bad} is present but unreadable: rejected, not read as a creation"
            );
            assert_eq!(
                shared.counters().rejected_parse,
                1,
                "to {bad} is a parse reject"
            );
        }

        // An ABSENT target — no key at all, or an explicit null — is the
        // capture's own spelling of a contract creation.
        for absent in [None, Some(Json::Null)] {
            let shared = shared();
            let obj = match absent.clone() {
                None => without_slot(body(None), "to"),
                Some(value) => with_slot(body(None), "to", value),
            };
            let ev = parse_full_tx(&obj, hash, 1, &shared).expect("an absent target is a creation");
            assert_eq!(ev.to, None, "no target: {absent:?}");
            assert_eq!(
                shared.counters().rejected_parse,
                0,
                "a creation is a fact about the frame, not a malformed payload"
            );
        }

        // The canonical spelling lands the target verbatim.
        let target = "0x30b28ed8aa581fbc0191c3b532b0697773070e97";
        let shared = shared();
        let ev = parse_full_tx(
            &with_slot(body(None), "to", Json::from(target)),
            hash,
            1,
            &shared,
        )
        .expect("the canonical target reads");
        assert_eq!(ev.to, Some(target.parse().expect("a canonical address")));
        assert_eq!(shared.counters().rejected_parse, 0);
    }

    /// `input` and `data` are one fact under two spellings, and `input` SHADOWS
    /// `data` when present. The old `v.get("input").or_else(|| v.get("data"))`
    /// chain sunk an unreadable `input` into the shadowed `data` — or into empty
    /// calldata when no `data` came with it — so a frame whose calldata the wire
    /// spelled unreadably was captured as a plain transfer, or as bytes the
    /// calldata field never carried.
    #[test]
    #[expect(clippy::expect_used, reason = "test fixtures fail loudly")]
    fn a_present_but_unreadable_input_is_rejected_and_never_falls_back_to_data() {
        let hash = B256::repeat_byte(0x77);
        let shadowed = Json::from("0xdeadbeef");

        for bad in [
            serde_json::json!(1234),
            serde_json::json!(true),
            serde_json::json!({}),
            serde_json::json!("0xzz"),
            serde_json::json!("0x0x1"),
        ] {
            let shared = shared();
            // A readable `data` is present beside it: the shadowed spelling must
            // NOT stand in for the `input` that shadows it.
            let obj = with_slot(
                with_slot(body(None), "input", bad.clone()),
                "data",
                shadowed.clone(),
            );
            let ev = parse_full_tx(&obj, hash, 1, &shared);
            assert!(
                ev.is_none(),
                "input {bad} is present but unreadable: rejected, never the `data` fallback"
            );
            assert_eq!(
                shared.counters().rejected_parse,
                1,
                "input {bad} is a parse reject"
            );
        }

        // The empty string is a PRESENT spelling of empty calldata — the loader
        // reads it as a plain transfer — so the frame is kept, and it still
        // shadows the `data` it is spelled beside.
        {
            let shared = shared();
            let ev = parse_full_tx(
                &with_slot(
                    with_slot(body(None), "input", Json::from("")),
                    "data",
                    shadowed.clone(),
                ),
                hash,
                1,
                &shared,
            )
            .expect("empty calldata is a fact about the frame");
            assert!(
                ev.data.is_empty(),
                "the shadowed `data` must not fill in for an empty `input`"
            );
            assert_eq!(shared.counters().rejected_parse, 0);
        }

        // `input` absent (and null) leaves `data` as the one calldata field.
        for absent in [None, Some(Json::Null)] {
            let shared = shared();
            let spelled = with_slot(body(None), "data", Json::from("0xdeadbeef"));
            let obj = match absent.clone() {
                None => without_slot(spelled, "input"),
                Some(value) => with_slot(spelled, "input", value),
            };
            let ev = parse_full_tx(&obj, hash, 1, &shared).expect("`data` carries the calldata");
            assert_eq!(ev.data.as_ref(), [0xde, 0xad, 0xbe, 0xef]);
            assert_eq!(
                shared.counters().rejected_parse,
                0,
                "input {absent:?} is the omission"
            );
        }

        // A present-but-unreadable `data` with no `input` is the same refusal.
        for bad in [
            serde_json::json!("0xzz"),
            serde_json::json!("0x0x1"),
            serde_json::json!(1234),
            serde_json::json!(true),
        ] {
            let shared = shared();
            let ev = parse_full_tx(
                &with_slot(without_slot(body(None), "input"), "data", bad.clone()),
                hash,
                1,
                &shared,
            );
            assert!(ev.is_none(), "data {bad} is present but unreadable");
            assert_eq!(
                shared.counters().rejected_parse,
                1,
                "data {bad} is a parse reject"
            );
        }

        // The empty spellings are a plain transfer, NOT a refusal: the loader
        // reads both as empty calldata, so the frame keeps zero bytes there.
        for empty in [Json::from(""), Json::from("0x")] {
            let shared = shared();
            let ev = parse_full_tx(
                &with_slot(without_slot(body(None), "input"), "data", empty.clone()),
                hash,
                1,
                &shared,
            )
            .expect("empty calldata is a fact about the frame");
            assert!(ev.data.is_empty(), "data {empty} is empty calldata");
            assert_eq!(shared.counters().rejected_parse, 0);
        }
    }

    /// `value` is a negotiated quantity: a present spelling must read. The old
    /// `and_then(Json::as_str).map_or_default(hex_u256).unwrap_or_default()`
    /// chain folded every unreadable spelling into native value ZERO — a plain
    /// transfer the wire never sent.
    #[test]
    #[expect(clippy::expect_used, reason = "test fixtures fail loudly")]
    fn a_present_but_unreadable_value_is_rejected_not_zero() {
        let hash = B256::repeat_byte(0x88);

        for bad in [
            serde_json::json!(1234),
            serde_json::json!(true),
            serde_json::json!({}),
            serde_json::json!(""),
            serde_json::json!("0x"),
            serde_json::json!("0xzz"),
            serde_json::json!("0x0x1"),
        ] {
            let shared = shared();
            let ev = parse_full_tx(
                &with_slot(body(None), "value", bad.clone()),
                hash,
                1,
                &shared,
            );
            assert!(
                ev.is_none(),
                "value {bad} is present but unreadable: rejected, not native value zero"
            );
            assert_eq!(
                shared.counters().rejected_parse,
                1,
                "value {bad} is a parse reject"
            );
        }

        // An ABSENT (or null) value is the documented omission — the loader's
        // own default is zero.
        for absent in [None, Some(Json::Null)] {
            let shared = shared();
            let obj = match absent.clone() {
                None => without_slot(body(None), "value"),
                Some(value) => with_slot(body(None), "value", value),
            };
            let ev =
                parse_full_tx(&obj, hash, 1, &shared).expect("an absent value is the omission");
            assert_eq!(ev.value, U256::ZERO, "no value: {absent:?}");
            assert_eq!(shared.counters().rejected_parse, 0);
        }

        // The canonical spelling lands verbatim.
        let shared = shared();
        let ev = parse_full_tx(
            &with_slot(body(None), "value", Json::from("0x1a")),
            hash,
            1,
            &shared,
        )
        .expect("a hex quantity reads");
        assert_eq!(ev.value, U256::from(0x1a));
    }

    /// Every remaining quantity keeps that same split, the EIP-2718 `type`
    /// included: `unwrap_or_default()` answered 0 for every unreadable spelling,
    /// so a gas limit, nonce or type the wire never stated reached the frame as
    /// a default. A type wider than its byte is a malformed frame, not legacy 0.
    #[test]
    #[expect(clippy::expect_used, reason = "test fixtures fail loudly")]
    fn a_present_but_unreadable_quantity_is_rejected_not_a_default() {
        let hash = B256::repeat_byte(0x99);

        for slot in ["chainId", "gas", "nonce", "type"] {
            for bad in [
                serde_json::json!(1234),
                serde_json::json!(true),
                serde_json::json!({}),
                serde_json::json!(""),
                serde_json::json!("0xzz"),
                serde_json::json!("0x0x1"),
            ] {
                let shared = shared();
                let ev = parse_full_tx(&with_slot(body(None), slot, bad.clone()), hash, 1, &shared);
                assert!(
                    ev.is_none(),
                    "{slot} {bad} is present but unreadable: rejected, not a default"
                );
                assert_eq!(
                    shared.counters().rejected_parse,
                    1,
                    "{slot} {bad} is a parse reject"
                );
            }
        }

        {
            let shared = shared();
            let ev = parse_full_tx(
                &with_slot(body(None), "type", Json::from("0x1234")),
                hash,
                1,
                &shared,
            );
            assert!(ev.is_none(), "type 0x1234 does not fit the frame's byte");
            assert_eq!(shared.counters().rejected_parse, 1);
        }

        // An ABSENT chain statement is unattributable, so it is malformed
        // rather than a chain-id mismatch: the chain gate's own reject is
        // reserved for a readable id that names another chain.
        {
            let shared = shared();
            let ev = parse_full_tx(&without_slot(body(None), "chainId"), hash, 1, &shared);
            assert!(
                ev.is_none(),
                "a frame with no chain statement cannot be attributed to this chain"
            );
            assert_eq!(shared.counters().rejected_parse, 1);
            assert_eq!(shared.counters().rejected_chain_id, 0);
        }

        // A readable type still lands.
        let readable = shared();
        let ev = parse_full_tx(
            &with_slot(body(None), "type", Json::from("0x1")),
            hash,
            1,
            &readable,
        )
        .expect("a readable type");
        assert_eq!(ev.tx_type, 1);
        assert_eq!(readable.counters().rejected_parse, 0);
    }

    /// The legacy fee shape STAYS: a pre-1559 (legacy or access-list) body
    /// states no cap at all, so `gasPrice` IS the effective fee and fills both.
    /// A cap the wire DID spell and that does not read is a different fact, and
    /// the paired arm folded it into that fallback — one field's spelling
    /// replaced by another field's value, so a frame whose fee the wire spelled
    /// unreadably was captured at a price it never stated.
    #[test]
    #[expect(clippy::expect_used, reason = "test fixtures fail loudly")]
    fn a_present_but_unreadable_fee_cap_is_rejected_and_never_falls_back_to_gas_price() {
        let hash = B256::repeat_byte(0xaa);

        for cap in ["maxFeePerGas", "maxPriorityFeePerGas"] {
            for bad in [
                serde_json::json!(1234),
                serde_json::json!(true),
                serde_json::json!({}),
                serde_json::json!(""),
                serde_json::json!("0x"),
                serde_json::json!("0xzz"),
                serde_json::json!("0x0x1"),
            ] {
                let shared = shared();
                // A readable `gasPrice` is present beside every bad cap: the
                // legacy fallback must NOT stand in for the cap the wire spelled.
                let obj = with_slot(body(None), cap, bad.clone());
                let ev = parse_full_tx(&obj, hash, 1, &shared);
                assert!(
                    ev.is_none(),
                    "{cap} {bad} is present but unreadable: rejected, never the gasPrice fallback"
                );
                assert_eq!(
                    shared.counters().rejected_parse,
                    1,
                    "{cap} {bad} is a parse reject"
                );
            }
        }

        // The legacy shape stays: no cap key at all, and the null spelling of
        // the same omission, both price from `gasPrice` — filling BOTH caps.
        let mut nulled = body(None);
        nulled["maxFeePerGas"] = Json::Null;
        nulled["maxPriorityFeePerGas"] = Json::Null;
        for obj in [body(None), nulled] {
            let shared = shared();
            let ev =
                parse_full_tx(&obj, hash, 1, &shared).expect("a legacy body prices from gasPrice");
            assert_eq!(
                ev.max_fee_per_gas, 0x3b9a_ca00,
                "gasPrice fills the max fee"
            );
            assert_eq!(
                ev.max_priority_fee_per_gas, 0x3b9a_ca00,
                "gasPrice fills the priority fee"
            );
            assert_eq!(shared.counters().rejected_parse, 0);
        }

        // A 1559 body states both caps, and they land verbatim.
        let shared = shared();
        let ev = parse_full_tx(
            &with_slot(
                with_slot(body(None), "maxFeePerGas", Json::from("0x5f5e100")),
                "maxPriorityFeePerGas",
                Json::from("0x1"),
            ),
            hash,
            1,
            &shared,
        )
        .expect("a 1559 body states its fees");
        assert_eq!(ev.max_fee_per_gas, 100_000_000);
        assert_eq!(ev.max_priority_fee_per_gas, 1);
        assert_eq!(shared.counters().rejected_parse, 0);
    }

    /// The frame vocabulary has no sound default for a gas limit or an
    /// EIP-2718 type: a gas limit the wire never stated is not zero gas, and a
    /// missing type is not legacy 0. The feed therefore REFUSES such a frame —
    /// the same direction the chain statement takes — instead of writing the
    /// fabricated zero the loader then replays as a fact.
    #[test]
    #[expect(clippy::expect_used, reason = "test fixtures fail loudly")]
    fn an_absent_gas_limit_or_type_is_rejected_not_a_fabricated_zero() {
        let hash = B256::repeat_byte(0xbb);

        for slot in ["gas", "type"] {
            for absent in [None, Some(Json::Null)] {
                let shared = shared();
                let obj = match absent.clone() {
                    None => without_slot(body(None), slot),
                    Some(value) => with_slot(body(None), slot, value),
                };
                let ev = parse_full_tx(&obj, hash, 1, &shared);
                assert!(
                    ev.is_none(),
                    "{slot} {absent:?}: the wire states no value, so the feed states none either"
                );
                assert_eq!(
                    shared.counters().rejected_parse,
                    1,
                    "{slot} {absent:?} is a parse reject"
                );
            }
        }

        // A stated gas limit and type land verbatim.
        let shared = shared();
        let ev = parse_full_tx(&body(None), hash, 1, &shared).expect("a stated gas limit and type");
        assert_eq!(ev.gas, 0x3_3450);
        assert_eq!(ev.tx_type, 2);
        assert_eq!(shared.counters().rejected_parse, 0);
    }

    /// One connected client socket against a mock server that accepts and then
    /// holds the connection open: neither by-hash reply arm writes, so a live
    /// socket is all `handle_frame` needs to be driven directly.
    #[expect(clippy::expect_used, reason = "test fixtures fail loudly")]
    async fn mock_socket() -> WsStream {
        use futures_util::StreamExt as _;

        let listener = tokio::net::TcpListener::bind("127.0.0.1:0")
            .await
            .expect("bind a mock server");
        let addr = listener.local_addr().expect("the bound address");
        tokio::spawn(async move {
            if let Ok((stream, _)) = listener.accept().await {
                if let Ok(mut ws) = tokio_tungstenite::accept_async(stream).await {
                    while let Some(Ok(_)) = ws.next().await {}
                }
            }
        });
        let url = format!("ws://127.0.0.1:{}", addr.port());
        let request = url.as_str().into_client_request().expect("a ws request");
        tokio_tungstenite::connect_async(request)
            .await
            .expect("connect to the mock server")
            .0
    }

    /// A by-hash reply that carries NO `result` is not the node's "mined first"
    /// answer: a JSON-RPC error reply spells `error` and no `result`, so
    /// counting every result-less reply as a mine miss manufactured "mined
    /// first" out of a failed fetch. Only the explicit `null` result — the
    /// node's statement that the hash is no longer pending — is that fact.
    #[tokio::test]
    async fn a_fetch_reply_without_a_result_is_a_parse_reject_not_a_mine_miss() {
        let shared = shared();
        let mut ws = mock_socket().await;
        let mut wire = TxpoolWire::new(1);

        // The node answering `null`: the tx mined before the fetch arrived.
        let null_id = wire.next_fetch_id;
        wire.next_fetch_id += 1;
        wire.fetches.insert(null_id, B256::repeat_byte(0xa1));
        let verdict = wire
            .handle_frame(
                &mut ws,
                &shared,
                Some("0x1"),
                serde_json::json!({ "jsonrpc": "2.0", "id": null_id, "result": null }),
            )
            .await;
        assert_eq!(verdict, FrameVerdict::Continue);
        assert_eq!(
            shared.counters().mine_misses,
            1,
            "an explicit null result is the mined-first fact"
        );
        assert_eq!(shared.counters().rejected_parse, 0);

        // A failed fetch: the reply is the error alone.
        let error_id = wire.next_fetch_id;
        wire.next_fetch_id += 1;
        wire.fetches.insert(error_id, B256::repeat_byte(0xb2));
        let verdict = wire
            .handle_frame(
                &mut ws,
                &shared,
                Some("0x1"),
                serde_json::json!({
                    "jsonrpc": "2.0",
                    "id": error_id,
                    "error": { "code": -32000, "message": "transaction not found" }
                }),
            )
            .await;
        assert_eq!(verdict, FrameVerdict::Continue);
        assert_eq!(
            shared.counters().mine_misses,
            1,
            "a reply with no result states nothing about mining"
        );
        assert_eq!(
            shared.counters().rejected_parse,
            1,
            "the error reply is counted exactly once"
        );
    }

    /// A JSON-RPC error reply is a failure, never data. A reply that carries a
    /// non-null `error` ALONGSIDE a `result` (an upstream echoing a partial
    /// body) must be refused before the result is read: reading it would
    /// publish a transaction the node never delivered, and on a by-hash reply
    /// would spend the mine-miss counter on a failed lookup.
    #[tokio::test]
    async fn an_error_frame_is_refused_before_any_result_is_read() {
        let shared = shared();
        let mut ws = mock_socket().await;
        let mut wire = TxpoolWire::new(1);

        // A by-hash reply carrying both members.
        let id = wire.next_fetch_id;
        wire.next_fetch_id += 1;
        wire.fetches.insert(id, B256::repeat_byte(0xc3));
        let verdict = wire
            .handle_frame(
                &mut ws,
                &shared,
                Some("0x1"),
                serde_json::json!({
                    "jsonrpc": "2.0",
                    "id": id,
                    "error": { "code": -32000, "message": "upstream timeout" },
                    "result": body(Some("0x02f872")),
                }),
            )
            .await;
        assert_eq!(verdict, FrameVerdict::Continue);
        assert_eq!(
            shared.counters().accepted,
            0,
            "an error reply's result is not a pending tx"
        );
        assert_eq!(
            shared.counters().rejected_parse,
            1,
            "the error reply is refused exactly once"
        );
        assert_eq!(
            shared.counters().mine_misses,
            0,
            "a failed fetch states nothing about mining"
        );

        // The same member on a subscription notice: the error refuses the
        // frame before its `params.result` hash is fetched.
        let verdict = wire
            .handle_frame(
                &mut ws,
                &shared,
                Some("0x1"),
                serde_json::json!({
                    "jsonrpc": "2.0",
                    "method": "eth_subscription",
                    "error": { "code": -32000, "message": "upstream timeout" },
                    "params": {
                        "subscription": "0x1",
                        "result": "0x3333333333333333333333333333333333333333333333333333333333333333",
                    },
                }),
            )
            .await;
        assert_eq!(verdict, FrameVerdict::Continue);
        assert_eq!(
            shared.counters().accepted,
            0,
            "an error notice delivers no transaction"
        );
        assert_eq!(
            shared.counters().rejected_parse,
            2,
            "the error notice is refused exactly once more"
        );
        assert!(
            wire.fetches.is_empty(),
            "a refused notice never issues a by-hash fetch"
        );
    }
}
