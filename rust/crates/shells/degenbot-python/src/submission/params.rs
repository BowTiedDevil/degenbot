//! `PyTxParams` — `PyO3` wrapper over [`degenbot_submission::TxParams`].
//!
//! Python constructs this with the EIP-1559 transaction fields the caller
//! assembles (`to`/`data`=`execute()` calldata/`gas`/`nonce`/`value=0`/
//! `accessList`), then [`finalize_fees_py`] sets the fee fields, then
//! [`crate::submission::PyTxSigner::sign_eip1559`] signs it.

use crate::prelude::*;
use degenbot_submission::{finalize_fees, TxParams};
use pyo3::exceptions::PyValueError;
use pyo3::types::{PyBytes, PyList};

/// The EIP-1559 transaction field set, minus `chain_id` (owned by
/// [`PyTxSigner`](crate::submission::PyTxSigner)).
///
/// Construction:
/// ```python
/// params = PyTxParams(
///     to="0x0000...0000",
///     data=execute_calldata,           # bytes
///     gas_limit=250_000,
///     nonce=7,
///     value=0,                          # optional, default 0
///     access_list=[],                   # optional, web3 shape
/// )
/// finalize_fees(params, base_fee_next, priority_fee)
/// raw = signer.sign_eip1559(params)
/// ```
#[pyclass(name = "TxParams", module = "degenbot._ffi.submission")]
pub struct PyTxParams {
    inner: TxParams,
    finalized: bool,
}

#[pymethods]
impl PyTxParams {
    /// Create a new EIP-1559 transaction field set.
    ///
    /// Args:
    ///     to: Recipient contract address (hex string)
    ///     data: The ``execute()`` calldata (bytes)
    ///     `gas_limit`: Gas limit (units)
    ///     `nonce`: Sender account nonce
    ///     `value`: Ether value to transfer in wei (default 0)
    ///     `access_list`: EIP-2930 access list in the web3 `create_access_list`
    ///         shape — a list of ``{"address": "0x...", "storageKeys":
    ///         ["0x..."]}`` dicts. Default empty.
    #[new]
    #[pyo3(signature = (to, data, gas_limit, nonce, value=0, access_list=None))]
    fn new(
        to: &str,
        data: &Bound<'_, PyBytes>,
        gas_limit: u64,
        nonce: u64,
        value: u128,
        access_list: Option<Bound<'_, PyList>>,
    ) -> PyResult<Self> {
        let to_addr = crate::address_utils::parse_address(to)
            .map_err(|e| PyValueError::new_err(format!("Invalid `to` address: {e}")))?;
        let access_list = access_list
            .map(|lst| parse_access_list(&lst))
            .transpose()?
            .unwrap_or_default();

        let inner = TxParams {
            to: to_addr,
            data: data.as_bytes().to_vec().into(),
            gas_limit,
            nonce,
            value: alloy::primitives::U256::from(value),
            access_list,
            max_fee_per_gas: 0,
            max_priority_fee_per_gas: 0,
        };
        Ok(Self {
            inner,
            finalized: false,
        })
    }

    /// The ``maxFeePerGas`` (wei) set by [`finalize_fees_py`].
    #[getter]
    const fn max_fee_per_gas(&self) -> u128 {
        self.inner.max_fee_per_gas
    }

    /// The ``maxPriorityFeePerGas`` (wei) set by [`finalize_fees_py`].
    #[getter]
    const fn max_priority_fee_per_gas(&self) -> u128 {
        self.inner.max_priority_fee_per_gas
    }
}

impl PyTxParams {
    /// The fee-finalized snapshot the signer is allowed to sign. An
    /// unfinalized params value carries the zero fee defaults and would sign a
    /// type-2 transaction that can never be mined, so it is refused here.
    ///
    /// # Errors
    ///
    /// `ValueError` when `finalize_fees` has not run for this value.
    pub(crate) fn signable_inner(&self) -> PyResult<&TxParams> {
        if !self.finalized {
            return Err(PyValueError::new_err(
                "TxParams fees are not finalized: call finalize_fees(params, base_fee_next, priority_fee) before signing",
            ));
        }
        Ok(&self.inner)
    }
}

