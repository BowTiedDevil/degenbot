//! The path-composition policy's Python door.
//!
//! The rule set — hop bounds, the touched-token denylist/allowlist, the
//! duplicate-pool guard, the liquidity floor — lives in the core
//! (`CrawlPathPolicy` evaluated over a `PathCompositionView`). This module is
//! the ADAPTER: it turns a driver's hop facts into that view, parses the
//! policy dictionary into the core's value, and renders the core's typed
//! refusal as the dict the Python `PathRejectedError` family is built from. It
//! evaluates no rule of its own.
//!
//! Two doors share the one policy parse: the crawl's configuration
//! (`crawl_path_policy_from_python`) names the liquidity proxy the core reads
//! from registered state, while a standalone evaluator's driver supplies each
//! hop's reading itself (a caller-supplied extractor cannot cross the seam).

use alloy::primitives::{Address, U256};
use degenbot_bot::crawl::{
    touched_tokens, CrawlPathPolicy, DenyWhy, DuplicatePoolPolicy, HopBounds, HopComposition,
    LiquidityFloor, LiquidityProxy, LiquidityReading, PathCompositionView, PathPolicyVerdict,
    PolicyRefusal, PoolIdentityTag, TokenFilter,
};
use degenbot_pools::RegisteredPoolFamily;
use pyo3::exceptions::{PyRuntimeError, PyValueError};
use pyo3::types::{PyDict, PyList};

use super::crawl::config_addresses_in;
use crate::prelude::*;

/// Who answers each hop's liquidity reading for the policy's floor.
#[derive(Clone, Copy, PartialEq, Eq)]
enum FloorReadings {
    /// The core reads the policy's named proxy from registered state (the
    /// crawl's own composition).
    State,
    /// The driver supplies each hop's reading (a caller-supplied extractor).
    Driver,
}

/// The core's path-composition policy, from the crawl configuration's policy
/// dictionary.
///
/// # Errors
///
/// `ValueError` naming the rule that cannot be translated (a malformed token
/// address, an unknown proxy, a non-integer bound).
pub(crate) fn crawl_path_policy_from_python(value: &Bound<'_, PyAny>) -> PyResult<CrawlPathPolicy> {
    path_policy_from_python(value, "begin_crawl", FloorReadings::State)
}

/// Parse a driver's policy dictionary into the core's policy value.
///
/// `label` names the caller in every refusal, because two doors admit the same
/// dictionary shape: the crawl's configuration and a standalone evaluator.
fn path_policy_from_python(
    value: &Bound<'_, PyAny>,
    label: &str,
    readings: FloorReadings,
) -> PyResult<CrawlPathPolicy> {
    let policy = value
        .cast::<PyDict>()
        .map_err(|_| PyValueError::new_err(format!("{label}: `policy` must be a dict")))?;
    let optional = |key: &str| -> PyResult<Option<Bound<'_, PyAny>>> {
        Ok(policy.get_item(key)?.filter(|value| !value.is_none()))
    };

    let hop_bounds = HopBounds {
        min: optional("min_hops")?
            .map(|value| value.extract::<usize>())
            .transpose()?
            .unwrap_or(1),
        max: optional("max_hops")?
            .map(|value| value.extract::<usize>())
            .transpose()?,
    };
    let deny = match optional("disallowed_tokens")? {
        Some(value) => config_addresses_in(label, &value, "policy.disallowed_tokens")?
            .into_iter()
            .collect(),
        None => std::collections::BTreeSet::new(),
    };
    let allow = match optional("allowed_tokens")? {
        Some(value) => Some(
            config_addresses_in(label, &value, "policy.allowed_tokens")?
                .into_iter()
                .collect(),
        ),
        None => None,
    };
    let duplicate_pools = if optional("reject_duplicate_pools")?
        .map(|value| value.extract::<bool>())
        .transpose()?
        .unwrap_or(true)
    {
        DuplicatePoolPolicy::Reject
    } else {
        DuplicatePoolPolicy::Allow
    };
    let min_liquidity = match optional("min_liquidity")? {
        Some(value) => Some(u256_from_python(&value).map_err(|_| {
            PyValueError::new_err(format!("{label}: policy.min_liquidity is not an integer"))
        })?),
        None => None,
    };
    let liquidity_floor = match min_liquidity.filter(|min| !min.is_zero()) {
        Some(min) => {
            let proxy = match readings {
                FloorReadings::State => Some(
                    match optional("liquidity_proxy")?
                        .map(|proxy| proxy.extract::<String>())
                        .transpose()?
                        .as_deref()
                    {
                        Some("reserve_sum") => LiquidityProxy::ReserveSum,
                        Some("active_liquidity") => LiquidityProxy::ActiveLiquidity,
                        Some(other) => {
                            return Err(PyValueError::new_err(format!(
                                "{label}: policy.liquidity_proxy `{other}` is not a proxy the \
                             core evaluates (reserve_sum, active_liquidity)"
                            )));
                        }
                        None => {
                            return Err(PyValueError::new_err(format!(
                                "{label}: policy.min_liquidity needs policy.liquidity_proxy (the \
                             callable `liquidity_of` cannot cross the seam)"
                            )));
                        }
                    },
                ),
                FloorReadings::Driver => None,
            };
            Some(LiquidityFloor { min, proxy })
        }
        None => None,
    };
    Ok(CrawlPathPolicy {
        hop_bounds,
        tokens: TokenFilter { deny, allow },
        duplicate_pools,
        liquidity_floor,
    })
}

