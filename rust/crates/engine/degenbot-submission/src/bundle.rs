//! `MEVBlocker` backrun-bundle submission.
//!
//! Wire contract per docs.mevblocker.io (searcher onboarding):
//!
//! - bid: `eth_sendBundle` over `wss://searchers.mevblocker.io` with
//!   `params[0] = { `txs`: ["<targetTxHash>", "<rawSignedBackrunTx>"],
//!   `blockNumber`: "<hex>", `replacementUuid`: "<uuid>" }` — the FIRST element
//!   is the pending TARGET's hash (not an encoded tx) and the SECOND is the
//!   signed raw backrun bytes.
//! - cancel: `eth_cancelBundle` with `{ `replacementUuid` }` (also accepted as
//!   an empty-`txs` `eth_sendBundle`).
//!
//! The backrun pays its bid to the bundle fee recipient (`block.coinbase`)
//! via the executor's packed-config bribe fields (`bribe_bips`,
//! `bribe_recipient_idx = 0`) — see `encode_config_word`, single-sourced with
//! `cmd_executor.vy`.
//!
//! Transport is a minimal async WS relay (one connect per send batch); the
//! driver task owns session policy. JSON wire shapes are golden-tested.

use std::time::Duration;

use alloy::eips::BlockId;
use alloy::primitives::{Address, Bytes, B256, U256};
use alloy::rpc::types::eth::{
    Bundle, StateContext, TransactionIndex, TransactionInput, TransactionRequest,
};
use futures_util::{SinkExt, StreamExt};
use serde_json::{json, Value as Json};
use tokio_tungstenite::{connect_async, tungstenite::Message};

pub const MEVBLOCKER_STREAM_URL: &str = "wss://searchers.mevblocker.io";
pub const MEVBLOCKER_HTTP_URL: &str = "https://rpc.mevblocker.io";

/// A backrun bundle bid.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct BundleBid {
    /// The pending TARGET transaction's hash (first `txs` element).
    pub target_tx_hash: B256,
    /// SIGNED raw backrun transaction bytes (second `txs` element).
    pub backrun_raw: alloy::primitives::Bytes,
    /// Hex-encoded block number the bundle is valid for.
    pub block_number: u64,
    /// Replacement/cancel UUID (deterministic per (target, block) upstream).
    pub replacement_uuid: String,
}

/// Build the `eth_sendBundle` JSON-RPC request (golden-tested wire shape).
///
/// Diverges from alloy's `Bundle<TxReq>` (the `eth_callMany` wire type): the
/// `MEVBlocker` searcher docs key the list as `txs` (a target tx HASH plus raw
/// signed bytes, not transaction requests) and carry `blockNumber` /
/// `replacementUuid`. Pinned by `send_bundle_and_cancels_diverge_from_alloy_bundles`.
///
/// Wire-identical to alloy v2.9 `alloy-rpc-types-mev::EthSendBundle` built with
/// `txs: Vec<Bytes> = [target_hash_bytes, backrun_raw]`, `block_number`, and
/// `replacement_uuid: Some(..)`; its timestamp, reverting/dropping/refund,
/// and extra fields all default to omitted. Kept hand-rolled: the sibling
/// envelopes below cannot all adopt the type, and the type would treat the
/// target HASH as a raw tx `Bytes` so its `bundle_hash()` would hash the hash
/// instead of a transaction envelope.
#[must_use]
pub fn eth_send_bundle_request(bid: &BundleBid) -> Json {
    json!({
        "jsonrpc": "2.0",
        "id": 1,
        "method": "eth_sendBundle",
        "params": [ {
            "txs": [
                format!("0x{}", alloy::hex::encode(bid.target_tx_hash)),
                format!("0x{}", alloy::hex::encode(&bid.backrun_raw)),
            ],
            "blockNumber": format!("0x{:x}", bid.block_number),
            "replacementUuid": bid.replacement_uuid,
        } ]
    })
}