/// `#[pyfunction]` wrapper over [`degenbot_submission::finalize_fees`].
///
/// Sets ``params.max_priority_fee_per_gas = priority_fee`` and
/// ``params.max_fee_per_gas = trunc(1.5 * base_fee_next) + priority_fee``
/// (the 1.5× headroom convention, including the float truncate — see the core
/// crate's `fee` module).
///
/// Args:
///     `params`: The `PyTxParams` to finalize fees onto (mutated in place)
///     `base_fee_next`: The next-block base fee in wei
///     `priority_fee`: The priority fee in wei the caller resolved — the
///         deployment's own `FeePolicy` fee (the fixed floor by default), or the
///         strategy-computed market fee only when the deployment selected
///         `FeeSizing::MarketAware`; submission does not compute it
///
/// # Errors
///
/// Raises:
///     `RuntimeError`: If the fee arithmetic overflows `u128` (impossible for
///         realistic mainnet fees).
#[pyfunction(name = "finalize_fees")]
#[pyo3(signature = (params, base_fee_next, priority_fee))]
pub fn finalize_fees_py(
    params: &mut PyTxParams,
    base_fee_next: u128,
    priority_fee: u128,
) -> PyResult<()> {
    finalize_fees(&mut params.inner, base_fee_next, priority_fee).map_err(Into::<PyErr>::into)?;
    params.finalized = true;
    Ok(())
}

#[cfg(test)]
#[expect(clippy::expect_used, reason = "test assertions fail loudly")]
mod finalize_guard_tests {
    use super::*;

    /// The signer door refuses an unfinalized params snapshot instead of
    /// signing a zero-fee transaction.
    #[test]
    fn an_unfinalized_params_snapshot_cannot_be_signed() {
        let params = PyTxParams {
            inner: TxParams::new(
                alloy::primitives::Address::ZERO,
                alloy::primitives::Bytes::new(),
                21_000,
                0,
            ),
            finalized: false,
        };
        let error = params
            .signable_inner()
            .expect_err("unfinalized fees must refuse");
        assert!(error.to_string().contains("finalize_fees"), "{error}");
    }
}

/// Decode one hex string carrying at most ONE `0x` prefix.
///
/// The ONE decode every money-path door applies: this seam's access-list
/// storage keys, the payload seam's `revert_data` bytes and failure-frame
/// `selector`, and — through [`decode_hex_one_prefix_b256`] — the 32-byte words
/// both doors name (a storage key, a failure frame's `pool_id`).
///
/// The prefix rule is the family's own (`degenbot_core::hex_utils::strip_hex_prefix`),
/// applied before a decoder can be tolerant: it strips AT MOST one `0x`/`0X` and
/// refuses text carrying a second, where `trim_start_matches("0x")` strips EVERY
/// repeat (reading the malformed `0x0xab` as the valid `ab`) and a bare
/// `strip_prefix` in front of an alloy decoder accepts two prefixes because that
/// decoder strips one of its own. Here the body is bare hex digits of even
/// length before the decode runs, so the decoder beneath has nothing to trim.
///
/// # Errors
///
/// The raw spelling, when its body is not even-length bare hex digits.
pub(crate) fn decode_hex_one_prefix(raw: &str) -> Result<alloy::primitives::Bytes, String> {
    let body = degenbot_core::hex_utils::strip_hex_prefix(raw)
        .map_err(|_| format!("`{raw}` is not a hex string with at most one 0x prefix"))?;
    if !body.len().is_multiple_of(2) || !body.bytes().all(|b| b.is_ascii_hexdigit()) {
        return Err(format!(
            "`{raw}` is not a hex string with at most one 0x prefix"
        ));
    }
    alloy::primitives::hex::decode(body)
        .map(alloy::primitives::Bytes::from)
        .map_err(|e| e.to_string())
}

/// [`decode_hex_one_prefix`] parameterized to the 32-byte word the access-list
/// and failure-frame keys carry.
///
/// The byte rule is the one above (at most one prefix, bare hex digits); the
/// width is this function's only addition, and `field` is how the caller names
/// the record the word belongs to — a storage key and a failure frame's
/// `pool_id` are the same bytes32 named by different records. A shorter
/// spelling (a 20-byte pool address, say) is REFUSED with the width it decoded
/// to rather than padded or truncated into a word the caller never named.
///
/// # Errors
///
/// The raw spelling, when it is not one of the 32-byte round trips above.
pub(crate) fn decode_hex_one_prefix_b256(
    raw: &str,
    field: &str,
) -> Result<alloy::primitives::B256, String> {
    let bytes = decode_hex_one_prefix(raw)?;
    let Ok(arr) = <[u8; 32]>::try_from(bytes.as_ref()) else {
        return Err(format!(
            "{field} `{raw}` decodes to {} bytes, not the 32 the field names",
            bytes.len()
        ));
    };
    Ok(alloy::primitives::B256::from(arr))
}

