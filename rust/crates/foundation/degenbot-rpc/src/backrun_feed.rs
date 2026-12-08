//! `MEVBlocker` searcher feed client.
//!
//! Connects to `<wss://searchers.mevblocker.io>`, subscribes to
//! `mevblocker_partialPendingTransactions`, and publishes typed
//! [`PendingTx`](degenbot_eventhub::PendingTx) frames on its source kind's
//! bounded ring ([`PendingTxPublisher`]): the publisher owns the eviction
//! counter the feed reports, and the ring's one view
//! ([`degenbot_eventhub::PendingTxView`]) belongs to whoever drains it —
//! [`EagerBackrunFeed`] for the single-feed eager path, a
//! `degenbot_rpc::pending_tx_stream::PendingTxStream` for a hosted arm.
//!
//! Wire behavior (docs.mevblocker.io, searcher onboarding):
//! - subscribe: `{"jsonrpc":"2.0","id":1,"method":"eth_subscribe",
//!   "params":["mevblocker_partialPendingTransactions"]}`; the ack mirrors `id`.
//! - notifications: `eth_subscription` whose `params.subscription` matches the
//!   ack id; `params.result` is the unsigned pending tx (missing v/r/s) with
//!   chainId/to/value/data/accessList/nonce/fees/gas/type/hash/from. The
//!   tx is unsigned, so `raw` is normally absent; when a node delivers it the
//!   feed reads it on the same absent/present split as the txpool feed.
//! - the gas limit and the EIP-2718 `type` are REQUIRED: the frame vocabulary
//!   carries no sound default for either, so a result that omits one is refused
//!   and counted, never captured as the zero the wire did not send.
//!
//! Robustness is the shared feed pump's (`crate::feed_pump`): a frame-silent
//! socket is torn down and reconnected, any server close reconnects with the
//! capped backoff curve that resets once a session proves it can deliver
//! events. Non-1 chain ids and malformed notifications are counted, never
//! fatal. This module owns only the `MEVBlocker` wire — the subscribe method,
//! the notification parse, and the typed frame.

use std::future::Future;
use std::num::NonZeroUsize;
use std::sync::Arc;
use std::time::Duration;

use alloy::hex::FromHex;
use alloy::primitives::{Address, Bytes, B256, U256};
use serde_json::Value as Json;

use degenbot_core::{op_info, time::unix_ms};
use degenbot_eventhub::{detached_pending_ring, PendingTx, PendingTxPublisher, PendingTxView};

use crate::feed_pump::{
    hex_u128, hex_u64, raw_wire_bytes, run_loop, Count, FeedSession, FrameVerdict, PumpConfig,
    PumpCounters, PumpShared, WsStream,
};
use crate::feed_shell::{spawn_feed_loop, DeferredFeedShell};

/// The default searcher WS; re-exported so the readiness resolution and
/// this crate share one constant.
pub use degenbot_config::DEFAULT_BACKRUN_STREAM_URL as DEFAULT_STREAM_URL;
pub const BACKRUN_SUBSCRIPTION_METHOD: &str = "mevblocker_partialPendingTransactions";
/// The production pending-ring capacity: 4096 frames per source kind.
///
/// A ring is always bounded — the capacity is a [`NonZeroUsize`], so the
/// zero-capacity ring a caller could once request is unrepresentable.
pub const DEFAULT_RING_CAPACITY: NonZeroUsize = NonZeroUsize::new(4096).expect("4096 is non-zero");

#[derive(Debug, Clone)]
pub struct BackrunFeedConfig {
    pub url: String,
    pub expected_chain_id: u64,
    /// Tear down + reconnect when no frame (including the subscribe ack, which
    /// this budget also covers) arrives within the window. Mirrors the header
    /// watchdog rationale in `subscription.rs`.
    pub watchdog: Duration,
    pub ring_capacity: NonZeroUsize,
    pub reconnect_backoff: Duration,
    pub max_backoff: Duration,
}

/// Why a caller-supplied ring capacity was refused.
#[derive(Debug, thiserror::Error, PartialEq, Eq)]
pub enum RingCapacityError {
    /// A ring must hold at least one frame: an explicit zero is refused, never
    /// silently replaced by the default.
    #[error("ring capacity must be at least one frame; omit it to select the default")]
    Zero,
}

impl BackrunFeedConfig {
    /// Production default: mainnet `MEVBlocker` stream, 48s stall watchdog
    /// (~4x the 12s block time, matching the provider crate's header watchdog),
    /// 4096-event ring, 250ms initial backoff capped at 5s, chain id 1 enforced.
    #[must_use]
    pub fn for_mainnet() -> Self {
        Self {
            url: DEFAULT_STREAM_URL.to_string(),
            expected_chain_id: 1,
            watchdog: Duration::from_secs(48),
            ring_capacity: DEFAULT_RING_CAPACITY,
            reconnect_backoff: Duration::from_millis(250),
            max_backoff: Duration::from_secs(5),
        }
    }

