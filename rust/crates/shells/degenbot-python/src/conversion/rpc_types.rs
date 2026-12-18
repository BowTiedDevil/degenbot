//! Python object converters for Ethereum RPC types.
//!
//! Converts Alloy RPC response types (blocks, transactions, logs) and JSON-RPC
//! responses into Python dicts with per-field decode kinds (plain `bytes`,
//! checksummed addresses, integers).
//!
//! # GIL Requirement
//!
//! All public functions in this module require the GIL because they create Python
//! objects. This is inherently necessary — Python objects cannot be constructed
//! without holding the GIL. The actual RPC I/O that precedes these calls already
//! releases the GIL (via `py.detach()` in the provider layer).
//!
//! For large blocks with many transactions, these converters hold the GIL for
//! the duration of Python object construction — a known and accepted cost.
//! Lazy field-by-field access via `__getattr__` would trade that bounded hold
//! for per-field crossing on every read; the eager pass is the module's contract.

use alloy::consensus::Header as ConsensusHeader;
#[cfg(feature = "rpc")]
use alloy::consensus::{
    Eip658Value, TxEip1559, TxEip2930, TxEip4844, TxEip4844Variant, TxEip7702, TxEnvelope, TxLegacy,
};
#[cfg(feature = "rpc")]
use alloy::eips::eip4895::Withdrawal;
#[cfg(feature = "rpc")]
use alloy::network::primitives::BlockTransactions;
#[cfg(feature = "rpc")]
use alloy::primitives::TxKind;
use alloy::primitives::{Address, B256, U256};
#[cfg(feature = "rpc")]
use alloy::rpc::types::eth::{Transaction, TransactionReceipt};
use alloy::rpc::types::Log;
use pyo3::prelude::*;
use pyo3::types::{PyDict, PyList};

use crate::address_utils::address_to_checksum_string;
use crate::conversion::cache::to_py_bytes;
use crate::hex_utils::decode_hex;
#[cfg(feature = "rpc")]
use crate::provider::EthBlock;
use alloy::rpc::types::eth::Header as RpcHeader;

/// How one JSON-RPC response field decodes into Python.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum FieldKind {
    /// `0x`-hex byte string → plain `bytes`.
    HexBytes,
    /// 20-byte `0x` address → EIP-55 checksummed `str`.
    Address,
    /// JSON-RPC `QUANTITY` (`0x`-hex, leading zeros dropped) → `int`.
    Numeric,
    /// JSON-RPC `QUANTITY` `0x0`/`0x1` → `bool`.
    Bool,
}

/// One RPC method's response shape: its wire field names and the decode each
/// needs, plus the nested shapes objects/object-arrays carry.
///
/// Keys are the JSON-RPC wire spellings (`camelCase`), never Rust-side snake
/// spellings. The decode is declared per shape, never as one name table shared
/// by every depth: a block header's `nonce` is 8 bytes while a transaction's
/// `nonce` is a quantity, and a field a shape does not declare crosses as the
/// JSON's natural Python type (never a guessed conversion, never an error).
#[derive(Clone, Copy, Debug)]
pub struct FieldSchema {
    fields: &'static [(&'static str, FieldKind)],
    nested: &'static [(&'static str, FieldSchema)],
}

#[derive(Clone, Copy, Debug, Default)]
struct FieldRule {
    kind: Option<FieldKind>,
    nested: Option<FieldSchema>,
}

const NO_NESTED: &[(&str, FieldSchema)] = &[];

/// The transaction object's fields (`eth_getTransactionByHash` and its
/// block-indexed siblings, and a pending-transaction subscription).
const TRANSACTION_FIELDS: &[(&str, FieldKind)] = &[
    ("hash", FieldKind::HexBytes),
    ("blockHash", FieldKind::HexBytes),
    ("input", FieldKind::HexBytes),
    ("nonce", FieldKind::Numeric),
    ("r", FieldKind::HexBytes),
    ("s", FieldKind::HexBytes),
    ("blobVersionedHashes", FieldKind::HexBytes),
    ("from", FieldKind::Address),
    ("to", FieldKind::Address),
    ("blockNumber", FieldKind::Numeric),
    ("transactionIndex", FieldKind::Numeric),
    ("chainId", FieldKind::Numeric),
    ("gas", FieldKind::Numeric),
    ("gasPrice", FieldKind::Numeric),
    ("maxFeePerGas", FieldKind::Numeric),
    ("maxPriorityFeePerGas", FieldKind::Numeric),
    ("maxFeePerBlobGas", FieldKind::Numeric),
    ("value", FieldKind::Numeric),
    ("type", FieldKind::Numeric),
    ("v", FieldKind::Numeric),
    ("yParity", FieldKind::Bool),
    ("blockTimestamp", FieldKind::Numeric),
];

const TRANSACTION_NESTED: &[(&str, FieldSchema)] = &[
    ("accessList", ACCESS_LIST_ENTRY),
    ("authorizationList", AUTHORIZATION_ENTRY),
];

/// One EIP-2930 access-list row.
const ACCESS_LIST_ENTRY: FieldSchema = FieldSchema {
    fields: &[
        ("address", FieldKind::Address),
        ("storageKeys", FieldKind::HexBytes),
    ],
    nested: NO_NESTED,
};

/// One EIP-7702 authorization row.
const AUTHORIZATION_ENTRY: FieldSchema = FieldSchema {
    fields: &[
        ("chainId", FieldKind::Numeric),
        ("address", FieldKind::Address),
        ("nonce", FieldKind::Numeric),
        ("yParity", FieldKind::Bool),
        ("r", FieldKind::HexBytes),
        ("s", FieldKind::HexBytes),
    ],
    nested: NO_NESTED,
};

/// A log row (`eth_getLogs` rows, receipt logs, and simulation logs).
const LOG_FIELDS: &[(&str, FieldKind)] = &[
    ("address", FieldKind::Address),
    ("topics", FieldKind::HexBytes),
    ("data", FieldKind::HexBytes),
    ("blockNumber", FieldKind::Numeric),
    ("blockHash", FieldKind::HexBytes),
    ("transactionHash", FieldKind::HexBytes),
    ("transactionIndex", FieldKind::Numeric),
    ("logIndex", FieldKind::Numeric),
    ("removed", FieldKind::Bool),
];

const LOG_SCHEMA: FieldSchema = FieldSchema {
    fields: LOG_FIELDS,
    nested: NO_NESTED,
};

/// The transaction receipt's fields; the log rows it carries use `LOG_SCHEMA`.
const RECEIPT_FIELDS: &[(&str, FieldKind)] = &[
    ("transactionHash", FieldKind::HexBytes),
    ("blockHash", FieldKind::HexBytes),
    ("contractAddress", FieldKind::Address),
    ("logsBloom", FieldKind::HexBytes),
    ("from", FieldKind::Address),
    ("to", FieldKind::Address),
    ("blockNumber", FieldKind::Numeric),
    ("transactionIndex", FieldKind::Numeric),
    ("status", FieldKind::Numeric),
    ("cumulativeGasUsed", FieldKind::Numeric),
    ("effectiveGasPrice", FieldKind::Numeric),
    ("gasUsed", FieldKind::Numeric),
    ("type", FieldKind::Numeric),
    ("blobGasUsed", FieldKind::Numeric),
    ("blobGasPrice", FieldKind::Numeric),
];

