//! The one `PendingTx` field parser for the pending-transaction feed wires
//! and the replay capture loader.
//!
//! The live feeds and the dry-run capture loader read the same frame
//! vocabulary from two JSON dialects: a node/searcher wire result (camelCase
//! keys, lowercase `0x` hex strings, required `chainId`/`gas`/`type`) and a
//! committed capture line (`snake_case` keys, JSON numbers plus decimal/`0x`/
//! `0X` quantity spellings, loader defaults for hand-authored omissions). The
//! dialect is explicit in [`PendingTxParsePolicy`]; the field-reading order,
//! shape checks, and absent/present split live once in this module so a new
//! field cannot be taught to one door and forgotten by the other.

use alloy::hex::FromHex;
use alloy::primitives::{Address, Bytes, B256, U256};
use degenbot_core::hex_utils::{
    parse_decimal_body, parse_hex_body, parse_hex_digits, strip_hex_prefix,
};
use degenbot_eventhub::PendingTx;
use serde_json::{Map as JsonMap, Value as Json};

/// Why a frame could not be parsed through [`parse_pending_tx_fields`].
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum PendingTxReject {
    /// The frame is malformed: a missing required field or an unreadable
    /// present spelling. A feed counts this as a parse reject; the capture
    /// loader drops the line.
    Malformed,
    /// A readable chain statement named a chain other than the feed's
    /// expected one. Only the wire policy has an expected chain; this is the
    /// chain gate's own reject, distinct from malformed input.
    WrongChain,
}

/// Which dialect a [`PendingTx`] object is read under.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum PendingTxParsePolicy {
    /// A live pending-transaction feed result (the `MEVBlocker` searcher
    /// stream result or a node's transaction body). Quantities are lowercase
    /// `0x` strings, `input` shadows `data`, `accessList` is camelCase, and
    /// `chainId`, `gas`, and `type` are required.
    Wire {
        /// The chain the feed is pinned to; a readable statement of another
        /// chain is [`PendingTxReject::WrongChain`].
        expected_chain_id: u64,
    },
    /// A committed capture JSONL line: `snake_case` keys, the capture's mixed
    /// quantity encodings, and the loader's documented defaults for omitted
    /// hand-authored fields. `now` stamps an absent `received_unix_ms`.
    Capture {
        /// The loader's local receive stamp for a line that omits
        /// `received_unix_ms`.
        now: u64,
    },
}

/// Parse one frame object under the selected dialect's policy.
///
/// The field order is the wire parser's order (`chain` -> sender -> target ->
/// hash -> calldata -> quantities -> type -> access list -> signed wire bytes),
/// so a frame carrying several faults reports the first one in the same order
/// for both doors.
///
/// # Errors
///
/// [`PendingTxReject::WrongChain`] when the wire policy's expected chain id
/// disagrees with a readable chain statement; [`PendingTxReject::Malformed`]
/// for an absent required field or any present-but-unreadable spelling.
pub fn parse_pending_tx_fields(
    obj: &JsonMap<String, Json>,
    policy: PendingTxParsePolicy,
) -> Result<PendingTx, PendingTxReject> {
    match policy {
        PendingTxParsePolicy::Wire { expected_chain_id } => {
            parse_fields(obj, &WireFields { expected_chain_id })
        }
        PendingTxParsePolicy::Capture { now } => parse_fields(obj, &CaptureFields { now }),
    }
}