    /// Apply a caller-supplied ring capacity: an absent value keeps this
    /// config's default, and an explicit zero is refused rather than absorbed.
    ///
    /// # Errors
    ///
    /// [`RingCapacityError::Zero`] when `capacity` is `Some(0)`.
    pub fn with_ring_capacity(
        mut self,
        capacity: Option<usize>,
    ) -> Result<Self, RingCapacityError> {
        if let Some(capacity) = capacity {
            self.ring_capacity = NonZeroUsize::new(capacity).ok_or(RingCapacityError::Zero)?;
        }
        Ok(self)
    }
}

#[derive(Debug, Clone, Copy, Default, PartialEq)]
pub struct BackrunFeedStatus {
    pub connected: bool,
    pub accepted: u64,
    pub dropped_ring: u64,
    pub rejected_chain_id: u64,
    pub rejected_parse: u64,
    pub reconnects: u64,
    pub last_event_unix_ms: u64,
}

impl From<PumpCounters> for BackrunFeedStatus {
    fn from(c: PumpCounters) -> Self {
        Self {
            connected: c.connected,
            accepted: c.accepted,
            dropped_ring: c.dropped_ring,
            rejected_chain_id: c.rejected_chain_id,
            rejected_parse: c.rejected_parse,
            reconnects: c.reconnects,
            last_event_unix_ms: c.last_event_unix_ms,
        }
    }
}

/// The sampler shape both feeds' statuses converge on: the txpool feed's
/// extra `mine_misses` counter is pump-scoped forensics, not an engine
/// instrument.
impl From<crate::txpool_feed::TxpoolFeedStatus> for BackrunFeedStatus {
    fn from(st: crate::txpool_feed::TxpoolFeedStatus) -> Self {
        Self {
            connected: st.connected,
            accepted: st.accepted,
            dropped_ring: st.dropped_ring,
            rejected_chain_id: st.rejected_chain_id,
            rejected_parse: st.rejected_parse,
            reconnects: st.reconnects,
            last_event_unix_ms: st.last_event_unix_ms,
        }
    }
}

/// Handle over a feed pump.
///
/// [`Self::build`] provisions the pump (the ring ends, the shared counters,
/// the stop channel) and spawns NOTHING; [`Self::start`] launches the
/// reconnect loop, which is the first dial. This split is what lets a host
/// mint a feed without touching the network — the deferred-I/O discipline the
/// engine's start boundary relies on.
pub struct BackrunFeed {
    /// The shared lifecycle shell (the one-shot latch, the stop channel, the
    /// launch dispatch); declared first so its `Drop` — the stop send — runs
    /// before the pump's other fields tear down.
    shell: DeferredFeedShell,
    shared: Arc<PumpShared>,
    /// The provisioning config [`Self::start`] consumes to spawn the loop.
    /// Held (not consumed at build) so provisioning stays dial-free.
    cfg: BackrunFeedConfig,
}

impl BackrunFeed {
    /// Provision the pump over its ring's publishing end, spawning nothing.
    ///
    /// The ring is opened by whoever owns the consumer end: a process host
    /// opens it on its [`degenbot_eventhub::Hub`]
    /// (`degenbot_rpc::pending_tx_stream` owns that provisioning), and the
    /// eager single-feed path opens a detached one ([`EagerBackrunFeed`]). The
    /// feed owns only the publisher. [`Self::start`] launches the reconnect
    /// loop later.
    pub(crate) fn build(cfg: BackrunFeedConfig, source: PendingTxPublisher) -> Self {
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
            self.cfg.url.clone(),
            self.cfg.watchdog,
            self.cfg.reconnect_backoff,
            self.cfg.max_backoff,
        );
        let shared = Arc::clone(&self.shared);
        let wire = BackrunWire::new(self.cfg.expected_chain_id);
        self.shell.start_once(move |stop_rx| {
            spawn_feed_loop(async move { run_loop(pump, shared, wire, stop_rx).await });
        });
    }

    #[must_use]
    pub fn status(&self) -> BackrunFeedStatus {
        self.shared.counters().into()
    }

    /// Politely stop the pump (idempotent).
    pub fn stop(&self) {
        self.shell.stop();
    }
}