const RECEIPT_NESTED: &[(&str, FieldSchema)] = &[("logs", LOG_SCHEMA)];

/// A block's header fields; nested transactions and withdrawals carry their
/// own shapes (`eth_getBlockBy*`).
const BLOCK_FIELDS: &[(&str, FieldKind)] = &[
    ("hash", FieldKind::HexBytes),
    ("parentHash", FieldKind::HexBytes),
    ("transactionsRoot", FieldKind::HexBytes),
    ("receiptsRoot", FieldKind::HexBytes),
    ("stateRoot", FieldKind::HexBytes),
    ("logsBloom", FieldKind::HexBytes),
    ("mixHash", FieldKind::HexBytes),
    ("sha3Uncles", FieldKind::HexBytes),
    ("extraData", FieldKind::HexBytes),
    ("withdrawalsRoot", FieldKind::HexBytes),
    ("miner", FieldKind::Address),
    ("number", FieldKind::Numeric),
    ("timestamp", FieldKind::Numeric),
    ("gasUsed", FieldKind::Numeric),
    ("gasLimit", FieldKind::Numeric),
    ("baseFeePerGas", FieldKind::Numeric),
    ("blobGasUsed", FieldKind::Numeric),
    ("excessBlobGas", FieldKind::Numeric),
    ("difficulty", FieldKind::Numeric),
    ("totalDifficulty", FieldKind::Numeric),
    ("size", FieldKind::Numeric),
    ("parentBeaconBlockRoot", FieldKind::HexBytes),
    ("requestsHash", FieldKind::HexBytes),
    ("nonce", FieldKind::HexBytes),
    ("uncles", FieldKind::HexBytes),
    ("transactions", FieldKind::HexBytes),
];

const WITHDRAWAL_FIELDS: &[(&str, FieldKind)] = &[
    ("index", FieldKind::Numeric),
    ("validatorIndex", FieldKind::Numeric),
    ("address", FieldKind::Address),
    ("amount", FieldKind::Numeric),
];

const WITHDRAWAL_SCHEMA: FieldSchema = FieldSchema {
    fields: WITHDRAWAL_FIELDS,
    nested: NO_NESTED,
};

const BLOCK_NESTED: &[(&str, FieldSchema)] = &[
    (
        "transactions",
        FieldSchema {
            fields: TRANSACTION_FIELDS,
            nested: TRANSACTION_NESTED,
        },
    ),
    ("withdrawals", WITHDRAWAL_SCHEMA),
];

/// A bundle/simulation call result's fields (`eth_callMany`,
/// `eth_simulateV1`), including the log rows each call carries.
const SIMULATION_FIELDS: &[(&str, FieldKind)] = &[
    ("status", FieldKind::Numeric),
    ("gasUsed", FieldKind::Numeric),
    ("returnData", FieldKind::HexBytes),
    ("topics", FieldKind::HexBytes),
    ("data", FieldKind::HexBytes),
    ("address", FieldKind::Address),
];

const SIMULATION_CALL_SCHEMA: FieldSchema = FieldSchema {
    fields: SIMULATION_FIELDS,
    nested: &[("logs", LOG_SCHEMA)],
};

const SIMULATION_NESTED: &[(&str, FieldSchema)] =
    &[("calls", SIMULATION_CALL_SCHEMA), ("logs", LOG_SCHEMA)];

impl FieldSchema {
    /// A method this seam does not model: no field is declared, so every value
    /// crosses as the JSON's natural Python type.
    pub const RAW: Self = Self {
        fields: &[],
        nested: NO_NESTED,
    };

    /// A transaction object.
    pub const TRANSACTION: Self = Self {
        fields: TRANSACTION_FIELDS,
        nested: TRANSACTION_NESTED,
    };

    /// A transaction receipt (log rows included).
    pub const RECEIPT: Self = Self {
        fields: RECEIPT_FIELDS,
        nested: RECEIPT_NESTED,
    };

    /// A block (nested transactions and withdrawals included).
    pub const BLOCK: Self = Self {
        fields: BLOCK_FIELDS,
        nested: BLOCK_NESTED,
    };

    /// A bundle/simulation call result.
    pub const SIMULATION: Self = Self {
        fields: SIMULATION_FIELDS,
        nested: SIMULATION_NESTED,
    };

    /// The declared shape of `method`'s response.
    ///
    /// The typed getters pass their own constant; the raw `make_request`
    /// surface resolves the method name here so a caller of a modelled method
    /// gets the same decode the typed getter would, and a caller of anything
    /// else gets [`Self::RAW`].
    #[must_use]
    pub fn for_method(method: &str) -> Self {
        match method {
            "eth_getTransactionByHash"
            | "eth_getTransactionByBlockHashAndIndex"
            | "eth_getTransactionByBlockNumberAndIndex" => Self::TRANSACTION,
            "eth_getTransactionReceipt" | "eth_getBlockReceipts" => Self::RECEIPT,
            "eth_getBlockByHash" | "eth_getBlockByNumber" => Self::BLOCK,
            "eth_callMany" | "eth_simulateV1" => Self::SIMULATION,
            _ => Self::RAW,
        }
    }

    /// The declared decode for `field`, or `None` when this shape says nothing
    /// about it.
    fn kind(&self, field: &str) -> Option<FieldKind> {
        self.fields
            .iter()
            .find(|(name, _)| *name == field)
            .map(|(_, kind)| *kind)
    }

    /// The nested shape for `field`, or `None` when the field is scalar (or
    /// undeclared).
    fn nested(&self, field: &str) -> Option<Self> {
        self.nested
            .iter()
            .find(|(name, _)| *name == field)
            .map(|(_, schema)| *schema)
    }

    fn rule(&self, field: &str) -> FieldRule {
        FieldRule {
            kind: self.kind(field),
            nested: self.nested(field),
        }
    }
}

fn is_hex_string(s: &str) -> bool {
    s.len() >= 2 && s.starts_with("0x") && s[2..].chars().all(|c| c.is_ascii_hexdigit())
}

fn hex_to_hexbytes<'py>(py: Python<'py>, hex_str: &str) -> PyResult<Bound<'py, PyAny>> {
    let bytes = decode_hex(hex_str)
        .map_err(|e| pyo3::exceptions::PyValueError::new_err(format!("Invalid hex string: {e}")))?;
    to_py_bytes(py, &bytes)
}

/// Convert a hex string to a checksummed address string.
fn hex_to_checksum_address(hex_str: &str) -> PyResult<String> {
    let bytes = decode_hex(hex_str).map_err(|msg| {
        pyo3::exceptions::PyValueError::new_err(format!("Invalid hex string: {msg}"))
    })?;
    if bytes.len() != 20 {
        return Err(pyo3::exceptions::PyValueError::new_err(format!(
            "Address must be exactly 20 bytes, got {} bytes",
            bytes.len()
        )));
    }
    let address = Address::from_slice(&bytes);
    Ok(address_to_checksum_string(&address))
}

