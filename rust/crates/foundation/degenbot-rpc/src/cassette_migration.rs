//! Migration of committed cassettes recorded through the pre-canonical
//! `aggregate3` envelope.
//!
//! This crate's encoder used to emit `aggregate3((bool,address,bytes)[])`
//! (`0x134dd343`), a signature no Multicall3 deployment answers, so every
//! recording taken through it holds one ledger entry per batch whose recorded
//! response is the node REFUSING the envelope — with the per-sub-call answers
//! recorded beside it, because the caller's fallback path issued them.
//!
//! The migration rewrites each such entry in place: the request becomes the
//! canonical `aggregate3((address,bool,bytes)[])` ([`crate::multicall3`]'s own
//! encoder), and its `(bool,bytes)[]` response is assembled STRICTLY from the
//! same cassette's recorded per-sub-call answers — a recorded success becomes
//! `(true, recorded result)`, a recorded error becomes `(false, "0x")`, and a
//! sub-call with no recorded answer refuses the whole cassette. Nothing is
//! invented: every response byte is a recorded answer, and the envelope is the
//! ABI's deterministic function of them.
//!
//! ## Atomicity and idempotency
//!
//! A pass either rewrites every legacy entry of a cassette or none: the rewrites
//! are computed first and applied after every entry was assembled, so a cassette
//! with one un-evidenced sub-call is left byte-identical. A second pass finds no
//! legacy entry and reports an empty [`Aggregate3Migration`].
//!
//! ## Provenance
//!
//! A migrated entry is NOT a raw wire capture of a batch response — the node
//! never answered the canonical envelope at that block during recording. It is a
//! derivation from that cassette's own recorded sub-call answers at their
//! original capture block, and the corpus note beside the fixtures says so.

use alloy::dyn_abi::{DynSolType, DynSolValue};
use alloy::primitives::{Address, Bytes};
use serde_json::{json, Value};

use crate::cassette::{entry_digest, entry_key, Cassette, CassetteEntry, CassetteResponse};
use crate::multicall3::encode_aggregate3;

/// `keccak256("aggregate3((bool,address,bytes)[])")[0..4]` = `0x134dd343`: the
/// selector the pre-canonical encoder emitted, and the only marker of a ledger
/// entry this migration rewrites.
pub const LEGACY_AGGREGATE3_SELECTOR: [u8; 4] = [0x13, 0x4d, 0xd3, 0x43];

/// One rewritten ledger entry.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct MigratedEntry {
    /// The key the entry was recorded under (the legacy envelope).
    pub old_key: String,
    /// The key it carries now (the canonical envelope).
    pub new_key: String,
    /// The recorded write digest of the legacy answer (the node's refusal).
    pub old_digest: String,
    /// The write digest of the assembled canonical answer.
    pub new_digest: String,
    /// How many sub-calls the envelope carried.
    pub sub_calls: usize,
}

/// What one migration pass changed.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct Aggregate3Migration {
    /// One row per rewritten entry, in ascending old-key order.
    pub entries: Vec<MigratedEntry>,
}

impl Aggregate3Migration {
    /// Whether the pass changed nothing.
    #[must_use]
    pub fn is_empty(&self) -> bool {
        self.entries.is_empty()
    }
}

/// Why a cassette cannot be migrated.
#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
pub enum Aggregate3MigrationError {
    /// A ledger key is not the `[method, params]` pair the recorder writes.
    #[error("cassette ledger key {key} is not a recorded request")]
    MalformedKey {
        /// The offending key.
        key: String,
    },
    /// The legacy request could not be read as an `aggregate3` call.
    #[error("legacy aggregate3 request {key} is malformed: {reason}")]
    MalformedRequest {
        /// The offending key.
        key: String,
        /// What was wrong with it.
        reason: String,
    },
    /// The recorded envelope carried `allowFailure = false`, whose batch answer
    /// cannot be derived from per-sub-call evidence (a single revert would have
    /// reverted the whole envelope).
    #[error("legacy aggregate3 request {key} recorded allowFailure = false")]
    RefusedAllowFailure {
        /// The offending key.
        key: String,
    },
    /// A sub-call in the envelope has no recorded answer in this cassette.
    #[error("legacy aggregate3 request {key}: sub-call {sub_call} has no recorded answer")]
    MissingSubCallAnswer {
        /// The legacy envelope's key.
        key: String,
        /// The derived sub-call key that is absent.
        sub_call: String,
    },
    /// A recorded sub-call answer is not `0x`-prefixed hex data.
    #[error("legacy aggregate3 request {key}: recorded answer for {sub_call} is not hex data ({reason})")]
    NonHexSubCallAnswer {
        /// The legacy envelope's key.
        key: String,
        /// The derived sub-call key.
        sub_call: String,
        /// What the recorded answer was instead.
        reason: String,
    },
    /// A recorded SUCCESS payload is not the `(bool,bytes)[]` of exactly this
    /// call list, so it cannot be carried over as the canonical answer.
    #[error("legacy aggregate3 request {key}: recorded success payload is unusable ({reason})")]
    UnusableCarriedPayload {
        /// The legacy envelope's key.
        key: String,
        /// Why the payload cannot be the canonical batch answer.
        reason: String,
    },
    /// The canonical key already holds an entry; overwriting recorded evidence
    /// is never this migration's call.
    #[error("canonical entry {key} already exists; refusing to overwrite recorded evidence")]
    CanonicalEntryExists {
        /// The canonical key that is already present.
        key: String,
    },
    /// The canonical request could not be encoded.
    #[error("legacy aggregate3 request {key} could not be re-encoded: {reason}")]
    Encode {
        /// The offending key.
        key: String,
        /// The encoder's reason.
        reason: String,
    },
}

