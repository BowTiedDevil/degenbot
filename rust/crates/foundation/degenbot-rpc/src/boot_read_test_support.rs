//! Scripted `ContractRead` transports and ABI word builders for the
//! bootstrap-read tests.
//!
//! Both bootstrap reads ([`crate::v2_state`], [`crate::tick_map_bootstrap`]) fan
//! out through Multicall3, so a double that answered one `eth_call` at a time
//! would never exercise the path under test. This one decodes each
//! `aggregate3` envelope it receives and answers it from a per-sub-call table,
//! and it records every call it served — the batch count a test asserts is the
//! number of round trips the read actually spent.
//!
//! An unscripted call is an error, never a zero: a test that forgot a call site
//! fails loudly instead of passing on invented chain state. Answers are keyed by
//! the whole `(target, calldata)` pair, including the full slot list of an
//! `extsload`, so a read that regroups calls or changes its slot count cannot be
//! served by an answer scripted for a different shape — the lookup misses and
//! the test fails. A per-slot fallback would answer any superset or subset of
//! the scripted slots and hide exactly that regression.

use std::collections::HashMap;
use std::future::{ready, Future};
use std::sync::Mutex;

use alloy::dyn_abi::{DynSolType, DynSolValue};
use alloy::primitives::{Address, Bytes, U256};
use degenbot_core::errors::{ProviderError, ProviderResult};

use crate::abi::ContractRead;
use crate::multicall3::{AGGREGATE3_SELECTOR, MULTICALL3_ADDRESS};

/// One scripted answer for a `(target, calldata)` pair.
#[derive(Debug, Clone)]
pub(crate) enum Answer {
    /// The call returns these bytes.
    Return(Vec<u8>),
    /// The call reverts: an `allowFailure` item inside a batch, an
    /// `ExecutionReverted` error when the call is served on its own.
    Revert,
}

/// A transport that answers scripted calls and records every `eth_call` it
/// served.
#[derive(Debug)]
pub(crate) struct ScriptedBootTransport {
    answers: HashMap<(Address, Bytes), Answer>,
    calls: Mutex<Vec<(Address, Bytes)>>,
    fault: Option<ProviderError>,
}

impl ScriptedBootTransport {
    /// An empty transport: every call is an unscripted-answer error until it is
    /// scripted.
    #[must_use]
    pub(crate) fn new() -> Self {
        Self {
            answers: HashMap::new(),
            calls: Mutex::new(Vec::new()),
            fault: None,
        }
    }

    /// Script `to`'s `data` call to return `answer`.
    #[must_use]
    pub(crate) fn answer(mut self, to: Address, data: Bytes, answer: impl Into<Vec<u8>>) -> Self {
        self.answers
            .insert((to, data), Answer::Return(answer.into()));
        self
    }

    /// Script `to`'s `data` call to revert.
    #[must_use]
    pub(crate) fn revert(mut self, to: Address, data: Bytes) -> Self {
        self.answers.insert((to, data), Answer::Revert);
        self
    }

    /// Make every call fail with `fault` — a node that stopped answering.
    #[must_use]
    pub(crate) fn fault(mut self, fault: ProviderError) -> Self {
        self.fault = Some(fault);
        self
    }

    /// Every `eth_call` served, in order.
    #[must_use]
    pub(crate) fn calls(&self) -> Vec<(Address, Bytes)> {
        match self.calls.lock() {
            Ok(calls) => calls.clone(),
            Err(poisoned) => poisoned.into_inner().clone(),
        }
    }

    /// The `aggregate3` round trips the read spent.
    #[must_use]
    pub(crate) fn batch_calls(&self) -> usize {
        self.calls()
            .iter()
            .filter(|(to, _)| *to == MULTICALL3_ADDRESS)
            .count()
    }

    /// The calls addressed to `to` (a sub-call served sequentially, or the
    /// batch envelope).
    #[must_use]
    pub(crate) fn calls_to(&self, to: Address) -> usize {
        self.calls()
            .iter()
            .filter(|(target, _)| *target == to)
            .count()
    }

    fn record(&self, to: Address, data: &Bytes) {
        match self.calls.lock() {
            Ok(mut calls) => calls.push((to, data.clone())),
            Err(poisoned) => poisoned.into_inner().push((to, data.clone())),
        }
    }

    fn lookup(&self, to: Address, data: &Bytes) -> Option<Answer> {
        self.answers.get(&(to, data.clone())).cloned()
    }

    /// Answer one batch envelope. A stock Multicall3 serves ONLY the canonical
    /// `aggregate3`; any other selector reaching the batch address is a wire
    /// regression this double must refuse — never a lookup miss, which would let
    /// a test pass through the per-sub-call fallback instead of the batch path.
    fn answer_envelope(&self, data: &Bytes) -> ProviderResult<Bytes> {
        match data.as_ref().split_first_chunk::<4>() {
            Some((selector, _)) if selector == &AGGREGATE3_SELECTOR => self.answer_batch(data),
            Some((selector, _)) => Err(ProviderError::DecodingError {
                message: format!(
                    "batch envelope carries selector 0x{} instead of the canonical aggregate3 0x{}",
                    alloy::hex::encode(selector),
                    alloy::hex::encode(AGGREGATE3_SELECTOR)
                ),
            }),
            None => Err(ProviderError::DecodingError {
                message: "batch envelope is shorter than a selector".into(),
            }),
        }
    }