/// Convert a single Alloy `Log` to a Python dict.
///
/// Reads raw bytes directly from the Alloy types — no hex decode round-trip.
#[expect(clippy::missing_errors_doc)]
pub fn log_to_py_dict<'py>(py: Python<'py>, log: &Log) -> PyResult<Bound<'py, PyDict>> {
    let dict = PyDict::new(py);

    let address = log.address();
    dict.set_item("address", address_to_checksum_string(&address))?;

    let topics_list = PyList::empty(py);
    for topic in log.topics() {
        let topic_hb = to_py_bytes(py, topic.as_ref())?;
        topics_list.append(topic_hb)?;
    }
    dict.set_item("topics", topics_list)?;

    let data = &log.data().data;
    let data_hb = to_py_bytes(py, data)?;
    dict.set_item("data", data_hb)?;

    dict.set_item("blockNumber", log.block_number)?;

    if let Some(block_hash) = log.block_hash {
        let block_hash_hb = to_py_bytes(py, block_hash.as_ref())?;
        dict.set_item("blockHash", block_hash_hb)?;
    } else {
        dict.set_item("blockHash", py.None())?;
    }

    if let Some(tx_hash) = log.transaction_hash {
        let tx_hash_hb = to_py_bytes(py, tx_hash.as_ref())?;
        dict.set_item("transactionHash", tx_hash_hb)?;
    } else {
        dict.set_item("transactionHash", py.None())?;
    }

    dict.set_item("transactionIndex", log.transaction_index)?;

    dict.set_item("logIndex", log.log_index)?;

    // Geth compatibility: whether the reorg removed this log
    dict.set_item("removed", log.removed)?;

    Ok(dict)
}

/// Convert a `serde_json::Value` to a Python object, decoding the fields
/// `schema` declares.
///
/// Single-pass conversion that builds Python objects directly from JSON. The
/// field kinds and nested shapes come from the caller's [`FieldSchema`] — the
/// response shape of the method this value came from — so one method's field
/// name is never decoded by another method's rule.
///
/// - `null` → `None`
/// - `bool` → `bool`
/// - `number` → `int` or `float`
/// - `string` → `str`, or plain `bytes`/checksummed address/`int`/`bool`
///   where the schema declares that field kind and the value is a hex string
/// - `array` → `list` (elements inherit the field's rule, so a declared
///   list of hashes decodes element-wise and a list of objects uses the nested
///   shape)
/// - `object` → `dict` (keys are looked up in the current object's shape)
///
/// # Errors
///
/// Returns `PyValueError` if hex string conversion fails for a declared field.
pub fn json_to_py_with_hexbytes(
    py: Python<'_>,
    value: serde_json::Value,
    schema: FieldSchema,
) -> PyResult<Bound<'_, PyAny>> {
    json_to_py_inner(
        py,
        value,
        FieldRule {
            kind: None,
            nested: Some(schema),
        },
    )
}

fn json_to_py_inner<'py>(
    py: Python<'py>,
    value: serde_json::Value,
    rule: FieldRule,
) -> PyResult<Bound<'py, PyAny>> {
    match value {
        serde_json::Value::Null => Ok(py.None().into_bound(py)),
        serde_json::Value::Bool(b) => {
            let py_bool = b.into_pyobject(py)?;
            Ok(Bound::clone(&py_bool).into_any())
        }
        serde_json::Value::Number(n) => {
            if let Some(i) = n.as_i64() {
                Ok(i.into_pyobject(py)?.into_any())
            } else if let Some(u) = n.as_u64() {
                Ok(u.into_pyobject(py)?.into_any())
            } else if let Some(f) = n.as_f64() {
                Ok(f.into_pyobject(py)?.into_any())
            } else {
                Ok(py.None().into_bound(py))
            }
        }
        serde_json::Value::String(s) => {
            if is_hex_string(&s) {
                match rule.kind {
                    Some(FieldKind::Address) => {
                        let checksummed = hex_to_checksum_address(&s)?;
                        return Ok(checksummed.into_pyobject(py)?.into_any());
                    }
                    Some(FieldKind::HexBytes) => {
                        return hex_to_hexbytes(py, &s).map(Bound::into_any);
                    }
                    Some(FieldKind::Numeric) => {
                        // Use the odd-length-tolerant decode_hex (JSON-RPC
                        // QUANTITY values routinely drop leading zeros,
                        // producing single-digit hex like "0x1"/"0x0" for e.g.
                        // eth_simulateV1 call `status`).
                        let bytes = decode_hex(&s).map_err(|e| {
                            pyo3::exceptions::PyValueError::new_err(format!(
                                "Invalid hex number: {e}"
                            ))
                        })?;
                        if bytes.len() <= 32 {
                            let mut arr = [0u8; 32];
                            arr[32 - bytes.len()..].copy_from_slice(&bytes);
                            let u256 = U256::from_be_bytes(arr);
                            return crate::conversion::alloy::u256_to_py(py, &u256);
                        }
                        return crate::conversion::cache::bytes_to_int(py, &bytes)
                            .map(Bound::into_any);
                    }
                    Some(FieldKind::Bool) => {
                        let bytes = decode_hex(&s).map_err(|e| {
                            pyo3::exceptions::PyValueError::new_err(format!(
                                "Invalid hex boolean: {e}"
                            ))
                        })?;
                        let value = bytes.iter().any(|byte| *byte != 0);
                        let py_bool = value.into_pyobject(py)?;
                        return Ok(Bound::clone(&py_bool).into_any());
                    }
                    None => {}
                }
            }
            Ok(s.into_pyobject(py)?.into_any())
        }
        serde_json::Value::Array(arr) => {
            let py_list = PyList::empty(py);
            for item in arr {
                py_list.append(json_to_py_inner(py, item, rule)?)?;
            }
            Ok(py_list.into_any())
        }
        serde_json::Value::Object(map) => {
            let py_dict = PyDict::new(py);
            if let Some(schema) = rule.nested {
                for (key, val) in map {
                    py_dict.set_item(&key, json_to_py_inner(py, val, schema.rule(&key))?)?;
                }
            } else {
                for (key, val) in map {
                    py_dict.set_item(&key, json_to_py_inner(py, val, FieldRule::default())?)?;
                }
            }
            Ok(py_dict.into_any())
        }
    }
}

fn set_opt_u64(dict: &Bound<'_, PyDict>, key: &str, val: Option<u64>) -> PyResult<()> {
    val.map_or_else(
        || dict.set_item(key, dict.py().None()),
        |v| dict.set_item(key, v),
    )
}

#[cfg(feature = "rpc")]
fn set_opt_u128(dict: &Bound<'_, PyDict>, key: &str, val: Option<u128>) -> PyResult<()> {
    val.map_or_else(
        || dict.set_item(key, dict.py().None()),
        |v| dict.set_item(key, v),
    )
}

fn set_opt_u256(dict: &Bound<'_, PyDict>, key: &str, val: Option<&U256>) -> PyResult<()> {
    val.map_or_else(
        || dict.set_item(key, dict.py().None()),
        |v| {
            let int_val = crate::conversion::alloy::u256_to_py(dict.py(), v)?;
            dict.set_item(key, int_val)
        },
    )
}

fn set_opt_b256(dict: &Bound<'_, PyDict>, key: &str, val: Option<B256>) -> PyResult<()> {
    match val {
        Some(v) => {
            let hb = to_py_bytes(dict.py(), v.as_ref())?;
            dict.set_item(key, hb)
        }
        None => dict.set_item(key, dict.py().None()),
    }
}