/// One frame dialect's field readers. The shared parser below owns the field
/// order and output construction; each policy owns only the dialect's key
/// spelling, numeric grammar, and defaults.
trait FrameFields {
    fn chain_id(&self, obj: &JsonMap<String, Json>) -> Result<u64, PendingTxReject>;
    fn from(&self, obj: &JsonMap<String, Json>) -> Result<Address, PendingTxReject>;
    fn to(&self, obj: &JsonMap<String, Json>) -> Result<Option<Address>, PendingTxReject>;
    fn value(&self, obj: &JsonMap<String, Json>) -> Result<U256, PendingTxReject>;
    fn data(&self, obj: &JsonMap<String, Json>) -> Result<Bytes, PendingTxReject>;
    fn gas(&self, obj: &JsonMap<String, Json>) -> Result<u64, PendingTxReject>;
    fn max_fee_per_gas(&self, obj: &JsonMap<String, Json>) -> Result<u128, PendingTxReject>;
    fn max_priority_fee_per_gas(
        &self,
        obj: &JsonMap<String, Json>,
    ) -> Result<u128, PendingTxReject>;
    fn nonce(&self, obj: &JsonMap<String, Json>) -> Result<u64, PendingTxReject>;
    fn hash(&self, obj: &JsonMap<String, Json>) -> Result<B256, PendingTxReject>;
    fn access_list(&self, obj: &JsonMap<String, Json>) -> Result<Json, PendingTxReject>;
    fn tx_type(&self, obj: &JsonMap<String, Json>) -> Result<u8, PendingTxReject>;
    fn received_unix_ms(&self, obj: &JsonMap<String, Json>) -> Result<u64, PendingTxReject>;
    fn raw_signed_tx(&self, obj: &JsonMap<String, Json>) -> Result<Option<Bytes>, PendingTxReject>;
}

fn parse_fields<P: FrameFields>(
    obj: &JsonMap<String, Json>,
    fields: &P,
) -> Result<PendingTx, PendingTxReject> {
    let chain_id = fields.chain_id(obj)?;
    let from = fields.from(obj)?;
    let to = fields.to(obj)?;
    let hash = fields.hash(obj)?;
    let data = fields.data(obj)?;
    let value = fields.value(obj)?;
    let gas = fields.gas(obj)?;
    let max_fee_per_gas = fields.max_fee_per_gas(obj)?;
    let max_priority_fee_per_gas = fields.max_priority_fee_per_gas(obj)?;
    let nonce = fields.nonce(obj)?;
    let tx_type = fields.tx_type(obj)?;
    let access_list = fields.access_list(obj)?;
    let raw_signed_tx = fields.raw_signed_tx(obj)?;
    let received_unix_ms = fields.received_unix_ms(obj)?;
    Ok(PendingTx {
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
        received_unix_ms,
        raw_signed_tx,
    })
}

// ------------------------- wire dialect -------------------------

/// Live feed wire dialect: lowercase-`0x` string quantities, `input` shadowing
/// `data`, camelCase keys, and required `chainId`/`gas`/`type`.
struct WireFields {
    expected_chain_id: u64,
}

/// One wire quantity's spelling: at most one LOWERCASE `0x` prefix, then the
/// body read as hex; digit-free bodies refuse (the family's one home is
/// `degenbot_core::hex_utils::parse_hex_digits`).
pub(crate) fn wire_hex_quantity(s: &str) -> Option<U256> {
    parse_hex_digits::<U256>(s.strip_prefix("0x").unwrap_or(s)).ok()
}

/// One wire quantity read through the feed pump's radix-16 door: optional
/// lowercase `0x`, no defaults, `None` on any shape or digit failure.
fn wire_hex_u64(value: &Json) -> Option<u64> {
    let s = value.as_str()?;
    u64::from_str_radix(s.strip_prefix("0x").unwrap_or(s), 16).ok()
}

fn wire_hex_u128(value: &Json) -> Option<u128> {
    let s = value.as_str()?;
    u128::from_str_radix(s.strip_prefix("0x").unwrap_or(s), 16).ok()
}

fn present<'a>(obj: &'a JsonMap<String, Json>, key: &str) -> Option<&'a Json> {
    obj.get(key).filter(|value| !value.is_null())
}

fn wire_quantity_field<T>(
    obj: &JsonMap<String, Json>,
    key: &str,
    default: T,
    read: impl FnOnce(&Json) -> Option<T>,
) -> Result<T, PendingTxReject> {
    let Some(value) = present(obj, key) else {
        return Ok(default);
    };
    read(value).ok_or(PendingTxReject::Malformed)
}

fn wire_required_quantity_field<T>(
    obj: &JsonMap<String, Json>,
    key: &str,
    read: impl FnOnce(&Json) -> Option<T>,
) -> Result<T, PendingTxReject> {
    let value = present(obj, key).ok_or(PendingTxReject::Malformed)?;
    read(value).ok_or(PendingTxReject::Malformed)
}

fn wire_address(value: &Json) -> Option<Address> {
    value.as_str().and_then(|s| Address::from_hex(s).ok())
}