/// Build the `eth_cancelBundle` request (``replacementUuid`` only).
///
/// Wire-identical to alloy v2.9 `alloy-rpc-types-mev::EthCancelBundle`
/// (`replacement_uuid: String`), kept hand-rolled alongside the other
/// envelopes. Shape pinned by `send_bundle_and_cancels_diverge_from_alloy_bundles`.
#[must_use]
pub fn eth_cancel_bundle_request(replacement_uuid: &str) -> Json {
    json!({
        "jsonrpc": "2.0",
        "id": 1,
        "method": "eth_cancelBundle",
        "params": [ { "replacementUuid": replacement_uuid } ]
    })
}

/// Build the empty-`txs` `eth_sendBundle` cancel (Option 1 on the docs page).
///
/// Cannot be modelled by alloy v2.9 `EthSendBundle`: its `block_number: u64`
/// is required and serialized as hex `blockNumber`, so the type always emits
/// a `blockNumber` key this wire shape lacks. Also diverges from alloy's
/// `Bundle<TxReq>` like the bid above; pinned by the cancel-shape divergence
/// test.
#[must_use]
pub fn eth_send_bundle_cancel_request(replacement_uuid: &str) -> Json {
    json!({
        "jsonrpc": "2.0",
        "id": 1,
        "method": "eth_sendBundle",
        "params": [ { "txs": [], "replacementUuid": replacement_uuid } ]
    })
}

/// The alloy-typed `eth_callMany` bundle carrying the sim's call legs.
fn call_many_bundle(transactions: &[TransactionRequest]) -> Bundle<TransactionRequest> {
    Bundle {
        transactions: transactions.to_vec(),
        block_override: None,
    }
}

/// The alloy-typed `eth_callMany` state context: the block anchor plus
/// `transactionIndex: 0` (the pending target's position at the head).
fn call_many_state_context(state_block: BlockId) -> StateContext {
    StateContext {
        block_number: Some(state_block),
        transaction_index: Some(TransactionIndex::Index(0)),
    }
}

/// Build the `eth_callMany` bundle-sim params in the searcher-docs shape
/// (doc step 2, upgraded to a requirement for backrun gating):
/// `params[0] = { transactions: [targetCall, backrunCall] }` executes the
/// pending TARGET -- as an unsigned call object, every field of which the feed
/// wire provides -- followed by our backrun, atomically. A head-only sim of
/// the backrun alone asks the wrong question: a legitimate backrun's profit
/// exists ONLY after the target lands, so the pre-target state structurally
/// rejects perfect backruns and admits only cycles that were already live (the
/// weakest possible bids).
///
/// The wire shape is alloy's `Bundle<TransactionRequest>` plus
/// `StateContext`. The single-bundle object at `params[0]` is the documented
/// divergence: alloy's `CallManyList` models the mev-geth block list
/// (`Vec<Bundle<TxReq>>`), which `eth_call_many_bundle_sim_list_params`
/// serves. Both shapes are pinned by tests.
#[must_use]
pub fn eth_call_many_bundle_sim_params(
    transactions: &[TransactionRequest],
    state_block: BlockId,
) -> Json {
    json!([
        call_many_bundle(transactions),
        call_many_state_context(state_block),
    ])
}

/// Build the `eth_callMany` bundle-sim params in the mev-geth block-list shape
/// reth parses: `params[0] = [{ transactions: [...] },]` (alloy's
/// `CallManyList` `Vec<Bundle<TxReq>>`) plus the same `StateContext`.
#[must_use]
pub fn eth_call_many_bundle_sim_list_params(
    transactions: &[TransactionRequest],
    state_block: BlockId,
) -> Json {
    json!([
        [call_many_bundle(transactions)],
        call_many_state_context(state_block),
    ])
}