#[cfg(feature = "rpc")]
fn tx_kind_to_py<'py>(py: Python<'py>, kind: &TxKind) -> PyResult<Bound<'py, PyAny>> {
    match kind {
        TxKind::Call(addr) => Ok(address_to_checksum_string(addr)
            .into_pyobject(py)?
            .into_any()),
        TxKind::Create => Ok(py.None().into_bound(py)),
    }
}

#[cfg(feature = "rpc")]
fn access_list_to_py<'py>(
    py: Python<'py>,
    access_list: &alloy::eips::eip2930::AccessList,
) -> PyResult<Bound<'py, PyList>> {
    let py_list = PyList::empty(py);
    for item in access_list.iter() {
        let item_dict = PyDict::new(py);
        item_dict.set_item("address", address_to_checksum_string(&item.address))?;
        let storage_keys = PyList::empty(py);
        for key in &item.storage_keys {
            storage_keys.append(to_py_bytes(py, key.as_ref())?)?;
        }
        item_dict.set_item("storageKeys", storage_keys)?;
        py_list.append(item_dict)?;
    }
    Ok(py_list)
}

#[cfg(feature = "rpc")]
fn blob_hashes_to_py<'py>(
    py: Python<'py>,
    hashes: &[alloy::primitives::B256],
) -> PyResult<Bound<'py, PyList>> {
    let py_list = PyList::empty(py);
    for hash in hashes {
        py_list.append(to_py_bytes(py, hash.as_ref())?)?;
    }
    Ok(py_list)
}

#[cfg(feature = "rpc")]
fn set_signature_fields(
    dict: &Bound<'_, PyDict>,
    sig: &alloy::primitives::Signature,
    tx_type: u8,
) -> PyResult<()> {
    let py = dict.py();

    let r_bytes: [u8; 32] = sig.r().to_be_bytes();
    let s_bytes: [u8; 32] = sig.s().to_be_bytes();
    dict.set_item("r", to_py_bytes(py, &r_bytes)?)?;
    dict.set_item("s", to_py_bytes(py, &s_bytes)?)?;

    let v: u64 = u64::from(sig.v());
    dict.set_item("v", v)?;

    if tx_type != 0 {
        let y_parity: bool = sig.v();
        dict.set_item("y_parity", y_parity)?;
    }

    Ok(())
}

#[cfg(feature = "rpc")]
fn set_legacy_tx_fields(dict: &Bound<'_, PyDict>, tx: &TxLegacy) -> PyResult<()> {
    let py = dict.py();

    if let Some(chain_id) = tx.chain_id {
        dict.set_item("chain_id", chain_id)?;
    } else {
        dict.set_item("chain_id", py.None())?;
    }
    dict.set_item("nonce", tx.nonce)?;
    dict.set_item("gas_price", tx.gas_price)?;
    dict.set_item("gas", tx.gas_limit)?;
    dict.set_item("to", tx_kind_to_py(py, &tx.to)?)?;
    dict.set_item(
        "value",
        crate::conversion::alloy::u256_to_py(py, &tx.value)?,
    )?;
    dict.set_item("input", to_py_bytes(py, &tx.input)?)?;

    Ok(())
}

#[cfg(feature = "rpc")]
fn set_eip2930_tx_fields(dict: &Bound<'_, PyDict>, tx: &TxEip2930) -> PyResult<()> {
    let py = dict.py();

    dict.set_item("chain_id", tx.chain_id)?;
    dict.set_item("nonce", tx.nonce)?;
    dict.set_item("gas_price", tx.gas_price)?;
    dict.set_item("gas", tx.gas_limit)?;
    dict.set_item("to", tx_kind_to_py(py, &tx.to)?)?;
    dict.set_item(
        "value",
        crate::conversion::alloy::u256_to_py(py, &tx.value)?,
    )?;
    dict.set_item("input", to_py_bytes(py, &tx.input)?)?;
    dict.set_item("access_list", access_list_to_py(py, &tx.access_list)?)?;

    Ok(())
}

#[cfg(feature = "rpc")]
fn set_eip1559_tx_fields(dict: &Bound<'_, PyDict>, tx: &TxEip1559) -> PyResult<()> {
    let py = dict.py();

    dict.set_item("chain_id", tx.chain_id)?;
    dict.set_item("nonce", tx.nonce)?;
    dict.set_item("max_fee_per_gas", tx.max_fee_per_gas)?;
    dict.set_item("max_priority_fee_per_gas", tx.max_priority_fee_per_gas)?;
    dict.set_item("gas", tx.gas_limit)?;
    dict.set_item("to", tx_kind_to_py(py, &tx.to)?)?;
    dict.set_item(
        "value",
        crate::conversion::alloy::u256_to_py(py, &tx.value)?,
    )?;
    dict.set_item("input", to_py_bytes(py, &tx.input)?)?;
    dict.set_item("access_list", access_list_to_py(py, &tx.access_list)?)?;

    Ok(())
}

#[cfg(feature = "rpc")]
fn set_eip4844_tx_fields(dict: &Bound<'_, PyDict>, tx: &TxEip4844) -> PyResult<()> {
    let py = dict.py();

    dict.set_item("chain_id", tx.chain_id)?;
    dict.set_item("nonce", tx.nonce)?;
    dict.set_item("max_fee_per_gas", tx.max_fee_per_gas)?;
    dict.set_item("max_priority_fee_per_gas", tx.max_priority_fee_per_gas)?;
    dict.set_item("gas", tx.gas_limit)?;
    dict.set_item("to", address_to_checksum_string(&tx.to))?;
    dict.set_item(
        "value",
        crate::conversion::alloy::u256_to_py(py, &tx.value)?,
    )?;
    dict.set_item("input", to_py_bytes(py, &tx.input)?)?;
    dict.set_item("access_list", access_list_to_py(py, &tx.access_list)?)?;
    dict.set_item("max_fee_per_blob_gas", tx.max_fee_per_blob_gas)?;
    dict.set_item(
        "blob_versioned_hashes",
        blob_hashes_to_py(py, &tx.blob_versioned_hashes)?,
    )?;

    Ok(())
}

#[cfg(feature = "rpc")]
fn set_eip7702_tx_fields(dict: &Bound<'_, PyDict>, tx: &TxEip7702) -> PyResult<()> {
    let py = dict.py();

    dict.set_item("chain_id", tx.chain_id)?;
    dict.set_item("nonce", tx.nonce)?;
    dict.set_item("max_fee_per_gas", tx.max_fee_per_gas)?;
    dict.set_item("max_priority_fee_per_gas", tx.max_priority_fee_per_gas)?;
    dict.set_item("gas", tx.gas_limit)?;
    dict.set_item("to", address_to_checksum_string(&tx.to))?;
    dict.set_item(
        "value",
        crate::conversion::alloy::u256_to_py(py, &tx.value)?,
    )?;
    dict.set_item("input", to_py_bytes(py, &tx.input)?)?;
    dict.set_item("access_list", access_list_to_py(py, &tx.access_list)?)?;

    let auth_list = PyList::empty(py);
    for auth in &tx.authorization_list {
        let auth_dict = PyDict::new(py);
        auth_dict.set_item(
            "chain_id",
            crate::conversion::alloy::u256_to_py(py, auth.chain_id())?,
        )?;
        auth_dict.set_item("address", address_to_checksum_string(auth.address()))?;
        auth_dict.set_item("nonce", auth.nonce())?;
        let r_bytes: [u8; 32] = auth.r().to_be_bytes();
        let s_bytes: [u8; 32] = auth.s().to_be_bytes();
        auth_dict.set_item("r", to_py_bytes(py, &r_bytes)?)?;
        auth_dict.set_item("s", to_py_bytes(py, &s_bytes)?)?;
        auth_dict.set_item("v", u64::from(auth.y_parity()))?;
        auth_list.append(auth_dict)?;
    }
    dict.set_item("authorization_list", auth_list)?;

    Ok(())
}