fn array_or_null(obj: &JsonMap<String, Json>, key: &str) -> Result<Json, PendingTxReject> {
    match obj.get(key) {
        None | Some(Json::Null) => Ok(Json::Null),
        Some(value) if value.is_array() => Ok(value.clone()),
        Some(_) => Err(PendingTxReject::Malformed),
    }
}

impl FrameFields for WireFields {
    fn chain_id(&self, obj: &JsonMap<String, Json>) -> Result<u64, PendingTxReject> {
        let value = present(obj, "chainId").ok_or(PendingTxReject::Malformed)?;
        let id = wire_hex_u64(value).ok_or(PendingTxReject::Malformed)?;
        if id != self.expected_chain_id {
            return Err(PendingTxReject::WrongChain);
        }
        Ok(id)
    }

    fn from(&self, obj: &JsonMap<String, Json>) -> Result<Address, PendingTxReject> {
        obj.get("from")
            .and_then(wire_address)
            .ok_or(PendingTxReject::Malformed)
    }

    fn to(&self, obj: &JsonMap<String, Json>) -> Result<Option<Address>, PendingTxReject> {
        match obj.get("to") {
            None | Some(Json::Null) => Ok(None),
            Some(value) => wire_address(value)
                .map(Some)
                .ok_or(PendingTxReject::Malformed),
        }
    }

    fn value(&self, obj: &JsonMap<String, Json>) -> Result<U256, PendingTxReject> {
        wire_quantity_field(obj, "value", U256::ZERO, |x| {
            x.as_str().and_then(wire_hex_quantity)
        })
    }

    fn data(&self, obj: &JsonMap<String, Json>) -> Result<Bytes, PendingTxReject> {
        let selected = match obj.get("input") {
            None | Some(Json::Null) => obj.get("data"),
            Some(input) => Some(input),
        };
        let Some(value) = selected.filter(|value| !value.is_null()) else {
            return Ok(Bytes::new());
        };
        value
            .as_str()
            .and_then(|s| alloy::hex::decode(s).ok())
            .map(Bytes::from)
            .ok_or(PendingTxReject::Malformed)
    }

    fn gas(&self, obj: &JsonMap<String, Json>) -> Result<u64, PendingTxReject> {
        wire_required_quantity_field(obj, "gas", wire_hex_u64)
    }

    fn max_fee_per_gas(&self, obj: &JsonMap<String, Json>) -> Result<u128, PendingTxReject> {
        wire_quantity_field(obj, "maxFeePerGas", 0_u128, wire_hex_u128)
    }

    fn max_priority_fee_per_gas(
        &self,
        obj: &JsonMap<String, Json>,
    ) -> Result<u128, PendingTxReject> {
        wire_quantity_field(obj, "maxPriorityFeePerGas", 0_u128, wire_hex_u128)
    }

    fn nonce(&self, obj: &JsonMap<String, Json>) -> Result<u64, PendingTxReject> {
        wire_quantity_field(obj, "nonce", 0_u64, wire_hex_u64)
    }

    fn hash(&self, obj: &JsonMap<String, Json>) -> Result<B256, PendingTxReject> {
        obj.get("hash")
            .and_then(Json::as_str)
            .and_then(|h| B256::from_hex(h).ok())
            .ok_or(PendingTxReject::Malformed)
    }

    fn access_list(&self, obj: &JsonMap<String, Json>) -> Result<Json, PendingTxReject> {
        array_or_null(obj, "accessList")
    }

    fn tx_type(&self, obj: &JsonMap<String, Json>) -> Result<u8, PendingTxReject> {
        let value = wire_required_quantity_field(obj, "type", wire_hex_u64)?;
        u8::try_from(value).map_err(|_| PendingTxReject::Malformed)
    }

    fn received_unix_ms(&self, _obj: &JsonMap<String, Json>) -> Result<u64, PendingTxReject> {
        Ok(degenbot_core::time::unix_ms())
    }

    fn raw_signed_tx(&self, obj: &JsonMap<String, Json>) -> Result<Option<Bytes>, PendingTxReject> {
        match obj.get("raw") {
            None | Some(Json::Null) => Ok(None),
            Some(value) => {
                let Some(bytes) = value.as_str().and_then(|s| alloy::hex::decode(s).ok()) else {
                    return Err(PendingTxReject::Malformed);
                };
                Ok(Some(Bytes::from(bytes)).filter(|bytes: &Bytes| !bytes.is_empty()))
            }
        }
    }
}