/// Parse a web3-shape access list (list of ``{"address", "storageKeys"}``
/// dicts) into alloy's [`alloy::eips::eip2930::AccessList`].
///
/// This is pure arg extraction (the ADR-005 thin-wrapper discipline): no
/// business logic, just
/// translating the Python dict shape the `web3.eth.create_access_list` RPC
/// returns into the typed Rust `AccessList`.
pub(crate) fn parse_access_list(
    list: &Bound<'_, PyList>,
) -> PyResult<alloy::eips::eip2930::AccessList> {
    use alloy::eips::eip2930::{AccessList, AccessListItem};
    let mut items = Vec::with_capacity(list.len());
    for entry in list.iter() {
        let entry = entry.cast::<pyo3::types::PyDict>().map_err(|_| {
            PyValueError::new_err("access list entries must be {address, storageKeys} dicts")
        })?;
        // A str/bytes spelling is refused here rather than stringified: the
        // web3 shape this door documents carries a hex string, and `str(obj)`
        // would turn any other object into a spelling nothing produced.
        let address_str: String = entry
            .get_item("address")?
            .ok_or_else(|| PyValueError::new_err("access list entry missing 'address'"))?
            .extract()
            .map_err(|_| {
                PyValueError::new_err("access list entry 'address' must be a hex string")
            })?;
        let address = crate::address_utils::parse_address(&address_str)
            .map_err(|e| PyValueError::new_err(format!("Invalid access list address: {e}")))?;
        // `storageKeys` is PRESENCE, not a default: the shape
        // `create_access_list` returns states it on every entry, and an
        // address-only item states `[]`. An absent or null field would sign an
        // access list whose slots the caller never stated.
        let storage_keys = match entry.get_item("storageKeys")? {
            None => {
                return Err(PyValueError::new_err(
                    "access list entry missing 'storageKeys' (an address-only item states [])",
                ));
            }
            Some(keys) if keys.is_none() => {
                return Err(PyValueError::new_err(
                    "access list entry 'storageKeys' is null (an address-only item states [])",
                ));
            }
            Some(keys) => {
                let sk_list = keys.cast_into::<PyList>().map_err(|_| {
                    PyValueError::new_err(
                        "access list entry 'storageKeys' must be a list of hex strings",
                    )
                })?;
                sk_list
                    .iter()
                    .map(|k| {
                        let s: String = k.extract().map_err(|_| {
                            PyValueError::new_err("access list storage key must be a hex string")
                        })?;
                        decode_hex_one_prefix_b256(&s, "storage key").map_err(|e| {
                            PyValueError::new_err(format!("Invalid storage key '{s}': {e}"))
                        })
                    })
                    .collect::<PyResult<Vec<_>>>()?
            }
        };
        items.push(AccessListItem {
            address,
            storage_keys,
        });
    }
    Ok(AccessList(items))
}

#[cfg(test)]
#[expect(clippy::expect_used, reason = "tests assert on known-valid inputs")]
mod tests {
    use super::parse_access_list;
    use pyo3::exceptions::PyValueError;
    use pyo3::prelude::*;
    use pyo3::types::{PyDict, PyList};

    const ADDRESS: &str = "0x1111111111111111111111111111111111111111";
    /// 32 bytes of storage key as bare hex — the body both accepted spellings
    /// decode to, and the key a second prefix must not be trimmed into.
    const KEY_BODY: &str = "00000000000000000000000000000000000000000000000000000000000000ab";

    fn decode_one_key(key: &str) -> PyResult<alloy::eips::eip2930::AccessList> {
        Python::attach(|py| {
            let row = PyDict::new(py);
            row.set_item("address", ADDRESS)?;
            row.set_item("storageKeys", PyList::new(py, [key])?)?;
            let list = PyList::new(py, [row])?;
            parse_access_list(&list)
        })
    }

    use crate::prelude::not_lists;