#[cfg(feature = "rpc")]
#[expect(clippy::missing_errors_doc)]
pub fn transaction_to_py_dict<'py>(
    py: Python<'py>,
    tx: &Transaction<TxEnvelope>,
) -> PyResult<Bound<'py, PyDict>> {
    let dict = PyDict::new(py);

    let recovered = tx.as_recovered();
    let from_addr = recovered.signer();
    let envelope = recovered.inner();

    let tx_type: u8 = envelope.tx_type().into();

    dict.set_item("hash", to_py_bytes(py, envelope.hash().as_ref())?)?;
    dict.set_item("type", tx_type)?;
    dict.set_item("from", address_to_checksum_string(&from_addr))?;

    set_opt_u64(&dict, "block_number", tx.block_number)?;
    set_opt_b256(&dict, "block_hash", tx.block_hash)?;
    set_opt_u64(&dict, "transaction_index", tx.transaction_index)?;
    set_opt_u128(&dict, "effective_gas_price", tx.effective_gas_price)?;
    set_opt_u64(&dict, "block_timestamp", tx.block_timestamp)?;

    match envelope {
        TxEnvelope::Legacy(signed_tx) => {
            set_legacy_tx_fields(&dict, signed_tx.tx())?;
            set_signature_fields(&dict, signed_tx.signature(), 0)?;
        }
        TxEnvelope::Eip2930(signed_tx) => {
            set_eip2930_tx_fields(&dict, signed_tx.tx())?;
            set_signature_fields(&dict, signed_tx.signature(), 1)?;
        }
        TxEnvelope::Eip1559(signed_tx) => {
            set_eip1559_tx_fields(&dict, signed_tx.tx())?;
            set_signature_fields(&dict, signed_tx.signature(), 2)?;
        }
        TxEnvelope::Eip4844(signed_tx) => {
            match signed_tx.tx() {
                TxEip4844Variant::TxEip4844(eip4844_tx) => {
                    set_eip4844_tx_fields(&dict, eip4844_tx)?;
                }
                TxEip4844Variant::TxEip4844WithSidecar(tx_with_sidecar) => {
                    set_eip4844_tx_fields(&dict, tx_with_sidecar.tx())?;
                }
            }
            set_signature_fields(&dict, signed_tx.signature(), 3)?;
        }
        TxEnvelope::Eip7702(signed_tx) => {
            set_eip7702_tx_fields(&dict, signed_tx.tx())?;
            set_signature_fields(&dict, signed_tx.signature(), 4)?;
        }
    }

    Ok(dict)
}

#[cfg(feature = "rpc")]
#[expect(clippy::missing_errors_doc)]
pub fn receipt_to_py_dict<'py>(
    py: Python<'py>,
    receipt: &TransactionReceipt,
) -> PyResult<Bound<'py, PyDict>> {
    let dict = PyDict::new(py);

    dict.set_item(
        "transaction_hash",
        to_py_bytes(py, receipt.transaction_hash.as_ref())?,
    )?;
    set_opt_b256(&dict, "block_hash", receipt.block_hash)?;
    set_opt_u64(&dict, "block_number", receipt.block_number)?;
    set_opt_u64(&dict, "transaction_index", receipt.transaction_index)?;
    dict.set_item("from", address_to_checksum_string(&receipt.from))?;
    match receipt.to {
        Some(to) => dict.set_item("to", address_to_checksum_string(&to))?,
        None => dict.set_item("to", py.None())?,
    }
    dict.set_item("cumulative_gas_used", receipt.inner.cumulative_gas_used())?;
    dict.set_item("effective_gas_price", receipt.effective_gas_price)?;
    dict.set_item("gas_used", receipt.gas_used)?;
    match receipt.contract_address {
        Some(address) => dict.set_item("contract_address", address_to_checksum_string(&address))?,
        None => dict.set_item("contract_address", py.None())?,
    }
    dict.set_item(
        "logs_bloom",
        to_py_bytes(py, receipt.inner.logs_bloom().as_ref())?,
    )?;
    match receipt.inner.as_receipt().map(|inner| inner.status) {
        Some(Eip658Value::Eip658(status)) => {
            dict.set_item("status", u64::from(status))?;
        }
        Some(Eip658Value::PostState(root)) => {
            dict.set_item("root", to_py_bytes(py, root.as_ref())?)?;
        }
        None => {}
    }
    dict.set_item("transaction_type", u8::from(receipt.transaction_type()))?;
    set_opt_u64(&dict, "blob_gas_used", receipt.blob_gas_used)?;
    set_opt_u128(&dict, "blob_gas_price", receipt.blob_gas_price)?;

    let logs_list = PyList::empty(py);
    for log in receipt.inner.logs() {
        logs_list.append(log_to_py_dict(py, log)?)?;
    }
    dict.set_item("logs", logs_list)?;

    Ok(dict)
}

fn consensus_header_to_py_dict<'py>(
    py: Python<'py>,
    header: &ConsensusHeader,
) -> PyResult<Bound<'py, PyDict>> {
    let dict = PyDict::new(py);

    dict.set_item("parent_hash", to_py_bytes(py, header.parent_hash.as_ref())?)?;
    dict.set_item("sha3_uncles", to_py_bytes(py, header.ommers_hash.as_ref())?)?;
    dict.set_item("miner", address_to_checksum_string(&header.beneficiary))?;
    dict.set_item("state_root", to_py_bytes(py, header.state_root.as_ref())?)?;
    dict.set_item(
        "transactions_root",
        to_py_bytes(py, header.transactions_root.as_ref())?,
    )?;
    dict.set_item(
        "receipts_root",
        to_py_bytes(py, header.receipts_root.as_ref())?,
    )?;
    dict.set_item("logs_bloom", to_py_bytes(py, header.logs_bloom.as_ref())?)?;
    dict.set_item(
        "difficulty",
        crate::conversion::alloy::u256_to_py(py, &header.difficulty)?,
    )?;
    dict.set_item("number", header.number)?;
    dict.set_item("gas_limit", header.gas_limit)?;
    dict.set_item("gas_used", header.gas_used)?;
    dict.set_item("timestamp", header.timestamp)?;
    dict.set_item("extra_data", to_py_bytes(py, &header.extra_data)?)?;
    dict.set_item("mix_hash", to_py_bytes(py, header.mix_hash.as_ref())?)?;
    dict.set_item("nonce", to_py_bytes(py, header.nonce.as_ref())?)?;

    set_opt_u64(&dict, "base_fee_per_gas", header.base_fee_per_gas)?;
    set_opt_b256(&dict, "withdrawals_root", header.withdrawals_root)?;
    set_opt_u64(&dict, "blob_gas_used", header.blob_gas_used)?;
    set_opt_u64(&dict, "excess_blob_gas", header.excess_blob_gas)?;
    set_opt_b256(
        &dict,
        "parent_beacon_block_root",
        header.parent_beacon_block_root,
    )?;
    set_opt_b256(&dict, "requests_hash", header.requests_hash)?;
    set_opt_b256(
        &dict,
        "block_access_list_hash",
        header.block_access_list_hash,
    )?;
    set_opt_u64(&dict, "slot_number", header.slot_number)?;

    Ok(dict)
}