// ------------------------- capture dialect -------------------------

/// Capture JSONL dialect: `snake_case` keys, the capture's mixed quantity
/// encodings, and the loader's documented defaults for omitted fields.
struct CaptureFields {
    now: u64,
}

/// One capture quantity: an unsigned JSON integer, or a string in decimal or
/// `0x`/`0X` hex form, read verbatim (no trim) through the family's one digit
/// home so a digit-free body refuses instead of answering zero.
#[must_use]
pub fn capture_quantity(value: &Json) -> Option<U256> {
    match value {
        Json::Number(n) => n.as_u64().map(U256::from),
        Json::String(s) => {
            if s.starts_with("0x") || s.starts_with("0X") {
                parse_hex_body::<U256>(s).ok()
            } else {
                parse_decimal_body::<U256>(s).ok()
            }
        }
        _ => None,
    }
}

/// One capture byte field under the workspace's one prefix rule
/// (`strip_hex_prefix`): at most one `0x`/`0X`, a second refused, and an even
/// digit count so the decoder cannot pad a different byte string.
fn capture_hex_bytes(text: &str) -> Option<Vec<u8>> {
    let body = strip_hex_prefix(text).ok()?;
    if body.len() % 2 != 0 {
        return None;
    }
    alloy::hex::decode(body).ok()
}

/// One capture `bytes32` identity field under that same prefix rule.
fn capture_hash(text: &str) -> Option<B256> {
    let body = strip_hex_prefix(text).ok()?;
    body.parse::<B256>().ok()
}

fn capture_quantity_field(
    obj: &JsonMap<String, Json>,
    key: &str,
    default: U256,
) -> Result<U256, PendingTxReject> {
    match obj.get(key) {
        None | Some(Json::Null) => Ok(default),
        Some(value) => capture_quantity(value).ok_or(PendingTxReject::Malformed),
    }
}

fn capture_u64_field(
    obj: &JsonMap<String, Json>,
    key: &str,
    default: u64,
) -> Result<u64, PendingTxReject> {
    let value = capture_quantity_field(obj, key, U256::from(default))?;
    u64::try_from(value).map_err(|_| PendingTxReject::Malformed)
}

fn capture_u128_field(
    obj: &JsonMap<String, Json>,
    key: &str,
    default: u128,
) -> Result<u128, PendingTxReject> {
    let value = capture_quantity_field(obj, key, U256::from(default))?;
    u128::try_from(value).map_err(|_| PendingTxReject::Malformed)
}

fn capture_address(value: &Json) -> Option<Address> {
    value.as_str().and_then(|s| s.parse::<Address>().ok())
}

impl FrameFields for CaptureFields {
    fn chain_id(&self, obj: &JsonMap<String, Json>) -> Result<u64, PendingTxReject> {
        capture_u64_field(obj, "chain_id", 1)
    }

    fn from(&self, obj: &JsonMap<String, Json>) -> Result<Address, PendingTxReject> {
        obj.get("from")
            .and_then(capture_address)
            .ok_or(PendingTxReject::Malformed)
    }

    fn to(&self, obj: &JsonMap<String, Json>) -> Result<Option<Address>, PendingTxReject> {
        match obj.get("to") {
            None | Some(Json::Null) => Ok(None),
            Some(value) => capture_address(value)
                .map(Some)
                .ok_or(PendingTxReject::Malformed),
        }
    }

    fn value(&self, obj: &JsonMap<String, Json>) -> Result<U256, PendingTxReject> {
        capture_quantity_field(obj, "value", U256::ZERO)
    }

    fn data(&self, obj: &JsonMap<String, Json>) -> Result<Bytes, PendingTxReject> {
        match obj.get("data") {
            None | Some(Json::Null) => Ok(Bytes::new()),
            Some(Json::String(s)) if s.is_empty() => Ok(Bytes::new()),
            Some(Json::String(s)) => capture_hex_bytes(s)
                .map(Bytes::from)
                .ok_or(PendingTxReject::Malformed),
            Some(_) => Err(PendingTxReject::Malformed),
        }
    }