/// Rewrite every legacy `aggregate3` entry of `cassette` into the canonical
/// envelope, deriving each response from the cassette's own recorded sub-call
/// answers.
///
/// The pass is atomic per cassette: on any [`Aggregate3MigrationError`] the
/// cassette is left untouched.
///
/// # Errors
///
/// [`Aggregate3MigrationError`] when a legacy request is unreadable, a sub-call
/// has no recorded answer, a recorded answer is not hex data, the canonical key
/// already exists, or the canonical request cannot be encoded.
pub fn migrate_legacy_aggregate3(
    cassette: &mut Cassette,
) -> Result<Aggregate3Migration, Aggregate3MigrationError> {
    let legacy_keys: Vec<String> = cassette
        .entries
        .keys()
        .filter(|key| key_carries_selector(key, LEGACY_AGGREGATE3_SELECTOR))
        .cloned()
        .collect();

    // Compute every rewrite before touching the ledger: a cassette that cannot
    // be migrated whole is left byte-identical.
    let mut rewrites = Vec::with_capacity(legacy_keys.len());
    for old_key in legacy_keys {
        rewrites.push(plan_one(cassette, &old_key)?);
    }

    let mut migration = Aggregate3Migration::default();
    for rewrite in rewrites {
        cassette.entries.remove(&rewrite.old_key);
        let entry = CassetteEntry {
            response: rewrite.response.clone(),
            digest: rewrite.new_digest.clone(),
        };
        cassette.entries.insert(rewrite.new_key.clone(), entry);
        migration.entries.push(MigratedEntry {
            old_key: rewrite.old_key,
            new_key: rewrite.new_key,
            old_digest: rewrite.old_digest,
            new_digest: rewrite.new_digest,
            sub_calls: rewrite.sub_calls,
        });
    }
    Ok(migration)
}

/// One planned rewrite: everything needed to apply it after every entry of the
/// cassette was assembled.
struct Rewrite {
    old_key: String,
    new_key: String,
    old_digest: String,
    new_digest: String,
    response: CassetteResponse,
    sub_calls: usize,
}

fn plan_one(cassette: &Cassette, old_key: &str) -> Result<Rewrite, Aggregate3MigrationError> {
    let (request, sub_calls) = plan_request(old_key)?;

    // Two recorded shapes reach here, and each has exactly one honest answer:
    //
    // - a SUCCESS payload already IS the batch's `(bool,bytes)[]` for this call
    //   list (an authored/synthesized capture answered by an emulator), and the
    //   return shape does not depend on the argument order, so it is carried
    //   verbatim once it accounts for exactly these calls;
    // - a FAILURE is the node refusing the non-canonical envelope (the defect),
    //   so the batch answer exists only as the per-sub-call answers the fallback
    //   recorded, and is assembled from them.
    let recorded_response = cassette
        .entries
        .get(old_key)
        .map(|entry| entry.response.clone())
        .ok_or_else(|| Aggregate3MigrationError::MalformedKey {
            key: old_key.to_string(),
        })?;
    let payload = match recorded_response {
        CassetteResponse::Success { result } => {
            let Value::String(hex) = result else {
                return Err(Aggregate3MigrationError::UnusableCarriedPayload {
                    key: old_key.to_string(),
                    reason: format!("recorded result is not a JSON string: {result}"),
                });
            };
            let payload = decode_hex_data(&hex).ok_or_else(|| {
                Aggregate3MigrationError::UnusableCarriedPayload {
                    key: old_key.to_string(),
                    reason: format!("recorded result is not 0x-hex: {hex}"),
                }
            })?;
            let carried = decode_batch_rows(&payload).map_err(|reason| {
                Aggregate3MigrationError::UnusableCarriedPayload {
                    key: old_key.to_string(),
                    reason,
                }
            })?;
            if carried.len() != sub_calls.len() {
                return Err(Aggregate3MigrationError::UnusableCarriedPayload {
                    key: old_key.to_string(),
                    reason: format!(
                        "recorded payload carries {} rows for {} sub-calls",
                        carried.len(),
                        sub_calls.len()
                    ),
                });
            }
            payload
        }
        CassetteResponse::Failure { .. } => {
            let block_tag = request.block_tag.as_ref().ok_or_else(|| {
                malformed_request(
                    old_key,
                    "an unpinned envelope's fallback answers cannot be located",
                )
            })?;
            encode_batch_rows(&derive_rows(cassette, old_key, &sub_calls, block_tag)?)
        }
    };

    let new_key = request.new_key;
    if cassette.entries.contains_key(&new_key) {
        return Err(Aggregate3MigrationError::CanonicalEntryExists { key: new_key });
    }

    let response = CassetteResponse::Success {
        result: Value::String(hex_string(&payload)),
    };
    let new_digest = entry_digest(&response);
    let old_digest = cassette
        .entries
        .get(old_key)
        .map_or_else(String::new, |entry| entry.digest.clone());

    Ok(Rewrite {
        old_key: old_key.to_string(),
        new_key,
        old_digest,
        new_digest,
        response,
        sub_calls: request.sub_calls,
    })
}