#[cfg(feature = "rpc")]
fn withdrawal_to_py_dict<'py>(
    py: Python<'py>,
    withdrawal: &Withdrawal,
) -> PyResult<Bound<'py, PyDict>> {
    let dict = PyDict::new(py);
    dict.set_item("index", withdrawal.index)?;
    dict.set_item("validator_index", withdrawal.validator_index)?;
    dict.set_item("address", address_to_checksum_string(&withdrawal.address))?;
    dict.set_item("amount", withdrawal.amount)?;
    Ok(dict)
}

/// Convert an RPC block header to a Python dict.
///
/// Used by the subscription pump for `subscribe_blocks()` events.
#[expect(clippy::missing_errors_doc)]
pub fn header_to_py_dict<'py>(
    py: Python<'py>,
    header: &RpcHeader<ConsensusHeader>,
) -> PyResult<Bound<'py, PyDict>> {
    let dict = PyDict::new(py);

    dict.set_item("hash", to_py_bytes(py, header.hash.as_ref())?)?;

    let inner_dict = consensus_header_to_py_dict(py, &header.inner)?;
    for (key, val) in inner_dict.iter() {
        dict.set_item(&key, val)?;
    }

    set_opt_u256(&dict, "total_difficulty", header.total_difficulty.as_ref())?;
    set_opt_u256(&dict, "size", header.size.as_ref())?;

    Ok(dict)
}

#[cfg(feature = "rpc")]
#[expect(clippy::missing_errors_doc)]
pub fn block_to_py_dict<'py>(py: Python<'py>, block: &EthBlock) -> PyResult<Bound<'py, PyDict>> {
    let dict = PyDict::new(py);

    dict.set_item("hash", to_py_bytes(py, block.header.hash.as_ref())?)?;

    let inner_dict = consensus_header_to_py_dict(py, &block.header.inner)?;
    for (key, val) in inner_dict.iter() {
        dict.set_item(&key, val)?;
    }

    set_opt_u256(
        &dict,
        "total_difficulty",
        block.header.total_difficulty.as_ref(),
    )?;
    set_opt_u256(&dict, "size", block.header.size.as_ref())?;

    let uncles_list = PyList::empty(py);
    for uncle in &block.uncles {
        uncles_list.append(to_py_bytes(py, uncle.as_ref())?)?;
    }
    dict.set_item("uncles", uncles_list)?;

    match &block.transactions {
        BlockTransactions::Full(txs) => {
            let tx_list = PyList::empty(py);
            for tx in txs {
                tx_list.append(transaction_to_py_dict(py, tx)?)?;
            }
            dict.set_item("transactions", tx_list)?;
        }
        BlockTransactions::Hashes(hashes) => {
            let hash_list = PyList::empty(py);
            for hash in hashes {
                hash_list.append(to_py_bytes(py, hash.as_ref())?)?;
            }
            dict.set_item("transactions", hash_list)?;
        }
        BlockTransactions::Uncle => {
            dict.set_item("transactions", py.None())?;
        }
    }

    if let Some(withdrawals) = &block.withdrawals {
        let w_list = PyList::empty(py);
        for w in withdrawals {
            w_list.append(withdrawal_to_py_dict(py, w)?)?;
        }
        dict.set_item("withdrawals", w_list)?;
    } else {
        dict.set_item("withdrawals", py.None())?;
    }

    Ok(dict)
}

#[cfg(test)]
#[expect(
    clippy::unwrap_used,
    clippy::panic,
    reason = "test assertions fail loudly"
)]
mod tests {
    use super::*;
    use pyo3::types::{PyAnyMethods, PyBool, PyBytes, PyInt, PyString};
    use std::collections::HashSet;

    #[derive(Clone, Copy)]
    enum WireKind {
        Bytes,
        Int,
        Bool,
        Address,
        BytesList,
    }

    const TRANSACTION_WIRE_KINDS: &[(&str, WireKind)] = &[
        ("hash", WireKind::Bytes),
        ("blockHash", WireKind::Bytes),
        ("input", WireKind::Bytes),
        ("nonce", WireKind::Int),
        ("r", WireKind::Bytes),
        ("s", WireKind::Bytes),
        ("blobVersionedHashes", WireKind::BytesList),
        ("from", WireKind::Address),
        ("to", WireKind::Address),
        ("blockNumber", WireKind::Int),
        ("transactionIndex", WireKind::Int),
        ("chainId", WireKind::Int),
        ("gas", WireKind::Int),
        ("gasPrice", WireKind::Int),
        ("maxFeePerGas", WireKind::Int),
        ("maxPriorityFeePerGas", WireKind::Int),
        ("maxFeePerBlobGas", WireKind::Int),
        ("value", WireKind::Int),
        ("type", WireKind::Int),
        ("v", WireKind::Int),
        ("yParity", WireKind::Bool),
        ("blockTimestamp", WireKind::Int),
    ];

    const RECEIPT_WIRE_KINDS: &[(&str, WireKind)] = &[
        ("transactionHash", WireKind::Bytes),
        ("blockHash", WireKind::Bytes),
        ("logsBloom", WireKind::Bytes),
        ("from", WireKind::Address),
        ("to", WireKind::Address),
        ("blockNumber", WireKind::Int),
        ("transactionIndex", WireKind::Int),
        ("status", WireKind::Int),
        ("cumulativeGasUsed", WireKind::Int),
        ("effectiveGasPrice", WireKind::Int),
        ("gasUsed", WireKind::Int),
        ("type", WireKind::Int),
        ("blobGasUsed", WireKind::Int),
        ("blobGasPrice", WireKind::Int),
    ];

    const LOG_WIRE_KINDS: &[(&str, WireKind)] = &[
        ("address", WireKind::Address),
        ("topics", WireKind::BytesList),
        ("data", WireKind::Bytes),
        ("blockNumber", WireKind::Int),
        ("blockHash", WireKind::Bytes),
        ("transactionHash", WireKind::Bytes),
        ("transactionIndex", WireKind::Int),
        ("logIndex", WireKind::Int),
        ("removed", WireKind::Bool),
    ];

    const BLOCK_WIRE_KINDS: &[(&str, WireKind)] = &[
        ("hash", WireKind::Bytes),
        ("parentHash", WireKind::Bytes),
        ("sha3Uncles", WireKind::Bytes),
        ("miner", WireKind::Address),
        ("stateRoot", WireKind::Bytes),
        ("transactionsRoot", WireKind::Bytes),
        ("receiptsRoot", WireKind::Bytes),
        ("logsBloom", WireKind::Bytes),
        ("difficulty", WireKind::Int),
        ("number", WireKind::Int),
        ("gasLimit", WireKind::Int),
        ("gasUsed", WireKind::Int),
        ("timestamp", WireKind::Int),
        ("extraData", WireKind::Bytes),
        ("mixHash", WireKind::Bytes),
        ("nonce", WireKind::Bytes),
        ("baseFeePerGas", WireKind::Int),
        ("withdrawalsRoot", WireKind::Bytes),
        ("blobGasUsed", WireKind::Int),
        ("excessBlobGas", WireKind::Int),
        ("parentBeaconBlockRoot", WireKind::Bytes),
        ("requestsHash", WireKind::Bytes),
        ("size", WireKind::Int),
        ("uncles", WireKind::BytesList),
    ];