    /// An entry's `storageKeys` is PRESENCE and a LIST: the web3 shape states it
    /// on every entry and an address-only item states `[]`, so an absent field, a
    /// null, or a non-list is malformed input rather than an item that warms no
    /// slot.
    #[test]
    fn the_access_list_door_requires_storage_keys() {
        Python::attach(|py| {
            let row = PyDict::new(py);
            row.set_item("address", ADDRESS).expect("set");
            let list = PyList::new(py, [&row]).expect("list");
            let err = parse_access_list(&list).expect_err("refused");
            assert!(
                err.to_string().contains("missing 'storageKeys'"),
                "the refusal names the absent field: {err}"
            );

            row.set_item("storageKeys", py.None()).expect("null");
            let err = parse_access_list(&list).expect_err("refused");
            assert!(err.to_string().contains("is null"), "{err}");

            for not_a_list in not_lists(py) {
                row.set_item("storageKeys", &not_a_list)
                    .expect("set the shape");
                let err = parse_access_list(&list).expect_err("refused");
                assert!(
                    err.to_string().contains("must be a list"),
                    "the refusal names the shape: {err}"
                );
            }

            row.set_item("storageKeys", PyList::empty(py))
                .expect("the address-only item");
            let parsed = parse_access_list(&list).expect("an address-only item parses");
            assert_eq!(
                parsed.0[0].storage_keys,
                Vec::<alloy::primitives::B256>::new(),
                "an address-only item carries no storage keys"
            );
        });
    }

    /// An entry is a `{address, storageKeys}` dict: a non-dict spelling is
    /// refused with the door's own `ValueError` rather than a downcast error
    /// dressed as a type mismatch, and a dict that is not an entry is refused by
    /// the field it never stated — never stringified into one.
    #[test]
    fn the_access_list_door_refuses_a_non_dict_entry() {
        Python::attach(|py| {
            let empty_entry = PyDict::new(py);
            let list = PyList::new(py, [&empty_entry]).expect("list");
            let err = parse_access_list(&list).expect_err("refused");
            assert!(
                err.to_string().contains("missing 'address'"),
                "a dict that is not an entry names its missing field: {err}"
            );

            for not_a_row in [
                pyo3::types::PyString::new(py, "").into_any(),
                pyo3::types::PyBytes::new(py, &[]).into_any(),
            ] {
                let list = PyList::new(py, [&not_a_row]).expect("list");
                let err = parse_access_list(&list).expect_err("refused");
                assert!(
                    err.to_string()
                        .contains("must be {address, storageKeys} dicts"),
                    "the refusal names the row shape: {err}"
                );
                assert!(
                    err.is_instance_of::<PyValueError>(py),
                    "the refusal is the door's ValueError: {err}"
                );
            }
        });
    }

    /// One prefix, EXACTLY: the access list this seam signs carries the slot the
    /// caller spelled, or the batch is refused. `trim_start_matches("0x")`
    /// strips every repeat, so a `0x0x…` storage key decoded as though it were
    /// well-formed and the signed list carried a slot the caller never named —
    /// silently, on the submission path, while the payload door's hex fields
    /// (the same one-prefix rule) refuse it.
    #[test]
    fn the_access_list_door_accepts_exactly_one_prefix() {
        let expected = alloy::primitives::B256::from(
            <[u8; 32]>::try_from(
                alloy::hex::decode(KEY_BODY)
                    .expect("32 bytes of hex")
                    .as_slice(),
            )
            .expect("32 bytes"),
        );
        // The accepted spellings are the ones the alloy decoders strip
        // themselves — one prefix, either case — so the door's rule and the
        // parser beneath it cannot disagree about case.
        for accepted in [
            format!("0x{KEY_BODY}"),
            KEY_BODY.to_string(),
            format!("0X{KEY_BODY}"),
            format!("0x{}", KEY_BODY.to_uppercase()),
        ] {
            let list = decode_one_key(&accepted).expect("one prefix or none decodes");
            assert_eq!(list.0[0].storage_keys, vec![expected], "{accepted}");
        }

        for refused in [
            format!("0x0x{KEY_BODY}"),
            format!("0X0X{KEY_BODY}"),
            format!("0x{}", &KEY_BODY[2..]),
            format!("0x{}", &KEY_BODY[1..]),
            "0xzz".to_string(),
        ] {
            let err = decode_one_key(&refused)
                .expect_err("a second prefix, a short word and a non-hex body are malformed");
            assert!(
                err.to_string().contains("Invalid storage key"),
                "the refusal names the key: {refused}: {err}"
            );
        }

        let err = decode_one_key(&format!("0x0x{KEY_BODY}"))
            .expect_err("a second prefix is malformed, not a key to trim");
        Python::attach(|py| {
            assert!(
                err.is_instance_of::<PyValueError>(py),
                "the refusal is a ValueError, the door's one refusal type: {err}"
            );
        });
    }
}