/// The canonical request a legacy envelope states, with no answer attached.
///
/// A re-record answers these from a live node. The corpus case is an entry whose
/// recorded answer is a refusal and whose fallback answers are only partly
/// recorded: it cannot be migrated from evidence, but its canonical REQUEST is
/// exactly stated by the recorded sub-calls.
pub struct CanonicalRequest {
    /// The legacy ledger key.
    pub old_key: String,
    /// The canonical ledger key the same request maps to.
    pub new_key: String,
    /// The multicall target.
    pub target: Address,
    /// The block pin the envelope carried, if any.
    pub block_tag: Option<Value>,
    /// The canonical `aggregate3((address,bool,bytes)[])` calldata.
    pub calldata: Vec<u8>,
    /// The number of sub-calls the envelope carried.
    pub sub_calls: usize,
}

/// Plan the canonical request for every legacy entry in `cassette`, in ledger
/// order, without answering any of them.
///
/// # Errors
///
/// [`Aggregate3MigrationError`] when a legacy request is unreadable or carries an
/// `allowFailure = false` sub-call (the canonical envelope cannot state it
/// without changing the call's semantics).
pub fn canonical_requests(
    cassette: &Cassette,
) -> Result<Vec<CanonicalRequest>, Aggregate3MigrationError> {
    cassette
        .entries
        .keys()
        .filter(|key| key_carries_selector(key, LEGACY_AGGREGATE3_SELECTOR))
        .map(|old_key| plan_request(old_key).map(|(request, _)| request))
        .collect()
}

/// One legacy envelope's canonical form: the request it states plus the
/// sub-calls it carried.
type CanonicalPlan = (CanonicalRequest, Vec<(Address, bool, Vec<u8>)>);