    const WITHDRAWAL_WIRE_KINDS: &[(&str, WireKind)] = &[
        ("index", WireKind::Int),
        ("validatorIndex", WireKind::Int),
        ("address", WireKind::Address),
        ("amount", WireKind::Int),
    ];

    fn fixture(name: &str) -> serde_json::Value {
        let path = format!(
            "{}/../../../../tests/fixtures/rpc/{name}",
            env!("CARGO_MANIFEST_DIR")
        );
        let text = std::fs::read_to_string(&path).unwrap();
        serde_json::from_str(&text).unwrap()
    }

    fn assert_hex_bytes(obj: &Bound<'_, PyAny>, ctx: &str) {
        assert!(
            obj.is_instance_of::<PyBytes>(),
            "{ctx}: expected bytes, got {}",
            obj.get_type().name().unwrap()
        );
    }

    fn assert_wire_kind(obj: &Bound<'_, PyAny>, kind: WireKind, ctx: &str) {
        match kind {
            WireKind::Bytes => assert_hex_bytes(obj, ctx),
            WireKind::Int => assert!(
                obj.is_instance_of::<PyInt>() && !obj.is_instance_of::<PyBool>(),
                "{ctx}: expected int, got {}",
                obj.get_type().name().unwrap()
            ),
            WireKind::Bool => assert!(
                obj.is_instance_of::<PyBool>(),
                "{ctx}: expected bool, got {}",
                obj.get_type().name().unwrap()
            ),
            WireKind::Address => {
                assert!(
                    obj.is_instance_of::<PyString>(),
                    "{ctx}: expected checksummed address str, got {}",
                    obj.get_type().name().unwrap()
                );
                let address = obj.extract::<String>().unwrap();
                assert!(
                    address.starts_with("0x")
                        && address.len() == 42
                        && address[2..].chars().all(|c| c.is_ascii_hexdigit()),
                    "{ctx}: malformed checksummed address {address:?}"
                );
            }
            WireKind::BytesList => {
                let list = obj.cast::<PyList>().unwrap();
                for (index, item) in list.iter().enumerate() {
                    assert_hex_bytes(&item, &format!("{ctx}[{index}]"));
                }
            }
        }
    }

    fn assert_fields(
        dict: &Bound<'_, PyDict>,
        table: &[(&str, WireKind)],
        require_all: bool,
        seen: &mut HashSet<String>,
        ctx: &str,
    ) {
        for (key, kind) in table {
            if let Some(value) = dict.get_item(key).unwrap() {
                assert_wire_kind(&value, *kind, &format!("{ctx}.{key}"));
                seen.insert((*key).to_string());
            } else if require_all {
                panic!("{ctx}: fixture is missing declared wire field {key:?}");
            }
        }
    }