/// The backrun leg's alloy-typed call request for the sim (the operator
/// calling our executor with the composed calldata).
#[must_use]
pub fn backrun_sim_call(
    operator: Address,
    executor: Address,
    calldata: &Bytes,
    gas_limit: u64,
    max_fee_per_gas: u128,
) -> TransactionRequest {
    // `data` (not `input`) keeps the pre-typed wire bytes identical; the
    // legacy spelling is the one the node accepted before adoption.
    TransactionRequest::default()
        .from(operator)
        .to(executor)
        .input(TransactionInput {
            input: None,
            data: Some(calldata.clone()),
        })
        .gas_limit(gas_limit)
        .gas_price(max_fee_per_gas)
        .value(U256::ZERO)
}
/// Deterministic ``replacementUuid`` per (target hash, block): idempotent
/// replace/cancel across retries without a UUID crate (32 hex chars).
#[must_use]
pub fn replacement_uuid_for(target: B256, block: u64) -> String {
    let seed = alloy::primitives::keccak256(*target);
    format!("degenbot-{block:08x}-{}", &alloy::hex::encode(seed)[..16])
}

/// Packed `execute()` config word, single-sourced with `cmd_executor.vy`:
/// `(min_profit << 32) | (bribe_recipient_idx << 24) | (bribe_bips << 8)
/// | profit_mode`.
///
/// - bits 0-7: measured balance domain (1 = physical WETH+ETH, 2 = ERC6909),
/// - bits 8-23: bribe bips over the pool-index-`bribe_recipient_idx`
///   recipient (0 = `block.coinbase` = the bundle fee recipient),
/// - bits 32-255: minimum gross increase in the configured balance domain.
#[must_use]
pub fn encode_config_word(
    profit_mode: u8,
    bribe_bips: u16,
    bribe_recipient_idx: u8,
    min_profit: U256,
) -> U256 {
    (min_profit << 32)
        | (U256::from(bribe_recipient_idx) << 24)
        | (U256::from(bribe_bips) << 8)
        | U256::from(profit_mode)
}

/// Decode helper for round-trip tests (and the telemetry logger).
#[must_use]
pub fn decode_config_word(config: U256) -> (u8, u16, u8, U256) {
    let mode_word = config & U256::from(0xff_u64);
    let profit_mode =
        u8::try_from(u64::try_from(mode_word).unwrap_or_default()).unwrap_or_default();
    let bips_word = (config >> 8) & U256::from(0xff_ff_u64);
    let bribe_bips =
        u16::try_from(u64::try_from(bips_word).unwrap_or_default()).unwrap_or_default();
    let idx_word = (config >> 24) & U256::from(0xff_u64);
    let bribe_recipient_idx =
        u8::try_from(u64::try_from(idx_word).unwrap_or_default()).unwrap_or_default();
    let min_profit = config >> 32;
    (profit_mode, bribe_bips, bribe_recipient_idx, min_profit)
}

/// Offline-review capture (gated by the typed `logging.trace_jsonl` key or
/// the session `trace.jsonl` fallback): append one JSON line describing a
/// bundle-wire round-trip (request envelope + relay response) so the auction
/// behavior can be replayed away from the hot loop. Best-effort: capture
/// failures never disturb submission.
pub fn trace_wire_jsonl(kind: &str, v: &Json) {
    // The typed `logging.trace_jsonl` key wins; absent, the capture defaults
    // to the session's `trace.jsonl` installed at boot (see degenbot-runs).
    let Some(path) = degenbot_runs::configured_trace_jsonl_path() else {
        return;
    };
    let mut line = json!({
        "ts_unix_ms": degenbot_core::time::unix_ms(),
        "kind": kind,
    });
    if let (Some(dst), Some(src)) = (line.as_object_mut(), v.as_object()) {
        for (k, val) in src {
            dst.insert(k.clone(), val.clone());
        }
    }
    degenbot_runs::append_trace_line(&path, &line.to_string());
}

/// Errors from the relay round-trip.
#[derive(Debug, thiserror::Error)]
pub enum BundleRelayError {
    #[error("ws connect failed: {0}")]
    Connect(String),
    #[error("ws send failed: {0}")]
    Send(String),
    #[error("ws closed before response")]
    Closed,
    #[error("timeout waiting for relay response")]
    Timeout,
    #[error("relay returned an error object: {0}")]
    RelayError(String),
}