/// The request a legacy ledger key states: target, optional block tag,
/// calldata, and the request field the key named.
type StatedRequest = (Address, Option<Value>, Vec<u8>, &'static str);

/// Decode one legacy envelope into the canonical request it states and the
/// sub-calls it carried.
fn plan_request(old_key: &str) -> Result<CanonicalPlan, Aggregate3MigrationError> {
    let (target, block_tag, calldata, field) = parse_request(old_key)?;
    let sub_calls = decode_legacy_call3(&calldata).map_err(|reason| {
        Aggregate3MigrationError::MalformedRequest {
            key: old_key.to_string(),
            reason,
        }
    })?;
    if sub_calls
        .iter()
        .any(|(_, allow_failure, _)| !*allow_failure)
    {
        return Err(Aggregate3MigrationError::RefusedAllowFailure {
            key: old_key.to_string(),
        });
    }
    let calls: Vec<(Address, Bytes)> = sub_calls
        .iter()
        .map(|(sub_target, _, sub_calldata)| (*sub_target, Bytes::from(sub_calldata.clone())))
        .collect();
    let canonical =
        encode_aggregate3(&calls).map_err(|error| Aggregate3MigrationError::Encode {
            key: old_key.to_string(),
            reason: error.to_string(),
        })?;
    let call = json!({
        field: hex_string(canonical.as_ref()),
        "to": hex_string(target.as_slice()),
    });
    let new_params = match &block_tag {
        Some(tag) => json!([call, tag]),
        None => json!([call]),
    };
    Ok((
        CanonicalRequest {
            old_key: old_key.to_string(),
            new_key: entry_key("eth_call", &new_params),
            target,
            block_tag,
            calldata: canonical.to_vec(),
            sub_calls: sub_calls.len(),
        },
        sub_calls,
    ))
}

/// Assemble the canonical batch answer from the per-sub-call answers recorded at
/// the envelope's own block: a recorded success becomes its result, a recorded
/// error becomes a failed row.
fn derive_rows(
    cassette: &Cassette,
    old_key: &str,
    sub_calls: &[(Address, bool, Vec<u8>)],
    block_tag: &Value,
) -> Result<Vec<(bool, Vec<u8>)>, Aggregate3MigrationError> {
    let mut rows = Vec::with_capacity(sub_calls.len());
    for (sub_target, _, sub_calldata) in sub_calls {
        let derived = sub_call_key(*sub_target, sub_calldata, block_tag);
        let answer_key = match cassette.entries.get(&derived) {
            Some(_) => derived,
            None => find_recorded_sub_call(cassette, *sub_target, sub_calldata, block_tag)
                .ok_or_else(|| Aggregate3MigrationError::MissingSubCallAnswer {
                    key: old_key.to_string(),
                    sub_call: derived.clone(),
                })?,
        };
        let recorded = cassette
            .entries
            .get(&answer_key)
            .map(|entry| entry.response.clone())
            .ok_or_else(|| Aggregate3MigrationError::MissingSubCallAnswer {
                key: old_key.to_string(),
                sub_call: answer_key.clone(),
            })?;
        rows.push(match recorded {
            CassetteResponse::Success { result } => {
                let Value::String(hex) = result else {
                    return Err(Aggregate3MigrationError::NonHexSubCallAnswer {
                        key: old_key.to_string(),
                        sub_call: answer_key.clone(),
                        reason: format!("recorded result is not a JSON string: {result}"),
                    });
                };
                let bytes = decode_hex_data(&hex).ok_or_else(|| {
                    Aggregate3MigrationError::NonHexSubCallAnswer {
                        key: old_key.to_string(),
                        sub_call: answer_key.clone(),
                        reason: format!("recorded result is not 0x-hex: {hex}"),
                    }
                })?;
                (true, bytes)
            }
            CassetteResponse::Failure { .. } => (false, Vec::new()),
        });
    }

    Ok(rows)
}

/// The request fields a recorded `eth_call` can spell its calldata with: alloy's
/// unpinned shape sends `input`, the EIP-1898 hash-pinned shape sends `data`.
const CALLDATA_FIELDS: [&str; 2] = ["input", "data"];

/// The multicall target, optional block pin, calldata and calldata field of a
/// legacy ledger key. An unpinned envelope records only the call object, so the
/// tag is absent rather than invented.
fn parse_request(key: &str) -> Result<StatedRequest, Aggregate3MigrationError> {
    let malformed = || Aggregate3MigrationError::MalformedKey {
        key: key.to_string(),
    };
    let parsed: Value = serde_json::from_str(key).map_err(|_| malformed())?;
    let Value::Array(pair) = parsed else {
        return Err(malformed());
    };
    let [Value::String(method), Value::Array(params)] = pair.as_slice() else {
        return Err(malformed());
    };
    if method != "eth_call" {
        return Err(malformed());
    }
    let (request, block_tag) = match params.as_slice() {
        [Value::Object(request)] => (request, None),
        [Value::Object(request), tag] => (request, Some(tag.clone())),
        _ => return Err(malformed()),
    };
    let field = CALLDATA_FIELDS
        .into_iter()
        .find(|field| request.get(*field).is_some_and(Value::is_string))
        .ok_or_else(malformed)?;
    let (Some(Value::String(input)), Some(Value::String(to))) =
        (request.get(field), request.get("to"))
    else {
        return Err(malformed());
    };
    let calldata =
        decode_hex_data(input).ok_or_else(|| malformed_request(key, "calldata is not 0x-hex"))?;
    let target = decode_hex_data(to)
        .and_then(|bytes| <[u8; 20]>::try_from(bytes.as_slice()).ok())
        .map(Address::from)
        .ok_or_else(|| malformed_request(key, "target is not a 20-byte address"))?;
    Ok((target, block_tag, calldata, field))
}

/// Decode a recorded batch payload as the `(bool,bytes)[]` rows it must be.
fn decode_batch_rows(payload: &[u8]) -> Result<Vec<(bool, Vec<u8>)>, String> {
    let ty: DynSolType = "(bool,bytes)[]"
        .parse()
        .map_err(|error| format!("batch row type parse: {error}"))?;
    let decoded = ty
        .abi_decode(payload)
        .map_err(|error| format!("batch row decode: {error}"))?;
    let DynSolValue::Array(rows) = decoded else {
        return Err("batch payload decoded to a non-array".to_string());
    };
    let mut out = Vec::with_capacity(rows.len());
    for row in rows {
        let DynSolValue::Tuple(fields) = row else {
            return Err("batch payload row is not a tuple".to_string());
        };
        let [DynSolValue::Bool(success), DynSolValue::Bytes(data)] = fields.as_slice() else {
            return Err("batch payload row is not (bool,bytes)".to_string());
        };
        out.push((*success, data.clone()));
    }
    Ok(out)
}

fn malformed_request(key: &str, reason: &str) -> Aggregate3MigrationError {
    Aggregate3MigrationError::MalformedRequest {
        key: key.to_string(),
        reason: reason.to_string(),
    }
}

/// Decode a legacy envelope's `(bool allowFailure, address target, bytes callData)[]`.
fn decode_legacy_call3(calldata: &[u8]) -> Result<Vec<(Address, bool, Vec<u8>)>, String> {
    let (selector, body) = calldata
        .split_first_chunk::<4>()
        .ok_or_else(|| "request is shorter than its selector".to_string())?;
    if selector != &LEGACY_AGGREGATE3_SELECTOR {
        return Err(format!(
            "request carries selector 0x{}, not the legacy aggregate3 0x{}",
            alloy::hex::encode(selector),
            alloy::hex::encode(LEGACY_AGGREGATE3_SELECTOR)
        ));
    }
    let ty: DynSolType = "(bool,address,bytes)[]"
        .parse()
        .map_err(|error| format!("legacy call type parse: {error}"))?;
    let decoded = ty
        .abi_decode(body)
        .map_err(|error| format!("legacy call decode: {error}"))?;
    let DynSolValue::Array(items) = decoded else {
        return Err("legacy call decoded to a non-array".to_string());
    };
    let mut calls = Vec::with_capacity(items.len());
    for item in items {
        let DynSolValue::Tuple(fields) = item else {
            return Err("legacy call item is not a tuple".to_string());
        };
        let [DynSolValue::Bool(allow_failure), DynSolValue::Address(target), DynSolValue::Bytes(data)] =
            fields.as_slice()
        else {
            return Err("legacy call item is not (bool,address,bytes)".to_string());
        };
        calls.push((*target, *allow_failure, data.clone()));
    }
    Ok(calls)
}

/// The ledger key a sub-call's own answer is recorded under.
fn sub_call_key(target: Address, calldata: &[u8], block_tag: &Value) -> String {
    entry_key(
        "eth_call",
        &json!([
            {
                "input": hex_string(calldata),
                "to": hex_string(target.as_slice()),
            },
            block_tag.clone()
        ]),
    )
}

/// Find a recorded sub-call answer that differs from [`sub_call_key`] only in the
/// spelling of its address/data hex (an uppercase or checksummed recording).
fn find_recorded_sub_call(
    cassette: &Cassette,
    target: Address,
    calldata: &[u8],
    block_tag: &Value,
) -> Option<String> {
    let wanted_to = hex_string(target.as_slice());
    let wanted_input = hex_string(calldata);
    for key in cassette.entries.keys() {
        let Ok(parsed) = serde_json::from_str::<Value>(key) else {
            continue;
        };
        let Value::Array(pair) = parsed else { continue };
        let [Value::String(method), Value::Array(params)] = pair.as_slice() else {
            continue;
        };
        if method != "eth_call" {
            continue;
        }
        let [Value::Object(request), tag] = params.as_slice() else {
            continue;
        };
        if tag != block_tag {
            continue;
        }
        let matches_to = matches!(request.get("to"), Some(Value::String(to)) if to.eq_ignore_ascii_case(&wanted_to));
        let matches_input = matches!(request.get("input"), Some(Value::String(input)) if input.eq_ignore_ascii_case(&wanted_input));
        if matches_to && matches_input {
            return Some(key.clone());
        }
    }
    None
}

fn key_carries_selector(key: &str, selector: [u8; 4]) -> bool {
    let Ok(parsed) = serde_json::from_str::<Value>(key) else {
        return false;
    };
    let Value::Array(pair) = parsed else {
        return false;
    };
    let [Value::String(method), Value::Array(params)] = pair.as_slice() else {
        return false;
    };
    if method != "eth_call" {
        return false;
    }
    let Some(Value::Object(request)) = params.first() else {
        return false;
    };
    let Some(Value::String(input)) = CALLDATA_FIELDS
        .into_iter()
        .find_map(|field| request.get(field))
    else {
        return false;
    };
    input
        .to_ascii_lowercase()
        .starts_with(&hex_string(selector.as_slice()))
}

/// Encode assembled `(success, bytes)` rows as the `(bool,bytes)[]` an
/// `aggregate3` call returns.
fn encode_batch_rows(rows: &[(bool, Vec<u8>)]) -> Vec<u8> {
    let values: Vec<DynSolValue> = rows
        .iter()
        .map(|(success, data)| {
            DynSolValue::Tuple(vec![
                DynSolValue::Bool(*success),
                DynSolValue::Bytes(data.clone()),
            ])
        })
        .collect();
    DynSolValue::Array(values).abi_encode()
}

fn hex_string(bytes: &[u8]) -> String {
    format!("0x{}", alloy::hex::encode(bytes))
}

/// Strict `0x`-prefixed calldata decode (`None` for anything else).
///
/// The prefix test is this helper's own contract — recorded calldata always
/// carries it — while the decode goes through the workspace's family reader,
/// which refuses text carrying a second prefix instead of trimming it valid.
fn decode_hex_data(text: &str) -> Option<Vec<u8>> {
    if !(text.starts_with("0x") || text.starts_with("0X")) {
        return None;
    }
    degenbot_core::hex_utils::decode_hex(text).ok()
}

#[cfg(test)]
#[expect(clippy::unwrap_used, clippy::expect_used, clippy::panic)]
mod tests {
    use super::*;
    use crate::cassette::{CassetteProvenance, CassetteSpan, CASSETTE_SCHEMA_V1};
    use alloy::primitives::{address, hex};

    const MULTICALL3: Address = address!("cA11bde05977b3631167028862bE2a173976CA11");
    const TICK_POOL: Address = address!("1cd938df5700d97b393dd9ad3bd5ff2dd7fa8e13");
    const BLOCK: u64 = 26_102_626;

    fn cassette(entries: Vec<(String, CassetteEntry)>) -> Cassette {
        Cassette {
            schema: CASSETTE_SCHEMA_V1.to_string(),
            chain_id: 1,
            provenance: CassetteProvenance {
                source: "reth/v2.7.0-test".to_string(),
                recorded_at: "2026-12-11T00:00:00Z".to_string(),
                span: CassetteSpan {
                    from_block: BLOCK,
                    to_block: BLOCK,
                },
            },
            entries: entries.into_iter().collect(),
        }
    }

    fn success(result: &str) -> CassetteEntry {
        let response = CassetteResponse::Success {
            result: Value::String(result.to_string()),
        };
        CassetteEntry {
            digest: entry_digest(&response),
            response,
        }
    }

    fn failure() -> CassetteEntry {
        let response = CassetteResponse::Failure {
            error: json!({"code": 3, "data": "0x", "message": "execution reverted"}),
        };
        CassetteEntry {
            digest: entry_digest(&response),
            response,
        }
    }

    fn block_tag() -> Value {
        json!(BLOCK.to_string())
    }

    /// Arbitrary sub-call calldata: this module never interprets it.
    fn calldata(tag: u8) -> Vec<u8> {
        vec![0xaa, tag, 0x01, 0x02]
    }

    /// The legacy `aggregate3((bool,address,bytes)[])` calldata for `sub_calls`.
    fn legacy_envelope(sub_calls: &[(Address, Vec<u8>)], allow_failure: &[bool]) -> Vec<u8> {
        let tuples: Vec<DynSolValue> = sub_calls
            .iter()
            .zip(allow_failure)
            .map(|((target, data), allow)| {
                DynSolValue::Tuple(vec![
                    DynSolValue::Bool(*allow),
                    DynSolValue::Address(*target),
                    DynSolValue::Bytes(data.clone()),
                ])
            })
            .collect();
        let params = DynSolValue::Tuple(vec![DynSolValue::Array(tuples)]);
        let mut envelope = LEGACY_AGGREGATE3_SELECTOR.to_vec();
        envelope.extend_from_slice(&params.abi_encode_params());
        envelope
    }

    /// The legacy envelope's ledger key for `sub_calls` at the capture block.
    fn legacy_key(sub_calls: &[(Address, Vec<u8>)], allow_failure: &[bool]) -> String {
        entry_key(
            "eth_call",
            &json!([
                {
                    "input": hex_string(&legacy_envelope(sub_calls, allow_failure)),
                    "to": hex_string(MULTICALL3.as_slice()),
                },
                block_tag()
            ]),
        )
    }

    fn two_calls() -> [(Address, Vec<u8>); 2] {
        [(TICK_POOL, calldata(1)), (TICK_POOL, calldata(2))]
    }

    /// The rewrite: the legacy entry disappears, the canonical one appears under
    /// the key the encoder derives, and its response is the recorded answers.
    #[test]
    fn a_legacy_entry_is_rewritten_into_the_canonical_envelope() {
        let calls = two_calls();
        let legacy = legacy_key(&calls, &[true, true]);
        let first_answer = sub_call_key(calls[0].0, &calls[0].1, &block_tag());
        let second_answer = sub_call_key(calls[1].0, &calls[1].1, &block_tag());
        let mut cassette = cassette(vec![
            (legacy.clone(), failure()),
            (first_answer, success("0x2a")),
            (second_answer, failure()),
        ]);

        let migration = migrate_legacy_aggregate3(&mut cassette).unwrap();

        assert_eq!(migration.entries.len(), 1);
        let row = &migration.entries[0];
        assert_eq!(row.old_key, legacy);
        assert_eq!(row.sub_calls, 2);
        assert!(
            !cassette.entries.contains_key(&legacy),
            "the legacy entry is replaced"
        );

        let canonical = encode_aggregate3(
            &calls
                .iter()
                .map(|(target, data)| (*target, Bytes::from(data.clone())))
                .collect::<Vec<_>>(),
        )
        .unwrap();
        let expected_key = entry_key(
            "eth_call",
            &json!([
                {
                    "input": hex_string(canonical.as_ref()),
                    "to": hex_string(MULTICALL3.as_slice()),
                },
                block_tag()
            ]),
        );
        assert_eq!(row.new_key, expected_key);
        assert!(row.new_key.contains("82ad56cb"), "the canonical selector");

        let entry = cassette.entries.get(&expected_key).unwrap();
        assert_eq!(entry.digest, entry_digest(&entry.response));
        let CassetteResponse::Success { result } = &entry.response else {
            panic!("the canonical answer is a success");
        };
        let Value::String(hex) = result else {
            panic!("the canonical answer is hex data");
        };
        let body = decode_hex_data(hex).unwrap();
        let ty: DynSolType = "(bool,bytes)[]".parse().unwrap();
        let DynSolValue::Array(rows) = ty.abi_decode(&body).unwrap() else {
            panic!("the canonical answer decodes to the result array");
        };
        assert_eq!(rows.len(), 2);
        let DynSolValue::Tuple(first) = &rows[0] else {
            panic!("row 0 is a (bool,bytes) tuple");
        };
        assert!(matches!(first[0], DynSolValue::Bool(true)));
        let DynSolValue::Bytes(data) = &first[1] else {
            panic!("row 0 carries bytes");
        };
        assert_eq!(data.as_slice(), hex!("2a"), "the recorded success payload");
        let DynSolValue::Tuple(second) = &rows[1] else {
            panic!("row 1 is a (bool,bytes) tuple");
        };
        assert!(
            matches!(second[0], DynSolValue::Bool(false)),
            "a recorded error becomes a failed row"
        );
        let DynSolValue::Bytes(empty) = &second[1] else {
            panic!("row 1 carries bytes");
        };
        assert_eq!(
            empty.as_slice(),
            &[0u8; 0] as &[u8],
            "a failed row carries no payload"
        );
    }

    /// Idempotency: the second pass finds no legacy entry and changes nothing.
    /// An unpinned envelope states its canonical request even when it cannot be
    /// migrated: the re-record needs exactly these bytes, and the refusal stays
    /// loud because the fallback answers are absent.
    #[test]
    fn an_unpinned_envelope_states_its_canonical_request_without_an_answer() {
        let calls = two_calls();
        let unpinned = entry_key(
            "eth_call",
            &json!([{
                "data": hex_string(&legacy_envelope(&calls, &[true, true])),
                "to": hex_string(MULTICALL3.as_slice()),
            }]),
        );
        let mut cassette = cassette(vec![(unpinned.clone(), failure())]);

        let requests = canonical_requests(&cassette).expect("the request is stated");
        assert_eq!(requests.len(), 1);
        let request = &requests[0];
        assert_eq!(request.old_key, unpinned);
        assert_eq!(request.target, MULTICALL3);
        assert!(
            request.block_tag.is_none(),
            "an unpinned envelope carries no pin"
        );
        assert_eq!(request.sub_calls, 2);
        assert_eq!(
            request.calldata,
            encode_aggregate3(
                &calls
                    .iter()
                    .map(|(target, data)| (*target, Bytes::from(data.clone())))
                    .collect::<Vec<_>>()
            )
            .unwrap()
            .to_vec()
        );
        assert_eq!(
            request.new_key,
            entry_key(
                "eth_call",
                &json!([{
                    "data": hex_string(&request.calldata),
                    "to": hex_string(MULTICALL3.as_slice()),
                }])
            ),
            "the canonical key keeps the recorded field spelling and pin shape"
        );
        assert!(
            matches!(
                migrate_legacy_aggregate3(&mut cassette).unwrap_err(),
                Aggregate3MigrationError::MalformedRequest { .. }
            ),
            "the migrator still refuses: no fallback answers are recorded"
        );
    }

    #[test]
    fn a_second_pass_is_a_no_op() {
        let calls = two_calls();
        let mut cassette = cassette(vec![
            (legacy_key(&calls, &[true, true]), failure()),
            (
                sub_call_key(calls[0].0, &calls[0].1, &block_tag()),
                success("0x01"),
            ),
            (
                sub_call_key(calls[1].0, &calls[1].1, &block_tag()),
                success("0x02"),
            ),
        ]);
        migrate_legacy_aggregate3(&mut cassette).unwrap();
        let after_first = cassette.clone();

        let second = migrate_legacy_aggregate3(&mut cassette).unwrap();

        assert!(second.is_empty());
        assert_eq!(cassette, after_first);
    }

    /// An un-evidenced sub-call refuses the cassette, which stays byte-identical.
    #[test]
    fn a_missing_sub_call_answer_refuses_the_whole_cassette() {
        let calls = two_calls();
        let mut cassette = cassette(vec![
            (legacy_key(&calls, &[true, true]), failure()),
            (
                sub_call_key(calls[0].0, &calls[0].1, &block_tag()),
                success("0x2a"),
            ),
        ]);
        let before = cassette.clone();

        let error = migrate_legacy_aggregate3(&mut cassette).unwrap_err();

        assert!(
            matches!(error, Aggregate3MigrationError::MissingSubCallAnswer { .. }),
            "got {error:?}"
        );
        assert_eq!(cassette, before, "an unmigratable cassette is untouched");
    }

    /// A recorded non-hex answer refuses the cassette instead of being guessed.
    #[test]
    fn a_non_hex_recorded_answer_is_refused() {
        let calls = two_calls();
        let mut cassette = cassette(vec![
            (legacy_key(&calls, &[true, true]), failure()),
            (
                sub_call_key(calls[0].0, &calls[0].1, &block_tag()),
                success("not-hex"),
            ),
            (
                sub_call_key(calls[1].0, &calls[1].1, &block_tag()),
                success("0x02"),
            ),
        ]);

        let error = migrate_legacy_aggregate3(&mut cassette).unwrap_err();

        assert!(
            matches!(error, Aggregate3MigrationError::NonHexSubCallAnswer { .. }),
            "got {error:?}"
        );
    }

    /// `allowFailure = false` has no derivable batch answer (one revert reverts
    /// the whole envelope), so it is refused rather than flattened.
    #[test]
    fn a_failing_envelope_is_refused() {
        let calls = two_calls();
        let mut cassette = cassette(vec![
            (legacy_key(&calls, &[true, false]), failure()),
            (
                sub_call_key(calls[0].0, &calls[0].1, &block_tag()),
                success("0x2a"),
            ),
        ]);

        let error = migrate_legacy_aggregate3(&mut cassette).unwrap_err();

        assert!(
            matches!(error, Aggregate3MigrationError::RefusedAllowFailure { .. }),
            "got {error:?}"
        );
    }

    /// A cassette that already holds the canonical key is refused: recorded
    /// evidence is never overwritten.
    #[test]
    fn an_existing_canonical_entry_is_refused() {
        let calls = two_calls();
        let canonical = encode_aggregate3(
            &calls
                .iter()
                .map(|(target, data)| (*target, Bytes::from(data.clone())))
                .collect::<Vec<_>>(),
        )
        .unwrap();
        let canonical_key = entry_key(
            "eth_call",
            &json!([
                {
                    "input": hex_string(canonical.as_ref()),
                    "to": hex_string(MULTICALL3.as_slice()),
                },
                block_tag()
            ]),
        );
        let mut cassette = cassette(vec![
            (legacy_key(&calls, &[true, true]), failure()),
            (
                sub_call_key(calls[0].0, &calls[0].1, &block_tag()),
                success("0x01"),
            ),
            (
                sub_call_key(calls[1].0, &calls[1].1, &block_tag()),
                success("0x02"),
            ),
            (canonical_key, success("0x2a")),
        ]);

        let error = migrate_legacy_aggregate3(&mut cassette).unwrap_err();

        assert!(
            matches!(error, Aggregate3MigrationError::CanonicalEntryExists { .. }),
            "got {error:?}"
        );
    }

    /// A recorded SUCCESS payload is carried verbatim: the row shape does not
    /// depend on the argument order, so the fixture's own answer is the
    /// canonical answer.
    #[test]
    fn a_success_payload_is_carried_verbatim() {
        let calls = two_calls();
        let recorded_rows = encode_batch_rows(&[(true, vec![0x2a]), (false, Vec::new())]);
        let recorded = hex_string(&recorded_rows);
        let mut cassette = cassette(vec![(
            legacy_key(&calls, &[true, true]),
            success(&recorded),
        )]);

        let migration = migrate_legacy_aggregate3(&mut cassette).unwrap();

        assert_eq!(migration.entries.len(), 1);
        let entry = cassette.entries.get(&migration.entries[0].new_key).unwrap();
        let CassetteResponse::Success { result } = &entry.response else {
            panic!("the canonical answer is a success");
        };
        assert_eq!(
            result,
            &Value::String(recorded),
            "the recorded batch answer is carried byte-for-byte"
        );
    }

    /// A recorded success payload that does not account for this call list is
    /// refused: it cannot be the batch answer.
    #[test]
    fn a_success_payload_with_the_wrong_row_count_is_refused() {
        let calls = two_calls();
        let one_row = encode_batch_rows(&[(true, vec![0x2a])]);
        let mut cassette = cassette(vec![(
            legacy_key(&calls, &[true, true]),
            success(&hex_string(&one_row)),
        )]);

        let error = migrate_legacy_aggregate3(&mut cassette).unwrap_err();

        assert!(
            matches!(
                error,
                Aggregate3MigrationError::UnusableCarriedPayload { .. }
            ),
            "got {error:?}"
        );
    }

    /// The retired-defect tripwire: NO committed cassette may carry a legacy
    /// envelope. This is what keeps this module alive (ADR-087 retirement: the
    /// module retires together with its corpus consumers once the fixtures no
    /// longer exist).
    #[cfg(feature = "cassette-artifacts")]
    #[test]
    fn no_committed_cassette_carries_a_legacy_aggregate3_envelope() {
        use crate::cassette::read_artifact;

        fn collect(dir: &std::path::Path, files: &mut Vec<std::path::PathBuf>) {
            for entry in std::fs::read_dir(dir)
                .unwrap_or_else(|e| panic!("cassette corpus missing at {}: {e}", dir.display()))
            {
                let path = entry.unwrap().path();
                if path.is_dir() {
                    collect(&path, files);
                } else if path.extension().is_some_and(|ext| ext == "zst") {
                    files.push(path);
                }
            }
        }
        let dir = std::path::Path::new(env!("CARGO_MANIFEST_DIR"))
            .join("../../../../tests/fixtures/cassettes");
        let mut files = Vec::new();
        collect(&dir, &mut files);
        assert!(!files.is_empty(), "the committed corpus is present");

        // No exception list: the corpus carries no legacy envelope at all, and a
        // refused one is as red as a migratable one. The two corpus drivers are
        // the only way one may leave it — `migrate_aggregate3_cassettes` for an
        // evidence-backed rewrite, `record_refused_aggregate3` for a live capture
        // at the envelope's own block.
        let mut legacy = Vec::new();
        for path in files {
            let bytes = read_artifact(&path).unwrap();
            let mut cassette = Cassette::from_json_bytes(&bytes).unwrap();
            let migration = migrate_legacy_aggregate3(&mut cassette)
                .unwrap_or_else(|error| panic!("{}: {error}", path.display()));
            if !migration.is_empty() {
                legacy.push(format!("{}: {}", path.display(), migration.entries.len()));
            }
        }
        assert!(
            legacy.is_empty(),
            "committed cassettes still carry a pre-canonical aggregate3 envelope: {legacy:?}"
        );
    }
}