    fn decode_fixture<'py>(py: Python<'py>, name: &str, schema: FieldSchema) -> Bound<'py, PyDict> {
        let value = fixture(name);
        let decoded = json_to_py_with_hexbytes(py, value, schema).unwrap();
        decoded.cast::<PyDict>().unwrap().clone()
    }

    #[test]
    fn test_transaction_fixtures_decode_every_declared_field() {
        let transaction_fixtures = [
            "eth_getTransactionByHash.json",
            "eth_getTransactionByHash.blob.json",
            "eth_getTransactionByHash.eip7702.json",
        ];
        Python::attach(|py| {
            let mut seen = HashSet::new();
            let mut access_list_entries_checked = 0;
            let mut authorization_list_entries_checked = 0;

            for name in transaction_fixtures {
                let value = fixture(name);
                let object = value.as_object().unwrap();
                assert!(
                    object.contains_key("blockNumber") && !object.contains_key("block_number"),
                    "{name}: recorded response must use camelCase wire spellings"
                );

                let decoded = decode_fixture(py, name, FieldSchema::TRANSACTION);
                assert_fields(&decoded, TRANSACTION_WIRE_KINDS, false, &mut seen, name);

                if let Some(access_list) = decoded.get_item("accessList").unwrap() {
                    for (index, entry) in access_list.cast::<PyList>().unwrap().iter().enumerate() {
                        let entry = entry.cast::<PyDict>().unwrap();
                        let ctx = format!("{name}.accessList[{index}]");
                        assert_wire_kind(
                            &entry.get_item("address").unwrap().unwrap(),
                            WireKind::Address,
                            &format!("{ctx}.address"),
                        );
                        assert_wire_kind(
                            &entry.get_item("storageKeys").unwrap().unwrap(),
                            WireKind::BytesList,
                            &format!("{ctx}.storageKeys"),
                        );
                        access_list_entries_checked += 1;
                    }
                }

                if let Some(authorization_list) = decoded.get_item("authorizationList").unwrap() {
                    for (index, entry) in authorization_list
                        .cast::<PyList>()
                        .unwrap()
                        .iter()
                        .enumerate()
                    {
                        let entry = entry.cast::<PyDict>().unwrap();
                        let ctx = format!("{name}.authorizationList[{index}]");
                        for (key, kind) in [
                            ("chainId", WireKind::Int),
                            ("address", WireKind::Address),
                            ("nonce", WireKind::Int),
                            ("yParity", WireKind::Bool),
                            ("r", WireKind::Bytes),
                            ("s", WireKind::Bytes),
                        ] {
                            let value = entry.get_item(key).unwrap().unwrap();
                            assert_wire_kind(&value, kind, &format!("{ctx}.{key}"));
                        }
                        authorization_list_entries_checked += 1;
                    }
                }
            }

            for (key, _) in TRANSACTION_WIRE_KINDS {
                assert!(
                    seen.contains(*key),
                    "declared transaction wire field {key:?} never appeared in a fixture"
                );
            }
            assert!(
                access_list_entries_checked > 0,
                "a fixture must exercise a non-empty accessList"
            );
            assert!(
                authorization_list_entries_checked > 0,
                "a fixture must exercise a non-empty authorizationList"
            );
        });
    }

    #[test]
    fn test_receipt_fixture_decodes_every_declared_field() {
        Python::attach(|py| {
            let value = fixture("eth_getTransactionReceipt.json");
            let object = value.as_object().unwrap();
            assert!(
                object.contains_key("blockNumber") && !object.contains_key("block_number"),
                "recorded receipt must use camelCase wire spellings"
            );

            let decoded =
                decode_fixture(py, "eth_getTransactionReceipt.json", FieldSchema::RECEIPT);
            let mut seen = HashSet::new();
            assert_fields(&decoded, RECEIPT_WIRE_KINDS, true, &mut seen, "receipt");

            let contract_address = decoded.get_item("contractAddress").unwrap().unwrap();
            assert!(
                contract_address.is_none() || contract_address.is_instance_of::<PyString>(),
                "contractAddress must be checksummed address str or None"
            );
            seen.insert("contractAddress".to_string());

            let logs = decoded.get_item("logs").unwrap().unwrap();
            let logs = logs.cast::<PyList>().unwrap();
            assert!(!logs.is_empty(), "receipt fixture must carry log rows");
            for (index, log) in logs.iter().enumerate() {
                let log = log.cast::<PyDict>().unwrap();
                let ctx = format!("receipt.logs[{index}]");
                let mut log_seen = HashSet::new();
                assert_fields(&log, LOG_WIRE_KINDS, true, &mut log_seen, &ctx);
            }

            for (key, _) in RECEIPT_WIRE_KINDS {
                assert!(
                    seen.contains(*key),
                    "declared receipt wire field {key:?} never appeared in the fixture"
                );
            }
        });
    }

    #[test]
    fn test_block_fixture_decodes_every_declared_field() {
        Python::attach(|py| {
            let value = fixture("eth_getBlockByNumber.json");
            let object = value.as_object().unwrap();
            assert!(
                object.contains_key("parentHash") && !object.contains_key("parent_hash"),
                "recorded block must use camelCase wire spellings"
            );

            let decoded = decode_fixture(py, "eth_getBlockByNumber.json", FieldSchema::BLOCK);
            let mut seen = HashSet::new();
            assert_fields(&decoded, BLOCK_WIRE_KINDS, true, &mut seen, "block");

            let transactions = decoded.get_item("transactions").unwrap().unwrap();
            let transactions = transactions.cast::<PyList>().unwrap();
            assert!(
                !transactions.is_empty(),
                "block fixture must carry full transaction objects"
            );
            for (index, tx) in transactions.iter().enumerate() {
                let tx = tx.cast::<PyDict>().unwrap();
                let ctx = format!("block.transactions[{index}]");
                let mut tx_seen = HashSet::new();
                assert_fields(&tx, TRANSACTION_WIRE_KINDS, false, &mut tx_seen, &ctx);
                assert!(
                    tx_seen.contains("nonce") && tx_seen.contains("chainId"),
                    "{ctx}: nested transaction quantities must be declared"
                );
                assert_wire_kind(
                    &tx.get_item("nonce").unwrap().unwrap(),
                    WireKind::Int,
                    &format!("{ctx}.nonce"),
                );
            }

            let withdrawals = decoded.get_item("withdrawals").unwrap().unwrap();
            let withdrawals = withdrawals.cast::<PyList>().unwrap();
            assert!(
                !withdrawals.is_empty(),
                "block fixture must carry withdrawal rows"
            );
            for (index, withdrawal) in withdrawals.iter().enumerate() {
                let withdrawal = withdrawal.cast::<PyDict>().unwrap();
                let ctx = format!("block.withdrawals[{index}]");
                let mut withdrawal_seen = HashSet::new();
                assert_fields(
                    &withdrawal,
                    WITHDRAWAL_WIRE_KINDS,
                    true,
                    &mut withdrawal_seen,
                    &ctx,
                );
            }

            for (key, _) in BLOCK_WIRE_KINDS {
                assert!(
                    seen.contains(*key),
                    "declared block wire field {key:?} never appeared in the fixture"
                );
            }
        });
    }

    #[test]
    fn test_legacy_block_total_difficulty_decodes_as_int() {
        Python::attach(|py| {
            let value = serde_json::json!({"totalDifficulty": "0x1234"});
            let decoded = json_to_py_with_hexbytes(py, value, FieldSchema::BLOCK).unwrap();
            let decoded = decoded.cast::<PyDict>().unwrap();
            let total_difficulty = decoded.get_item("totalDifficulty").unwrap().unwrap();
            assert_wire_kind(&total_difficulty, WireKind::Int, "block.totalDifficulty");
            assert_eq!(total_difficulty.extract::<u64>().unwrap(), 0x1234);
        });
    }

    #[test]
    fn test_empty_hex_declared_bytes_field_is_empty_bytes() {
        Python::attach(|py| {
            let value = serde_json::json!({"input": "0x", "extraData": "0x"});
            let decoded = json_to_py_with_hexbytes(py, value, FieldSchema::TRANSACTION).unwrap();
            let decoded = decoded.cast::<PyDict>().unwrap();
            let input = decoded.get_item("input").unwrap().unwrap();
            assert_hex_bytes(&input, "transaction.input");
            assert_eq!(input.extract::<Vec<u8>>().unwrap(), Vec::<u8>::new());
        });
    }

    #[cfg(feature = "rpc")]
    #[test]
    fn test_transaction_quantity_kinds_match_typed_producer() {
        Python::attach(|py| {
            let value = fixture("eth_getTransactionByHash.json");
            let tx: Transaction<TxEnvelope> = serde_json::from_value(value.clone()).unwrap();
            let typed = transaction_to_py_dict(py, &tx).unwrap();
            let decoded = json_to_py_with_hexbytes(py, value, FieldSchema::TRANSACTION).unwrap();
            let decoded = decoded.cast::<PyDict>().unwrap();

            for (json_key, typed_key) in [
                ("nonce", "nonce"),
                ("blockNumber", "block_number"),
                ("transactionIndex", "transaction_index"),
                ("chainId", "chain_id"),
                ("maxFeePerGas", "max_fee_per_gas"),
                ("maxPriorityFeePerGas", "max_priority_fee_per_gas"),
            ] {
                let json_value = decoded.get_item(json_key).unwrap().unwrap();
                let typed_value = typed.get_item(typed_key).unwrap().unwrap();
                assert_wire_kind(&json_value, WireKind::Int, json_key);
                assert!(
                    typed_value.is_instance_of::<PyInt>()
                        && !typed_value.is_instance_of::<PyBool>(),
                    "{typed_key}: expected int, got {}",
                    typed_value.get_type().name().unwrap()
                );
                assert_eq!(
                    json_value.extract::<u128>().unwrap(),
                    typed_value.extract::<u128>().unwrap(),
                    "{json_key} and {typed_key} must carry the same quantity"
                );
            }
        });
    }

    /// Regression: JSON-RPC `QUANTITY` values may drop leading zeros,
    /// producing odd-length hex strings like `"0x1"` / `"0x0"` for the
    /// `status` field in an `eth_simulateV1` call result. The field-aware
    /// converter must turn these into Python ints rather than raising
    /// `ValueError: Invalid hex number: odd number of digits`.
    #[test]
    fn test_numeric_field_odd_length_hex_quantity() {
        Python::attach(|py| {
            // eth_simulateV1 result shape: {calls: [{status: "0x1", ...}]}
            let value = serde_json::json!({
                "calls": [
                    {"status": "0x1", "gasUsed": "0x5208", "returnData": "0x"}
                ]
            });
            let py_obj = json_to_py_with_hexbytes(py, value, FieldSchema::SIMULATION).unwrap();
            let dict = py_obj.cast::<PyDict>().unwrap();
            let calls = dict.get_item("calls").unwrap().unwrap();
            let first = calls.get_item(0).unwrap();
            let first = first.cast::<PyDict>().unwrap();
            let status = first.get_item("status").unwrap().unwrap();
            assert_eq!(status.extract::<i64>().unwrap(), 1);

            let value = serde_json::json!({"status": "0x0"});
            let py_obj = json_to_py_with_hexbytes(py, value, FieldSchema::SIMULATION).unwrap();
            let d = py_obj.cast::<PyDict>().unwrap();
            assert_eq!(
                d.get_item("status")
                    .unwrap()
                    .unwrap()
                    .extract::<i64>()
                    .unwrap(),
                0
            );
        });
    }
}