/// One-shot WS submit: connect, send, await the response frame, close.
///
/// # Errors
///
/// Typed `BundleRelayError` on connect/send failures, response timeout, a
/// closed stream before the response, or a JSON-RPC error object.
/// The driver owns retry/session policy (bids are single-shot per block; a
/// dropped bid is a no-cost miss under the revert shield).
///
/// # Cancel safety
///
/// **Mostly cancel-safe**: the connect, the response await, and the close are
/// each a single `await` on a Tokio primitive that loses nothing when
/// dropped. Bids are **single-shot per block** by contract (see the driver's
/// retry/session policy above): there is no partial-progress state to resume,
/// so cancelling before the send means no bid was placed — and a cancelled
/// call that reached the send MUST NOT be retried (see the unsafe remainder
/// below).
///
/// **The unsafe remainder — the send is fire-and-forget once issued**: the
/// `ws.send(Message::Text(..))` is an await that, once its bytes are handed
/// to the transport, has already delivered the request to the relay. Dropping
/// this future AFTER the send but before the response leaves the relay having
/// received the bid while the caller never observes the reply. That is a
/// no-cost miss under the revert shield (the documented single-shot contract),
/// not a correctness hazard — but the caller MUST treat a cancelled
/// `send_request` as a **possible submit**, never as a guaranteed non-submit,
/// and MUST NOT re-send the same bid as if the first attempt had not left the
/// process. Cancel before the send `await` to be certain nothing was sent.
pub async fn send_request(
    url: &str,
    request: Json,
    timeout: Duration,
) -> Result<Json, BundleRelayError> {
    let request_url = url.to_string();
    let connect_fut = connect_async(request_url.as_str());
    let (mut ws, _) = tokio::time::timeout(timeout, connect_fut)
        .await
        .map_err(|_| BundleRelayError::Timeout)?
        .map_err(|e| BundleRelayError::Connect(e.to_string()))?;
    ws.send(Message::Text(request.to_string().into()))
        .await
        .map_err(|e| BundleRelayError::Send(e.to_string()))?;
    loop {
        let frame = tokio::time::timeout(timeout, ws.next())
            .await
            .map_err(|_| BundleRelayError::Timeout)?;
        match frame {
            None => return Err(BundleRelayError::Closed),
            Some(Err(e)) => return Err(BundleRelayError::Send(e.to_string())),
            Some(Ok(Message::Text(t))) => {
                let v: Json =
                    serde_json::from_str(t.as_str()).map_err(|_| BundleRelayError::Closed)?;
                if v.get("error").is_some() {
                    return Err(BundleRelayError::RelayError(v["error"].to_string()));
                }
                let _ = ws.send(Message::Close(None)).await;
                return Ok(v);
            }
            Some(Ok(Message::Ping(p))) => {
                let _ = ws.send(Message::Pong(p)).await;
            }
            Some(Ok(_)) => {}
        }
    }
}

#[cfg(test)]
#[expect(
    clippy::unwrap_used,
    reason = "tests: fixtures use unwrap for loud, precise failures"
)]
mod tests {
    use super::*;

    #[test]
    fn send_bundle_request_shape_matches_mevblocker_docs() {
        // docs.mevblocker.io/how-to/searchers/bid: params[0].txs[0] is the
        // TARGET's hash, txs[1] the signed backrun, blockNumber hex-pinned.
        let target = B256::repeat_byte(0x42);
        let raw = alloy::primitives::Bytes::from_static(&[0x02, 0xf8, 0x01]);
        let bid = BundleBid {
            target_tx_hash: target,
            backrun_raw: raw,
            block_number: 0x018c_aa48,
            replacement_uuid: String::from("degenbot-018caa48-42424242"),
        };
        let v = eth_send_bundle_request(&bid);
        assert_eq!(v["jsonrpc"], "2.0");
        assert_eq!(v["id"], 1);
        assert_eq!(v["method"], "eth_sendBundle");
        assert_eq!(
            v["params"][0]["txs"][0],
            "0x4242424242424242424242424242424242424242424242424242424242424242"
        );
        assert_eq!(v["params"][0]["txs"][1], "0x02f801");
        assert_eq!(v["params"][0]["blockNumber"], "0x18caa48");
        assert_eq!(
            v["params"][0]["replacementUuid"],
            "degenbot-018caa48-42424242"
        );
        // Exactly two elements: the target reference + our backrun.
        assert_eq!(v["params"][0]["txs"].as_array().map(Vec::len), Some(2));
    }