    fn gas(&self, obj: &JsonMap<String, Json>) -> Result<u64, PendingTxReject> {
        capture_u64_field(obj, "gas", 120_000)
    }

    fn max_fee_per_gas(&self, obj: &JsonMap<String, Json>) -> Result<u128, PendingTxReject> {
        capture_u128_field(obj, "max_fee_per_gas", 0)
    }

    fn max_priority_fee_per_gas(
        &self,
        obj: &JsonMap<String, Json>,
    ) -> Result<u128, PendingTxReject> {
        capture_u128_field(obj, "max_priority_fee_per_gas", 0)
    }

    fn nonce(&self, obj: &JsonMap<String, Json>) -> Result<u64, PendingTxReject> {
        capture_u64_field(obj, "nonce", 0)
    }

    fn hash(&self, obj: &JsonMap<String, Json>) -> Result<B256, PendingTxReject> {
        match obj.get("hash") {
            Some(Json::String(s)) if !s.is_empty() => {
                capture_hash(s).ok_or(PendingTxReject::Malformed)
            }
            _ => Err(PendingTxReject::Malformed),
        }
    }

    fn access_list(&self, obj: &JsonMap<String, Json>) -> Result<Json, PendingTxReject> {
        array_or_null(obj, "access_list")
    }

    fn tx_type(&self, obj: &JsonMap<String, Json>) -> Result<u8, PendingTxReject> {
        let value = capture_u64_field(obj, "tx_type", 2)?;
        u8::try_from(value).map_err(|_| PendingTxReject::Malformed)
    }

    fn received_unix_ms(&self, obj: &JsonMap<String, Json>) -> Result<u64, PendingTxReject> {
        capture_u64_field(obj, "received_unix_ms", self.now)
    }

    fn raw_signed_tx(&self, obj: &JsonMap<String, Json>) -> Result<Option<Bytes>, PendingTxReject> {
        match obj.get("raw_signed_tx") {
            None | Some(Json::Null) => Ok(None),
            Some(Json::String(s)) => match capture_hex_bytes(s) {
                Some(bytes) if !bytes.is_empty() => Ok(Some(Bytes::from(bytes))),
                _ => Err(PendingTxReject::Malformed),
            },
            Some(_) => Err(PendingTxReject::Malformed),
        }
    }
}

#[cfg(test)]
#[expect(clippy::expect_used, reason = "test fixtures fail loudly")]
mod tests {
    use super::{capture_quantity, parse_pending_tx_fields, PendingTxParsePolicy, PendingTxReject};
    use alloy::primitives::U256;
    use serde_json::json;

    const HASH: &str = "0x9e66dcbc05cf6731b6b43394f2e53769e3481e0b0d67d984b0cd969c181c155a";
    const SENDER: &str = "0x5c603b8a137a40426e0ddfa981ec10c245af080e";

    /// The digit-free family at both doors: the capture quantity reader and
    /// the wire reader refuse empty/underscore bodies instead of replaying the
    /// zero `ruint` answers for them.
    #[test]
    fn both_policies_refuse_digit_free_quantities() {
        for text in ["", "0x", "_", "__", "0x_", "0x__"] {
            assert!(
                capture_quantity(&json!(text)).is_none(),
                "capture quantity {text:?} must refuse"
            );
            let obj = json!({
                "chainId": "0x1",
                "from": SENDER,
                "hash": HASH,
                "gas": "0x5208",
                "type": "0x2",
                "value": text,
            });
            let wire = parse_pending_tx_fields(
                obj.as_object().expect("fixture object"),
                PendingTxParsePolicy::Wire {
                    expected_chain_id: 1,
                },
            );
            assert_eq!(
                wire,
                Err(PendingTxReject::Malformed),
                "wire value {text:?} must refuse"
            );
        }
    }