/// A path composition as a driver supplies it, evaluated by the core.
///
/// Build one from hop facts and ask it twice: the touched tokens a path exposes
/// and the policy verdict over them. Both answers are the core's
/// (`CrawlPathPolicy`, `touched_tokens`), so a driver never evaluates a
/// composition rule itself.
#[pyclass(name = "PathCompositionView", module = "degenbot._ffi")]
pub struct PyPathCompositionView {
    view: PathCompositionView,
}

#[pymethods]
impl PyPathCompositionView {
    /// Build the view from hop facts, in hop order.
    ///
    /// Each hop is a dict naming its registered pool id, its registration
    /// family tag, its duplicate-guard identity (`address` for the
    /// address-keyed families, `v4_pool_id` for a V4 pool), its
    /// `zero_for_one` orientation with the pool's `token0`/`token1` wire
    /// spellings, and its `liquidity` reading (or None, which is a
    /// [`LiquidityReading::Missing`] reading a configured floor refuses).
    ///
    /// # Errors
    ///
    /// `ValueError` naming the first fact a hop is missing or spells outside
    /// the vocabulary the core admits.
    #[staticmethod]
    fn from_hops(hops: &Bound<'_, PyAny>) -> PyResult<Self> {
        let hops = hops
            .cast::<PyList>()
            .map_err(|_| PyValueError::new_err("PathCompositionView: `hops` must be a list"))?;
        let mut composed = Vec::with_capacity(hops.len());
        for (index, hop) in hops.iter().enumerate() {
            composed.push(hop_from_python(&hop, index)?);
        }
        Ok(Self {
            view: PathCompositionView { hops: composed },
        })
    }

    /// The ordered, de-duplicated tokens this path touches — the core's
    /// `touched_tokens`: the input token, then each hop's output, first
    /// occurrence winning.
    fn touched_tokens(&self) -> Vec<String> {
        touched_tokens(&self.view)
            .into_iter()
            .map(|token| token.to_string())
            .collect()
    }