    #[test]
    fn cancel_request_only_carries_the_uuid() {
        let v = eth_cancel_bundle_request("u-1");
        assert_eq!(v["method"], "eth_cancelBundle");
        assert_eq!(v["params"][0]["replacementUuid"], "u-1");
        assert!(v["params"][0].get("txs").is_none());

        // The empty-txs eth_sendBundle cancel (the docs' option 1).
        let w = eth_send_bundle_cancel_request("u-2");
        assert_eq!(w["method"], "eth_sendBundle");
        assert_eq!(w["params"][0]["txs"].as_array().map(Vec::len), Some(0));
        assert_eq!(w["params"][0]["replacementUuid"], "u-2");
    }

    #[test]
    fn replacement_uuid_is_deterministic_and_separates_target_block() {
        let a = B256::repeat_byte(0x11);
        let b = B256::repeat_byte(0x22);
        let u1 = replacement_uuid_for(a, 1);
        let u1_again = replacement_uuid_for(a, 1);
        assert_eq!(
            u1, u1_again,
            "retry on the same (target, block) reuses the uuid — idempotent replace"
        );
        assert_ne!(
            replacement_uuid_for(a, 2),
            u1,
            "a new block is a new bid slot"
        );
        assert_ne!(
            replacement_uuid_for(b, 1),
            u1,
            "a new target is a new auction"
        );
    }

    fn sample_sim_transactions() -> [TransactionRequest; 2] {
        let target = TransactionRequest::default()
            .from(Address::repeat_byte(0xaa))
            .to(Address::repeat_byte(0xbb))
            .input(TransactionInput {
                input: None,
                data: Some(Bytes::from(vec![0xde, 0xad])),
            })
            .gas_limit(200_000)
            .gas_price(1_000_000_000)
            .value(U256::from(7));
        let backrun = backrun_sim_call(
            Address::repeat_byte(0xcc),
            Address::repeat_byte(0xdd),
            &Bytes::from(vec![0x01, 0x02]),
            21_000,
            1_000_000_000,
        );
        [target, backrun]
    }

    fn latest_block() -> BlockId {
        BlockId::Number(alloy::eips::BlockNumberOrTag::Latest)
    }

    #[test]
    fn call_many_bundle_sim_matches_the_hand_rolled_wire_shape() {
        // The existing goldens are the oracle: the typed build must be
        // byte-identical to the pre-adoption hand-rolled JSON.
        let [target, backrun] = sample_sim_transactions();
        let params = eth_call_many_bundle_sim_params(&[target, backrun], latest_block());
        let expected = json!([
            {
                "transactions": [
                    {
                        "from": "0xaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa",
                        "to": "0xbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbb",
                        "data": "0xdead",
                        "gas": "0x30d40",
                        "gasPrice": "0x3b9aca00",
                        "value": "0x7",
                    },
                    {
                        "from": "0xcccccccccccccccccccccccccccccccccccccccc",
                        "to": "0xdddddddddddddddddddddddddddddddddddddddd",
                        "data": "0x0102",
                        "gas": "0x5208",
                        "gasPrice": "0x3b9aca00",
                        "value": "0x0",
                    },
                ]
            },
            { "blockNumber": "latest", "transactionIndex": 0 },
        ]);
        assert_eq!(params, expected, "typed callMany params are byte-identical");

        // The bundle payload is alloy's Bundle<TransactionRequest>; the
        // single-object params[0] is our documented divergence from
        // alloy's Vec<Bundle> (CallManyList) list shape.
        let bundle: Bundle<TransactionRequest> = serde_json::from_value(params[0].clone()).unwrap();
        assert_eq!(bundle.transactions.len(), 2);
        assert_eq!(
            bundle.transactions[0].to,
            Some(alloy::primitives::TxKind::Call(Address::repeat_byte(0xbb))),
            "the pending target goes FIRST"
        );
        assert!(
            serde_json::from_value::<Vec<Bundle<TransactionRequest>>>(params[0].clone()).is_err(),
            "the doc shape is a single bundle, not alloy's block list"
        );
        let context: StateContext = serde_json::from_value(params[1].clone()).unwrap();
        assert_eq!(context.block_number, Some(latest_block()));
        assert_eq!(context.transaction_index, Some(TransactionIndex::Index(0)));
    }