    /// The explicit policy split: the wire dialect accepts only lowercase
    /// `0x` hex strings, while the capture dialect reads JSON numbers and
    /// decimal or `0X`/uppercase spellings across capture eras.
    #[test]
    fn wire_and_capture_policies_keep_their_own_quantity_grammar() {
        let wire_value = |value: serde_json::Value| {
            let mut obj = json!({
                "chainId": "0x1",
                "from": SENDER,
                "hash": HASH,
                "gas": "0x5208",
                "type": "0x2",
            });
            obj["value"] = value;
            parse_pending_tx_fields(
                obj.as_object().expect("fixture object"),
                PendingTxParsePolicy::Wire {
                    expected_chain_id: 1,
                },
            )
        };
        for capture_only in [json!(5), json!("0X10")] {
            assert_eq!(
                wire_value(capture_only.clone()),
                Err(PendingTxReject::Malformed),
                "wire refuses capture-only spelling {capture_only}"
            );
        }
        assert_eq!(
            wire_value(json!("0x5")).expect("wire lowercase hex").value,
            U256::from(5u8)
        );
        // A prefix-less numeric string is hex at the wire door and decimal at
        // the capture door: the same spelling names different quantities, so
        // the policy split is explicit rather than accidental.
        assert_eq!(
            wire_value(json!("10")).expect("wire prefix-less hex").value,
            U256::from(0x10u8)
        );

        let capture = |value: serde_json::Value| {
            let mut obj = json!({
                "chain_id": 1,
                "from": SENDER,
                "hash": HASH,
            });
            obj["value"] = value;
            parse_pending_tx_fields(
                obj.as_object().expect("fixture object"),
                PendingTxParsePolicy::Capture { now: 7 },
            )
        };
        for (value, expected) in [
            (json!(5), 5u64),
            (json!("5"), 5),
            (json!("0X10"), 16),
            (json!("0x10"), 16),
        ] {
            assert_eq!(
                capture(value.clone())
                    .expect("capture quantity encoding")
                    .value,
                U256::from(expected),
                "capture reads {value}"
            );
        }
    }

    /// The wire's `input` shadow and the capture's single `data` key are the
    /// same policy split across the calldata field: a present unreadable
    /// `input` refuses the wire instead of falling back to `data`.
    #[test]
    fn wire_calldata_shadow_policy_preserves_the_capture_key() {
        let mut obj = json!({
            "chainId": "0x1",
            "from": SENDER,
            "hash": HASH,
            "gas": "0x5208",
            "type": "0x2",
            "data": "0xdeadbeef",
            "input": "0xzz",
        });
        assert_eq!(
            parse_pending_tx_fields(
                obj.as_object().expect("fixture object"),
                PendingTxParsePolicy::Wire {
                    expected_chain_id: 1,
                },
            ),
            Err(PendingTxReject::Malformed),
            "the shadowed input refuses rather than reading data"
        );
        obj.as_object_mut().expect("object").remove("input");
        obj.as_object_mut().expect("object").remove("data");
        obj["data"] = json!("0xdeadbeef");
        let capture = parse_pending_tx_fields(
            obj.as_object().expect("fixture object"),
            PendingTxParsePolicy::Capture { now: 0 },
        )
        .expect("capture line reads data");
        assert_eq!(capture.data.as_ref(), [0xde, 0xad, 0xbe, 0xef]);
    }

    /// Chain attribution is the wire door's own gate: an absent chain is
    /// malformed, a readable foreign chain is `WrongChain`, and the capture
    /// loader's absent `chain_id` keeps its documented default of 1.
    #[test]
    fn chain_attribution_policy_differs_between_wire_and_capture() {
        let mut wire = json!({
            "from": SENDER,
            "hash": HASH,
            "gas": "0x5208",
            "type": "0x2",
        });
        assert_eq!(
            parse_pending_tx_fields(
                wire.as_object().expect("object"),
                PendingTxParsePolicy::Wire {
                    expected_chain_id: 1,
                },
            ),
            Err(PendingTxReject::Malformed)
        );
        wire["chainId"] = json!("0x89");
        assert_eq!(
            parse_pending_tx_fields(
                wire.as_object().expect("object"),
                PendingTxParsePolicy::Wire {
                    expected_chain_id: 1,
                },
            ),
            Err(PendingTxReject::WrongChain)
        );

        let capture = json!({
            "from": SENDER,
            "hash": HASH,
        });
        let frame = parse_pending_tx_fields(
            capture.as_object().expect("object"),
            PendingTxParsePolicy::Capture { now: 12 },
        )
        .expect("capture default chain");
        assert_eq!(frame.chain_id, 1);
        assert_eq!(frame.received_unix_ms, 12);
    }
}