/// The eager single-feed path: one detached ring, one feed, one drainer.
///
/// The Python `degenbot._ffi.backrun` binding is this adapter's production
/// caller. The feed is its own host, so it opens a detached ring instead of
/// joining a process hub's registry — and this struct holds that ring's one
/// [`PendingTxView`], so the eager path has no optional view and no hosted
/// drain branch to fall through.
pub struct EagerBackrunFeed {
    feed: BackrunFeed,
    view: PendingTxView,
}

impl EagerBackrunFeed {
    /// Provision a detached ring at the config's capacity and launch the feed
    /// loop — the eager dial. Must be called within a tokio runtime context, or
    /// the crate-global `degenbot_core::runtime::get_runtime()` is used.
    #[must_use]
    pub fn spawn(cfg: BackrunFeedConfig) -> Self {
        let (publisher, view) = detached_pending_ring(cfg.ring_capacity);
        let feed = BackrunFeed::build(cfg, publisher);
        feed.start();
        Self { feed, view }
    }

    /// All buffered frames, ordered, atomically (rings swap; concurrent drains
    /// may interleave but never duplicate or lose between both buffers).
    #[must_use]
    pub fn drain(&self) -> Vec<PendingTx> {
        self.view.drain()
    }

    /// The ring capacity this feed drains.
    #[must_use]
    pub fn capacity(&self) -> NonZeroUsize {
        self.view.capacity()
    }

    #[must_use]
    pub fn status(&self) -> BackrunFeedStatus {
        self.feed.status()
    }

    /// Politely stop the pump (idempotent).
    pub fn stop(&self) {
        self.feed.stop();
    }
}

/// The `MEVBlocker` wire: a notification's `params.result` is the pending tx.
struct BackrunWire {
    expected_chain_id: u64,
}

impl BackrunWire {
    fn new(expected_chain_id: u64) -> Self {
        Self { expected_chain_id }
    }
}

impl FeedSession for BackrunWire {
    const LABEL: &'static str = "backrun feed";
    const SUBSCRIBE_METHOD: &'static str = BACKRUN_SUBSCRIPTION_METHOD;