    #[test]
    fn mev_geth_list_params_match_alloy_call_many_list() {
        let [target, backrun] = sample_sim_transactions();
        let doc =
            eth_call_many_bundle_sim_params(&[target.clone(), backrun.clone()], latest_block());
        let list = eth_call_many_bundle_sim_list_params(&[target, backrun], latest_block());

        let bundles: Vec<Bundle<TransactionRequest>> =
            serde_json::from_value(list[0].clone()).unwrap();
        assert_eq!(bundles.len(), 1);
        assert_eq!(bundles[0].transactions.len(), 2);
        let context: StateContext = serde_json::from_value(list[1].clone()).unwrap();
        assert_eq!(context.block_number, Some(latest_block()));
        assert_eq!(context.transaction_index, Some(TransactionIndex::Index(0)));
        assert_eq!(
            doc[0], list[0][0],
            "the list shape only re-wraps the same typed bundle"
        );
        assert_eq!(doc[1], list[1], "both shapes share the state context");
    }

    #[test]
    fn send_bundle_and_cancels_diverge_from_alloy_bundles() {
        let bid = BundleBid {
            target_tx_hash: B256::repeat_byte(0x11),
            backrun_raw: Bytes::from_static(&[0x02, 0xf8, 0x01]),
            block_number: 1,
            replacement_uuid: String::from("u-1"),
        };
        let req = eth_send_bundle_request(&bid);
        let shape = &req["params"][0];
        let keys: std::collections::BTreeSet<&str> = shape
            .as_object()
            .unwrap()
            .keys()
            .map(String::as_str)
            .collect();
        assert_eq!(
            keys,
            std::collections::BTreeSet::from(["blockNumber", "replacementUuid", "txs"]),
            "MEVBlocker keys the bundle with txs + blockNumber + replacementUuid"
        );
        assert_eq!(
            req.to_string(),
            r#"{"jsonrpc":"2.0","id":1,"method":"eth_sendBundle","params":[{"txs":["0x1111111111111111111111111111111111111111111111111111111111111111","0x02f801"],"blockNumber":"0x1","replacementUuid":"u-1"}]}"#,
            "byte-identical to alloy EthSendBundle field order (txs, blockNumber, replacementUuid)"
        );
        assert!(
            serde_json::from_value::<Bundle<TransactionRequest>>(shape.clone()).is_err(),
            "not alloy's Bundle<TransactionRequest> shape"
        );

        let cancel = eth_cancel_bundle_request("u-1");
        let cancel_shape = &cancel["params"][0];
        assert_eq!(cancel_shape, &json!({"replacementUuid": "u-1"}));
        assert_eq!(
            cancel.to_string(),
            r#"{"jsonrpc":"2.0","id":1,"method":"eth_cancelBundle","params":[{"replacementUuid":"u-1"}]}"#,
            "byte-identical to alloy EthCancelBundle"
        );
        assert!(
            serde_json::from_value::<Bundle<TransactionRequest>>(cancel_shape.clone()).is_err()
        );

        let empty_cancel = eth_send_bundle_cancel_request("u-2");
        let empty_shape = &empty_cancel["params"][0];
        assert_eq!(empty_shape, &json!({"txs": [], "replacementUuid": "u-2"}));
        assert!(
            empty_shape.get("blockNumber").is_none(),
            "alloy EthSendBundle requires and emits blockNumber, so it cannot model this shape"
        );
        assert_eq!(
            empty_cancel.to_string(),
            r#"{"jsonrpc":"2.0","id":1,"method":"eth_sendBundle","params":[{"txs":[],"replacementUuid":"u-2"}]}"#
        );
        assert!(serde_json::from_value::<Bundle<TransactionRequest>>(empty_shape.clone()).is_err());
    }
}