    /// Evaluate the policy over this view.
    ///
    /// Returns None when the path passes every enabled rule, or the core's
    /// refusal rendered as a dict keyed by `kind` (`hop-count-insufficient`,
    /// `hop-count-exceeded`, `token-denylisted`, `duplicate-pool`,
    /// `insufficient-liquidity`, `liquidity-unmeasured`) with that rule's own
    /// payload.
    ///
    /// # Errors
    ///
    /// `ValueError` when the policy dictionary cannot be parsed.
    fn evaluate<'py>(
        &self,
        py: Python<'py>,
        policy: &Bound<'py, PyAny>,
    ) -> PyResult<Option<Bound<'py, PyDict>>> {
        let policy = path_policy_from_python(
            policy,
            "PathCompositionView.evaluate",
            FloorReadings::Driver,
        )?;
        match policy.evaluate(&self.view) {
            PathPolicyVerdict::Admit => Ok(None),
            PathPolicyVerdict::Deny { refusal } => refusal_dict(py, &refusal).map(Some),
        }
    }
}

/// One hop's composition facts, from the driver's dict.
fn hop_from_python(hop: &Bound<'_, PyAny>, index: usize) -> PyResult<HopComposition> {
    let facts = hop.cast::<PyDict>().map_err(|_| {
        PyValueError::new_err(format!("PathCompositionView: hop {index} must be a dict"))
    })?;
    let optional = |key: &str| -> PyResult<Option<Bound<'_, PyAny>>> {
        Ok(facts.get_item(key)?.filter(|value| !value.is_none()))
    };
    let required = |key: &str| -> PyResult<Bound<'_, PyAny>> {
        optional(key)?.ok_or_else(|| {
            PyValueError::new_err(format!("PathCompositionView: hop {index} names no `{key}`"))
        })
    };

    let pool_id = required("pool_id")?.extract::<u64>().map_err(|_| {
        PyValueError::new_err(format!(
            "PathCompositionView: hop {index}.pool_id is not an id"
        ))
    })?;
    let family_tag = required("family")?.extract::<String>().map_err(|_| {
        PyValueError::new_err(format!(
            "PathCompositionView: hop {index}.family is not a family tag"
        ))
    })?;
    let family = RegisteredPoolFamily::from_tag(&family_tag).ok_or_else(|| {
        PyValueError::new_err(format!(
            "PathCompositionView: hop {index}.family `{family_tag}` is not a registration family"
        ))
    })?;
    let identity = if family == RegisteredPoolFamily::V4 {
        let pool_id_hex = required("v4_pool_id")?.extract::<String>().map_err(|_| {
            PyValueError::new_err(format!(
                "PathCompositionView: hop {index}.v4_pool_id is not a hex pool id"
            ))
        })?;
        PoolIdentityTag::V4(parse_pool_id_hex(&pool_id_hex, index)?)
    } else {
        PoolIdentityTag::Address(hop_token(&required("address")?, index, "address")?)
    };
    let zero_for_one = required("zero_for_one")?.extract::<bool>().map_err(|_| {
        PyValueError::new_err(format!(
            "PathCompositionView: hop {index}.zero_for_one is not a bool"
        ))
    })?;
    let token0 = hop_token(&required("token0")?, index, "token0")?;
    let token1 = hop_token(&required("token1")?, index, "token1")?;
    let (token_in, token_out) = if zero_for_one {
        (token0, token1)
    } else {
        (token1, token0)
    };
    let liquidity = match optional("liquidity")? {
        Some(value) => LiquidityReading::Measured(u256_from_python(&value).map_err(|_| {
            PyValueError::new_err(format!(
                "PathCompositionView: hop {index}.liquidity is not an integer"
            ))
        })?),
        None => LiquidityReading::Missing,
    };

    Ok(HopComposition {
        pool_id,
        family,
        identity,
        zero_for_one,
        token_in,
        token_out,
        liquidity,
    })
}