    fn handle_frame(
        &mut self,
        _ws: &mut WsStream,
        shared: &PumpShared,
        sub_id: Option<&str>,
        v: Json,
    ) -> impl Future<Output = FrameVerdict> + Send {
        let expected_chain_id = self.expected_chain_id;
        async move {
            // A non-null `error` is a failure, never data: the searcher stream
            // can answer a notice with an `error` AND still carry a
            // `params.result`, and reading that result publishes a transaction
            // the stream never delivered. First, so no arm reads past it.
            if v.get("error").is_some_and(|error| !error.is_null()) {
                shared.count(Count::RejectedParse);
                return FrameVerdict::Continue;
            }
            let is_sub_notif = v.get("method").and_then(Json::as_str) == Some("eth_subscription");
            let sub_matches = sub_id
                .zip(v.pointer("/params/subscription").and_then(Json::as_str))
                .is_some_and(|(a, b)| a == b);
            if is_sub_notif && sub_matches {
                match v.pointer("/params/result") {
                    Some(result) => {
                        if let Some(ev) = parse_event(result, expected_chain_id, shared) {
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
                    None => shared.count(Count::RejectedParse),
                }
                return FrameVerdict::Continue;
            }
            // Server-initiated frames we do not recognize (e.g. a different
            // subscription id) count as parse rejects, not fatal.
            shared.count(Count::RejectedParse);
            FrameVerdict::Continue
        }
    }
}

/// One frame quantity under the capture pair's whole absent/present split:
/// ABSENT (or JSON null) is the documented omission and keeps `default`, a
/// PRESENT spelling must read, and one that does not REFUSES the frame —
/// counted here so no arm can forget it.
///
/// The omission and the refusal are separate outcomes because folding them
/// together is the silent-default family exactly: `frame_pipeline::parse_frame_line`
/// keeps this same split, so a spelling folded into a default would emit a value
/// the wire never sent, and the replay corpus would carry a transaction that
/// never existed.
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

/// A frame quantity's wire spelling under this door's own dispatch — strip AT
/// MOST one LOWERCASE `0x`, then read the body as hex — with the
/// digits/emptiness rule owned by the family's one home
/// (`degenbot_core::hex_utils::parse_hex_digits`; the wire field is read
/// verbatim, so this door keeps its no-trim semantics).
///
/// Lowercase-only is the baseline shape: `"value": "0X10"` was never a prefix
/// here, and a doubled prefix fails the same way. The digit-free rule matters
/// twice over: `ruint`'s `from_str_radix("", 16)` answers ZERO, and it also
/// SKIPS `_` separators — so `""`, `"0x"` and `"_"` would all land as the
/// quantity zero the wire never sent.
fn hex_quantity(s: &str) -> Option<U256> {
    degenbot_core::hex_utils::parse_hex_digits::<U256>(s.strip_prefix("0x").unwrap_or(s)).ok()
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

fn parse_event(v: &Json, expected_chain: u64, shared: &PumpShared) -> Option<PendingTx> {
    // A chain statement is what attributes the frame to this stream: absent,
    // null, and every unreadable present spelling are malformed notifications,
    // while a readable id that is not this feed's is the chain gate's own reject.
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
    if chain_id != expected_chain {
        shared.count(Count::RejectedChainId);
        return None;
    }
    // A frame with no readable sender has no replay: absent, null, a non-string
    // and an unreadable spelling all refuse it, by count.
    let Some(from) = v
        .get("from")
        .and_then(Json::as_str)
        .and_then(|s| Address::from_hex(s).ok())
    else {
        shared.count(Count::RejectedParse);
        return None;
    };
    // `to`'s three states each replay as a DIFFERENT transaction: an ABSENT
    // target (no key, or null) is a contract creation, a readable address is the
    // call target, and any OTHER present spelling — the empty string and a
    // non-string included — is a malformed notification. The old `x.as_str()?`
    // refused such a frame with NO count, so it vanished from the telemetry the
    // operator reads.
    let to = match v.get("to") {
        None | Some(Json::Null) => None,
        Some(x) => {
            let Some(address) = x.as_str().and_then(|s| Address::from_hex(s).ok()) else {
                shared.count(Count::RejectedParse);
                return None;
            };
            Some(address)
        }
    };
    let Some(hash) = v
        .get("hash")
        .and_then(Json::as_str)
        .and_then(|h| B256::from_hex(h).ok())
    else {
        shared.count(Count::RejectedParse);
        return None;
    };
    let data = calldata(v, shared)?;
    // Every remaining quantity keeps that same split: absent (or null) is the
    // documented omission and keeps the frame's default, a present one must read
    // — never a default standing in for a spelling the wire did send.
    let value = quantity_field(shared, v, "value", U256::ZERO, |x| {
        x.as_str().and_then(hex_quantity)
    })?;
    let gas = required_quantity_field(shared, v, "gas", |x| hex_u64(Some(x)))?;
    let max_fee_per_gas = quantity_field(shared, v, "maxFeePerGas", 0_u128, |x| hex_u128(Some(x)))?;
    let max_priority_fee_per_gas =
        quantity_field(shared, v, "maxPriorityFeePerGas", 0_u128, |x| {
            hex_u128(Some(x))
        })?;
    let nonce = quantity_field(shared, v, "nonce", 0_u64, |x| hex_u64(Some(x)))?;
    let tx_type = required_byte_field(shared, v, "type")?;
    // The access list is a FACT the frame vocabulary carries, and the capture
    // loader preserves it only in its readable shape (a JSON array: a present
    // non-array drops the whole captured line). Passing a node's spelling
    // through verbatim therefore let a live frame vanish at reload. Keep the
    // same absent/present split as the sibling `to`/`data`/`value` arms:
    // absent (or null) is the documented omission, an array is delivered
    // verbatim, anything else present rejects the frame.
    let access_list = match v.get("accessList") {
        None | Some(Json::Null) => Json::Null,
        Some(x) if x.is_array() => x.clone(),
        Some(_) => {
            shared.count(Count::RejectedParse);
            return None;
        }
    };
    // The searcher stream carries the UNSIGNED pending tx, so `raw` is normally
    // absent; the zero-byte rule's one home is `feed_pump::raw_wire_bytes`,
    // shared with the txpool feed.
    let raw_signed_tx = raw_wire_bytes(shared, v)?;
    Some(PendingTx {
        chain_id,
        from,
        to,
        value,
        data,
        gas,
        max_fee_per_gas,
        max_priority_fee_per_gas,
        nonce,
        hash,
        access_list,
        tx_type,
        received_unix_ms: unix_ms(),
        raw_signed_tx,
    })
}

/// The feed-parse probe for a DOWNSTREAM crate's tests (crate feature
/// `test-utils`): one notification result through this stream's own arms, with
/// the parse-reject count the arms spent. A library crate's `#[cfg(test)]` is
/// invisible to its consumers, so this is the seam that lets the capture pair's
/// cross-crate round trip drive the REAL feed parse instead of a copy of it.
#[cfg(any(test, feature = "test-utils"))]
#[must_use]
pub fn probe_wire_parse_event(v: &Json, expected_chain_id: u64) -> (Option<PendingTx>, u64) {
    let shared = PumpShared::new(degenbot_eventhub::detached_pending_ring(NonZeroUsize::MIN).0);
    let tx = parse_event(v, expected_chain_id, &shared);
    (tx, shared.counters().rejected_parse)
}

#[cfg(test)]
mod tests {
    use super::{parse_event, BackrunWire};
    use crate::feed_pump::{FeedSession as _, FrameVerdict, PumpShared, WsStream};
    use alloy::primitives::{Bytes, U256};
    use degenbot_eventhub::detached_pending_ring;
    use serde_json::Value as Json;
    use std::num::NonZeroUsize;
    use tokio_tungstenite::tungstenite::client::IntoClientRequest;

    /// The digit-free family at the frame quantity door: the empty check above
    /// the parse catches `""` and `"0x"`, but ruint also SKIPS `_` separators
    /// and answers its initial zero — so `"_"` and `"0x_"` must refuse too.
    #[test]
    fn the_hex_quantity_door_refuses_digit_free_bodies_in_every_spelling() {
        for text in ["", "0x", "_", "__", "0x_", "0x__"] {
            assert!(
                super::hex_quantity(text).is_none(),
                "frame quantity {text:?} must refuse a digit-free body"
            );
        }
        // The pinned readable cases.
        assert_eq!(super::hex_quantity("0x7"), Some(U256::from(7u8)));
        assert_eq!(super::hex_quantity("7"), Some(U256::from(7u8)));
        // Lowercase-only, exactly as the baseline dispatch was: an uppercase
        // prefix and a doubled prefix both refuse.
        assert!(
            super::hex_quantity("0X10").is_none(),
            "an uppercase prefix was never the frame's hex arm"
        );
        assert!(
            super::hex_quantity("0x0x10").is_none(),
            "a doubled prefix refuses"
        );
    }

    /// One `mevblocker_partialPendingTransactions` result in the searcher
    /// stream's own shape (unsigned: no v/r/s, and no `raw`).
    fn result() -> Json {
        serde_json::json!({
            "chainId": "0x1",
            "from": "0x5c603b8a137a40426e0ddfa981ec10c245af080e",
            "to": "0x30b28ed8aa581fbc0191c3b532b0697773070e97",
            "hash": "0x3333333333333333333333333333333333333333333333333333333333333333",
            "data": "0xdeadbeef",
            "value": "0x5",
            "gas": "0x33450",
            "maxFeePerGas": "0x3b9aca00",
            "maxPriorityFeePerGas": "0x3b9aca00",
            "nonce": "0x7",
            "type": "0x2",
        })
    }

    /// The frame vocabulary has no sound default for a gas limit or an
    /// EIP-2718 type: a gas limit the wire never stated is not zero gas, and a
    /// missing type is not legacy 0. The stream therefore REFUSES such a
    /// notification — the same direction the chain statement takes — instead of
    /// writing the fabricated zero the loader then replays as a fact.
    #[test]
    #[expect(clippy::expect_used, reason = "test fixtures fail loudly")]
    fn an_absent_gas_limit_or_type_is_rejected_not_a_fabricated_zero() {
        for slot in ["gas", "type"] {
            for absent in [None, Some(Json::Null)] {
                let shared = shared();
                let obj = match absent.clone() {
                    None => without_slot(result(), slot),
                    Some(value) => with_slot(result(), slot, value),
                };
                let ev = parse_event(&obj, 1, &shared);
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
        let ev = parse_event(&result(), 1, &shared).expect("a stated gas limit and type");
        assert_eq!(ev.gas, 0x3_3450);
        assert_eq!(ev.tx_type, 2);
        assert_eq!(shared.counters().rejected_parse, 0);
    }

    /// The same result with one slot PRESENT and spelled by the caller.
    fn with_slot(mut obj: Json, slot: &str, value: Json) -> Json {
        obj[slot] = value;
        obj
    }

    /// The same result with one slot ABSENT — no key at all, which is the
    /// omission; JSON null is the other spelling of it.
    fn without_slot(mut obj: Json, slot: &str) -> Json {
        if let Some(map) = obj.as_object_mut() {
            map.remove(slot);
        }
        obj
    }

    /// Counters over a ring nobody drains: `parse_event` only classifies, so the
    /// smallest legal capacity carries the whole test.
    fn shared() -> PumpShared {
        let (publisher, _view) = detached_pending_ring(NonZeroUsize::MIN);
        PumpShared::new(publisher)
    }

    /// The capture pair's loader (`frame_pipeline::parse_frame_line`) keeps one
    /// absent/present split for the access list: absent (or null) is the
    /// documented omission, a JSON ARRAY is the readable shape, and ANY other
    /// present spelling drops the whole line. A live frame carrying one would
    /// therefore be captured and then vanish at reload — silent corpus loss — so
    /// the feed rejects it by count, exactly as its sibling `to`/`data`/`value`
    /// arms do.
    #[test]
    #[expect(clippy::expect_used, reason = "test fixtures fail loudly")]
    fn a_present_but_unreadable_access_list_is_rejected_not_captured() {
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
                None => result(),
                Some(value) => with_slot(result(), "accessList", value),
            };
            let ev = parse_event(&obj, 1, &shared).expect("a readable access list parses");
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
            let ev = parse_event(&with_slot(result(), "accessList", bad.clone()), 1, &shared);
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
    /// that reveals no bytes — a fact silently replaced by an absence — so any
    /// present-but-unreadable spelling rejects the frame.
    #[test]
    #[expect(clippy::expect_used, reason = "test fixtures fail loudly")]
    fn a_present_but_unreadable_raw_is_rejected_not_the_omission() {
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
            let ev = parse_event(&with_slot(result(), "raw", bad.clone()), 1, &shared);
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

        // The usable shapes: absent, null, the two spellings of zero bytes, and
        // a non-empty encoding preserved verbatim.
        for raw in [
            None,
            Some(Json::Null),
            Some(serde_json::json!("")),
            Some(serde_json::json!("0x")),
        ] {
            let shared = shared();
            let obj = match raw.clone() {
                None => result(),
                Some(value) => with_slot(result(), "raw", value),
            };
            let ev = parse_event(&obj, 1, &shared)
                .expect("a raw spelling that carries no bytes still parses");
            assert_eq!(
                ev.raw_signed_tx, None,
                "raw {raw:?} reveals no signed bytes: it is the omission, not Some(empty)"
            );
            assert_eq!(shared.counters().rejected_parse, 0);
        }

        let shared = shared();
        let ev = parse_event(
            &with_slot(result(), "raw", serde_json::json!("0x02f872")),
            1,
            &shared,
        )
        .expect("a signed frame");
        assert_eq!(ev.raw_signed_tx, Some(Bytes::from(vec![0x02, 0xf8, 0x72])));
    }

    /// `to`'s three states each replay as a DIFFERENT transaction, and every
    /// PRESENT spelling that does not read refuses the frame BY COUNT. The old
    /// `x.as_str()?` returned the frame with no count at all, so a numeric or
    /// object target — a frame the loader would drop — vanished from the
    /// telemetry the operator reads.
    #[test]
    #[expect(clippy::expect_used, reason = "test fixtures fail loudly")]
    fn a_present_but_unreadable_to_is_rejected_and_counted() {
        for bad in [
            serde_json::json!(1234),
            serde_json::json!(true),
            serde_json::json!({}),
            serde_json::json!(""),
            serde_json::json!("0xzz"),
            serde_json::json!("0x0x1"),
        ] {
            let shared = shared();
            let ev = parse_event(&with_slot(result(), "to", bad.clone()), 1, &shared);
            assert!(
                ev.is_none(),
                "to {bad} is present but unreadable: the frame is rejected"
            );
            assert_eq!(
                shared.counters().rejected_parse,
                1,
                "to {bad} is exactly one parse reject"
            );
        }

        // An ABSENT target — no key at all, or an explicit null — is a contract
        // creation: a fact about the frame, not a malformed payload.
        for absent in [None, Some(Json::Null)] {
            let shared = shared();
            let obj = match absent.clone() {
                None => without_slot(result(), "to"),
                Some(value) => with_slot(result(), "to", value),
            };
            let ev = parse_event(&obj, 1, &shared).expect("an absent target is a creation");
            assert_eq!(ev.to, None, "no target: {absent:?}");
            assert_eq!(shared.counters().rejected_parse, 0);
        }

        let target = "0x30b28ed8aa581fbc0191c3b532b0697773070e97";
        let shared = shared();
        let ev = parse_event(&with_slot(result(), "to", Json::from(target)), 1, &shared)
            .expect("the canonical target reads");
        assert_eq!(ev.to, Some(target.parse().expect("a canonical address")));
    }

    /// `input` and `data` are one fact under two spellings, and `input` SHADOWS
    /// `data` when present: an unreadable calldata spelling refuses the frame
    /// rather than emitting the other field's bytes or empty calldata — and it is
    /// COUNTED. The old `x.as_str()?` refused a non-string calldata with no count
    /// at all, and had no `input` shadow at all, so a frame spelled `input` was
    /// captured as a plain transfer.
    #[test]
    #[expect(clippy::expect_used, reason = "test fixtures fail loudly")]
    fn a_present_but_unreadable_calldata_is_rejected_and_counted() {
        // A readable `data` is present beside every bad `input`: the shadowed
        // spelling must not stand in for the one that shadows it.
        for bad in [
            serde_json::json!(1234),
            serde_json::json!(true),
            serde_json::json!({}),
            serde_json::json!("0xzz"),
            serde_json::json!("0x0x1"),
        ] {
            let shared = shared();
            let ev = parse_event(&with_slot(result(), "input", bad.clone()), 1, &shared);
            assert!(
                ev.is_none(),
                "input {bad} is present but unreadable: rejected, never the `data` fallback"
            );
            assert_eq!(
                shared.counters().rejected_parse,
                1,
                "input {bad} is exactly one parse reject"
            );
        }

        // A present-but-unreadable `data` with no `input` is the same refusal.
        for bad in [
            serde_json::json!("0xzz"),
            serde_json::json!("0x0x1"),
            serde_json::json!(1234),
            serde_json::json!(true),
            serde_json::json!({}),
        ] {
            let shared = shared();
            let ev = parse_event(&with_slot(result(), "data", bad.clone()), 1, &shared);
            assert!(ev.is_none(), "data {bad} is present but unreadable");
            assert_eq!(
                shared.counters().rejected_parse,
                1,
                "data {bad} is exactly one parse reject"
            );
        }

        // The empty spellings are a plain transfer, NOT a refusal: the loader
        // reads both as empty calldata, so the frame keeps zero bytes there.
        for empty in [Json::from(""), Json::from("0x")] {
            let shared = shared();
            let ev = parse_event(&with_slot(result(), "data", empty.clone()), 1, &shared)
                .expect("empty calldata is a fact about the frame");
            assert!(ev.data.is_empty(), "data {empty} is empty calldata");
            assert_eq!(shared.counters().rejected_parse, 0);
        }

        // The empty string is a PRESENT spelling of empty calldata — the loader
        // reads it as a plain transfer — so the frame is kept, and it still
        // shadows the `data` it is spelled beside.
        {
            let shared = shared();
            let ev = parse_event(&with_slot(result(), "input", Json::from("")), 1, &shared)
                .expect("empty calldata is a fact about the frame");
            assert!(
                ev.data.is_empty(),
                "the shadowed `data` must not fill in for an empty `input`"
            );
            assert_eq!(shared.counters().rejected_parse, 0);
        }

        // `input` absent (and null) leaves `data` as the one calldata field,
        // and a readable `input` is the calldata verbatim.
        for absent in [None, Some(Json::Null)] {
            let shared = shared();
            let obj = match absent.clone() {
                None => without_slot(result(), "input"),
                Some(value) => with_slot(result(), "input", value),
            };
            let ev = parse_event(&obj, 1, &shared).expect("`data` carries the calldata");
            assert_eq!(ev.data.as_ref(), [0xde, 0xad, 0xbe, 0xef]);
            assert_eq!(shared.counters().rejected_parse, 0, "input {absent:?}");
        }

        let readable = shared();
        let ev = parse_event(
            &with_slot(result(), "input", Json::from("0xc0ffee")),
            1,
            &readable,
        )
        .expect("a readable calldata spelling");
        assert_eq!(ev.data.as_ref(), [0xc0, 0xff, 0xee]);
        assert_eq!(readable.counters().rejected_parse, 0);
    }

    /// `value` is a negotiated quantity: a present spelling must read. The old
    /// `hex_u256(x.as_str()?)` refused a non-string with no count, and an
    /// unreadable string was refused — but the default carried it to zero.
    #[test]
    #[expect(clippy::expect_used, reason = "test fixtures fail loudly")]
    fn a_present_but_unreadable_value_is_rejected_and_counted() {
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
            let ev = parse_event(&with_slot(result(), "value", bad.clone()), 1, &shared);
            assert!(
                ev.is_none(),
                "value {bad} is present but unreadable: rejected, not native value zero"
            );
            assert_eq!(
                shared.counters().rejected_parse,
                1,
                "value {bad} is exactly one parse reject"
            );
        }

        // An ABSENT (or null) value is the documented omission, and zero is the
        // loader's own default for it.
        for absent in [None, Some(Json::Null)] {
            let shared = shared();
            let obj = match absent.clone() {
                None => without_slot(result(), "value"),
                Some(value) => with_slot(result(), "value", value),
            };
            let ev = parse_event(&obj, 1, &shared).expect("an absent value is the omission");
            assert_eq!(ev.value, U256::ZERO, "no value: {absent:?}");
            assert_eq!(shared.counters().rejected_parse, 0);
        }

        let shared = shared();
        let ev = parse_event(
            &with_slot(result(), "value", Json::from("0x1a")),
            1,
            &shared,
        )
        .expect("a hex quantity reads");
        assert_eq!(ev.value, U256::from(0x1a));
    }

    /// Every remaining quantity keeps that same split, the EIP-2718 `type`
    /// included: `unwrap_or_default()` answered 0 for every unreadable spelling,
    /// so fees, a gas limit, a nonce or a type the wire never stated reached the
    /// frame as a default. A type wider than its byte is a malformed frame, not
    /// legacy 0.
    #[test]
    #[expect(clippy::expect_used, reason = "test fixtures fail loudly")]
    fn a_present_but_unreadable_quantity_is_rejected_and_counted() {
        for slot in [
            "chainId",
            "gas",
            "nonce",
            "type",
            "maxFeePerGas",
            "maxPriorityFeePerGas",
        ] {
            for bad in [
                serde_json::json!(1234),
                serde_json::json!(true),
                serde_json::json!({}),
                serde_json::json!(""),
                serde_json::json!("0xzz"),
                serde_json::json!("0x0x1"),
            ] {
                let shared = shared();
                let ev = parse_event(&with_slot(result(), slot, bad.clone()), 1, &shared);
                assert!(
                    ev.is_none(),
                    "{slot} {bad} is present but unreadable: rejected, not a default"
                );
                assert_eq!(
                    shared.counters().rejected_parse,
                    1,
                    "{slot} {bad} is exactly one parse reject"
                );
            }
        }

        {
            let shared = shared();
            let ev = parse_event(
                &with_slot(result(), "type", Json::from("0x1234")),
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
            let ev = parse_event(&without_slot(result(), "chainId"), 1, &shared);
            assert!(
                ev.is_none(),
                "a frame with no chain statement cannot be attributed to this chain"
            );
            assert_eq!(shared.counters().rejected_parse, 1);
            assert_eq!(shared.counters().rejected_chain_id, 0);
        }

        // A readable type still lands, and a readable chain id that is not ours
        // stays the chain gate's own reject — not a parse reject.
        let readable = shared();
        let ev = parse_event(
            &with_slot(result(), "type", Json::from("0x1")),
            1,
            &readable,
        )
        .expect("a readable type");
        assert_eq!(ev.tx_type, 1);
        assert_eq!(readable.counters().rejected_parse, 0);

        let foreign = shared();
        let ev = parse_event(
            &with_slot(result(), "chainId", Json::from("0x89")),
            1,
            &foreign,
        );
        assert!(ev.is_none(), "another chain is not this feed's frame");
        assert_eq!(foreign.counters().rejected_parse, 0);
        assert_eq!(foreign.counters().rejected_chain_id, 1);
    }

    /// One connected client socket against a mock server that accepts and then
    /// holds the connection open: the backrun wire writes nothing, so a live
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

    /// A non-null `error` is a failure, never data: the searcher stream can
    /// answer a notice with an `error` AND still carry a `params.result`, and
    /// reading that result would publish a transaction the stream never
    /// delivered. The error case refuses the frame, and a null (or absent)
    /// `error` leaves the notice a normal delivery.
    #[tokio::test]
    async fn an_error_frame_is_refused_before_any_result_is_read() {
        let refused = shared();
        let mut ws = mock_socket().await;
        let mut wire = BackrunWire::new(1);

        let verdict = wire
            .handle_frame(
                &mut ws,
                &refused,
                Some("0x1"),
                serde_json::json!({
                    "jsonrpc": "2.0",
                    "method": "eth_subscription",
                    "error": { "code": -32000, "message": "upstream timeout" },
                    "params": { "subscription": "0x1", "result": result() },
                }),
            )
            .await;
        assert_eq!(verdict, FrameVerdict::Continue);
        assert_eq!(
            refused.counters().accepted,
            0,
            "an error notice's result is not a pending tx"
        );
        assert_eq!(
            refused.counters().rejected_parse,
            1,
            "the error notice is refused exactly once"
        );

        // The null and absent spellings are the ordinary delivery.
        for error in [None, Some(Json::Null)] {
            let mut frame = serde_json::json!({
                "jsonrpc": "2.0",
                "method": "eth_subscription",
                "params": { "subscription": "0x1", "result": result() },
            });
            if let Some(error) = error {
                frame["error"] = error;
            }
            let accepted = shared();
            let verdict = wire
                .handle_frame(&mut ws, &accepted, Some("0x1"), frame)
                .await;
            assert_eq!(verdict, FrameVerdict::Continue);
            assert_eq!(
                accepted.counters().accepted,
                1,
                "a notice with no error carries its tx"
            );
            assert_eq!(accepted.counters().rejected_parse, 0);
        }
    }
}