    fn answer_batch(&self, data: &[u8]) -> ProviderResult<Bytes> {
        let calls = decode_aggregate3_calls(data)?;
        let mut rows = Vec::with_capacity(calls.len());
        for (target, call_data) in calls {
            let row = match self.lookup(target, &call_data) {
                Some(Answer::Return(bytes)) => (true, bytes.clone()),
                Some(Answer::Revert) => (false, Vec::new()),
                None => return Err(unscripted(target, &call_data)),
            };
            rows.push(row);
        }
        Ok(Bytes::from(encode_aggregate3_returns(&rows)))
    }
}

impl Default for ScriptedBootTransport {
    fn default() -> Self {
        Self::new()
    }
}

impl ContractRead for ScriptedBootTransport {
    fn call(
        &self,
        to: Address,
        data: Bytes,
        _block: Option<u64>,
    ) -> impl Future<Output = ProviderResult<Bytes>> + Send {
        self.record(to, &data);
        let answer = if let Some(fault) = &self.fault {
            Err(fault.clone())
        } else if to == MULTICALL3_ADDRESS {
            self.answer_envelope(&data)
        } else {
            match self.lookup(to, &data) {
                Some(Answer::Return(bytes)) => Ok(Bytes::from(bytes.clone())),
                Some(Answer::Revert) => Err(revert()),
                None => Err(unscripted(to, &data)),
            }
        };
        ready(answer)
    }
}

/// One `aggregate3` calldata's `(target, calldata)` items, in batch order —
/// decoded in the canonical `(address,bool,bytes)` Call3 order.
fn decode_aggregate3_calls(data: &[u8]) -> ProviderResult<Vec<(Address, Bytes)>> {
    let ty: DynSolType =
        "(address,bool,bytes)[]"
            .parse()
            .map_err(|e| ProviderError::DecodingError {
                message: format!("aggregate3 calldata type parse: {e}"),
            })?;
    let payload = data.get(4..).ok_or_else(|| ProviderError::DecodingError {
        message: "aggregate3 calldata is shorter than its selector".into(),
    })?;
    let decoded = ty
        .abi_decode(payload)
        .map_err(|e| ProviderError::DecodingError {
            message: format!("aggregate3 calldata decode: {e}"),
        })?;
    let DynSolValue::Array(items) = decoded else {
        return Err(ProviderError::DecodingError {
            message: "aggregate3 calldata did not carry a call array".into(),
        });
    };
    let mut calls = Vec::with_capacity(items.len());
    for item in items {
        let DynSolValue::Tuple(fields) = item else {
            return Err(ProviderError::DecodingError {
                message: "aggregate3 calldata item was not a tuple".into(),
            });
        };
        let [DynSolValue::Address(target), _, DynSolValue::Bytes(call_data)] = fields.as_slice()
        else {
            return Err(ProviderError::DecodingError {
                message: "aggregate3 calldata item was not (address,bool,bytes)".into(),
            });
        };
        calls.push((*target, Bytes::from(call_data.clone())));
    }
    Ok(calls)
}

/// The `(bool,bytes)[]` envelope an `aggregate3` call answers with.
fn encode_aggregate3_returns(rows: &[(bool, Vec<u8>)]) -> Vec<u8> {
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

fn unscripted(to: Address, data: &Bytes) -> ProviderError {
    ProviderError::ConnectionFailed {
        message: format!(
            "no scripted answer for {to} with calldata 0x{}",
            alloy::hex::encode(data)
        ),
    }
}

fn revert() -> ProviderError {
    ProviderError::ExecutionReverted {
        code: -32000,
        message: "execution reverted".into(),
    }
}

/// One right-aligned 32-byte word for a `uint256`-shaped answer.
#[must_use]
pub(crate) fn word_u256(value: U256) -> Vec<u8> {
    value.to_be_bytes::<32>().to_vec()
}

/// One right-aligned 32-byte word for a `uint112`/`uint128`-shaped answer.
#[must_use]
pub(crate) fn word_uint(value: u128) -> Vec<u8> {
    let mut word = vec![0u8; 32];
    word[16..].copy_from_slice(&value.to_be_bytes());
    word
}

/// One sign-extended 32-byte word for an `int128`-shaped answer.
#[must_use]
pub(crate) fn word_int(value: i128) -> Vec<u8> {
    let mut word = if value < 0 {
        vec![0xffu8; 32]
    } else {
        vec![0u8; 32]
    };
    word[16..].copy_from_slice(&value.to_be_bytes());
    word
}

/// One left-zero-padded 32-byte word for an `address`-shaped answer.
#[must_use]
pub(crate) fn word_address(value: Address) -> Vec<u8> {
    let mut word = vec![0u8; 32];
    word[12..].copy_from_slice(value.as_slice());
    word
}

/// One 32-byte word for a `bool`-shaped answer.
#[must_use]
pub(crate) fn word_bool(value: bool) -> Vec<u8> {
    word_uint(u128::from(value))
}