/// One hop's wire token spelling.
///
/// A native leg's spelling IS its protocol's sentinel (a V4 `address(0)`
/// currency), so this parse is deliberately the plain one: the sentinel refusal
/// belongs to policy INPUTS, never to the tokens a hop actually swaps (ADR-097
/// D1).
fn hop_token(value: &Bound<'_, PyAny>, index: usize, field: &str) -> PyResult<Address> {
    let text = value.extract::<String>().map_err(|_| {
        PyValueError::new_err(format!(
            "PathCompositionView: hop {index}.{field} is not an address"
        ))
    })?;
    text.parse::<Address>().map_err(|_| {
        PyValueError::new_err(format!(
            "PathCompositionView: hop {index}.{field}: `{text}` is not an address"
        ))
    })
}

/// A V4 pool id's 32 bytes, from its hex spelling.
fn parse_pool_id_hex(text: &str, index: usize) -> PyResult<[u8; 32]> {
    let bytes = alloy::hex::decode(text).map_err(|_| {
        PyValueError::new_err(format!(
            "PathCompositionView: hop {index}.v4_pool_id `{text}` is not hex"
        ))
    })?;
    <[u8; 32]>::try_from(bytes.as_slice()).map_err(|_| {
        PyValueError::new_err(format!(
            "PathCompositionView: hop {index}.v4_pool_id `{text}` is not a 32-byte pool id"
        ))
    })
}

/// A Python integer as the core's 256-bit value.
fn u256_from_python(value: &Bound<'_, PyAny>) -> PyResult<U256> {
    let text = value.str()?.to_string();
    u256_python_text(&text)
}

/// Parse a Python integer's string repr as a `U256` in ruint's `FromStr`
/// domain (no trimming): a `0x`/`0X` prefix selects hex, `0o`/`0O` octal,
/// `0b`/`0B` binary, and anything else is decimal. A digit-free body is
/// refused even though ruint would read "" as zero and skip `_` separators.
fn u256_python_text(text: &str) -> PyResult<U256> {
    degenbot_core::hex_utils::parse_prefixed_quantity::<U256>(text)
        .map_err(|_| PyValueError::new_err(format!("`{text}` is not a 256-bit value")))
}

#[cfg(test)]
#[expect(clippy::unwrap_used)]
mod u256_text_tests {
    use super::u256_python_text;

    /// The empty-body family at the path-composition u256 door: "" (the empty string), `"  "`,
    /// `"0x"` and `"0X"` refuse instead of fabricating zero.
    #[test]
    fn the_u256_door_refuses_empty_bodies_in_every_spelling() {
        for text in ["", "  ", "0x", "0X", "0x  ", " 0X "] {
            assert!(
                u256_python_text(text).is_err(),
                "{text:?} must refuse an empty body"
            );
        }
        assert_eq!(
            u256_python_text("12345").unwrap(),
            alloy::primitives::U256::from(12_345u64)
        );

        // The domain is the old bare `text.parse::<U256>()` one — ruint's
        // `FromStr` (0x hex, 0o octal, 0b binary, else DECIMAL) with NO trim.
        for (text, expected) in [("0x10", 16u64), ("0o10", 8), ("0b10", 2), ("10", 10)] {
            assert_eq!(
                u256_python_text(text).unwrap(),
                alloy::primitives::U256::from(expected),
                "{text:?}"
            );
        }
        for text in [" 1 ", "1 ", " 1"] {
            assert!(
                u256_python_text(text).is_err(),
                "{text:?} must refuse a padded body"
            );
        }
    }
}

/// The core's typed refusal, rendered as the dict the Python exception family
/// is built from.
fn refusal_dict<'py>(py: Python<'py>, refusal: &PolicyRefusal) -> PyResult<Bound<'py, PyDict>> {
    let dict = PyDict::new(py);
    match refusal {
        PolicyRefusal::HopCountInsufficient { hops, min } => {
            dict.set_item("kind", "hop-count-insufficient")?;
            dict.set_item("hops", *hops)?;
            dict.set_item("min", *min)?;
        }
        PolicyRefusal::HopCountExceeded { hops, max } => {
            dict.set_item("kind", "hop-count-exceeded")?;
            dict.set_item("hops", *hops)?;
            dict.set_item("max", *max)?;
        }
        PolicyRefusal::TokenDenylisted { token, why } => {
            dict.set_item("kind", "token-denylisted")?;
            dict.set_item("token", token.to_string())?;
            dict.set_item(
                "why",
                match why {
                    DenyWhy::Denylisted => "denylisted",
                    DenyWhy::NotAllowlisted => "not-allowlisted",
                },
            )?;
        }
        PolicyRefusal::DuplicatePool { pool } => {
            dict.set_item("kind", "duplicate-pool")?;
            match pool {
                PoolIdentityTag::Address(address) => {
                    dict.set_item("address", address.to_string())?;
                }
                PoolIdentityTag::V4(pool_id) => {
                    dict.set_item("v4_pool_id", format!("0x{}", alloy::hex::encode(pool_id)))?;
                }
            }
        }
        PolicyRefusal::InsufficientLiquidity {
            pool_id,
            liquidity,
            min,
        } => {
            dict.set_item("kind", "insufficient-liquidity")?;
            dict.set_item("pool_id", *pool_id)?;
            dict.set_item("liquidity", liquidity.to_string())?;
            dict.set_item("min", min.to_string())?;
        }
        PolicyRefusal::LiquidityUnmeasured { pool_id } => {
            dict.set_item("kind", "liquidity-unmeasured")?;
            dict.set_item("pool_id", *pool_id)?;
        }
        PolicyRefusal::Oracle { detail } => {
            return Err(PyRuntimeError::new_err(format!(
                "PathCompositionView.evaluate: a data policy answered a foreign verdict: {detail}"
            )));
        }
    }
    Ok(dict)
}

#[cfg(all(test, feature = "auto-initialize"))]
mod tests {
    //! The path-composition door's own parse rule: a V4 pool id is bytes32 hex
    //! carrying at most ONE `0x` prefix.

    #![expect(clippy::expect_used)]

    use super::*;

    /// A V4 pool id as BARE hex — what one `0x` prefix, or none, must decode to.
    const POOL_ID_BODY: &str = "4f88f7c99022eace4740c6898f59ce6a2e798a1e64ce54589720b7153eb224a7";

    /// A one-hop V4 composition in the dict shape a Python driver supplies.
    fn view_for(pool_id_hex: &str) -> PyResult<PathCompositionView> {
        Python::attach(|py| {
            let hop = PyDict::new(py);
            hop.set_item("pool_id", 7u64)?;
            hop.set_item("family", "v4")?;
            hop.set_item("v4_pool_id", pool_id_hex)?;
            hop.set_item("zero_for_one", true)?;
            hop.set_item("token0", "0x0000000000000000000000000000000000000011")?;
            hop.set_item("token1", "0x0000000000000000000000000000000000000022")?;
            let hops = PyList::new(py, [hop])?;
            PyPathCompositionView::from_hops(hops.as_any()).map(|view| view.view)
        })
    }

    /// One prefix, EXACTLY: `alloy::hex::decode` already tolerates one, so a
    /// manual `strip_prefix("0x")` in front of it read the malformed `0x0x…` as
    /// the valid id it trims into — a pool identity the driver never spelled.
    #[test]
    fn the_v4_pool_id_door_accepts_exactly_one_prefix() {
        let prefixed = view_for(&format!("0x{POOL_ID_BODY}")).expect("one prefix decodes");
        let bare = view_for(POOL_ID_BODY).expect("no prefix decodes");
        assert_eq!(
            bare.hops.first().expect("one hop").identity,
            prefixed.hops.first().expect("one hop").identity,
            "both accepted spellings name one pool"
        );

        let err = view_for(&format!("0x0x{POOL_ID_BODY}"))
            .expect_err("a second prefix is malformed, not an id to trim");
        assert!(err.to_string().contains("is not hex"), "{err}");
    }
}
