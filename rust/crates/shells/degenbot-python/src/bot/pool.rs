//! `PyLiquidityPool` — thin Python handle over a `pool_id` key into `BotState`.
//!
//! Shares the same `Arc<StateLock<BotState>>` as the owning `PyBot` (one
//! Rust-owned `BotState`, many thin Python handles). Part of the Polars-inspired
//! three-layer topology — see `docs/adr/ADR-005-polars-inspired-three-layer-architecture.md`.
//!
//! Owns no state — property reads and calculation calls cross `PyO3` on every
//! access, locking the shared `BotState` for reading.

use crate::bot::token::{PyErc20Token, PyNativeToken};

use crate::prelude::*;
use alloy::primitives::{Address, I256, U256};
use degenbot_pools::BalancerWeightedPoolIdentity;
use degenbot_pools::NATIVE_SENTINEL_ALL_ES;
use degenbot_pools::{BalancerStablePoolIdentity, BalancerStablePoolState};
use degenbot_pools::{CurveDataProvider, CurveDataProviderError};
use degenbot_pools::{CurvePoolIdentity, CurvePoolState};
use degenbot_pools::{PoolEntry, RegisteredPoolFamily};
use hashbrown::HashMap;
use std::sync::Arc;

use pyo3::types::{PyBytes, PyDict, PyList, PySet, PyTuple};

use crate::bot::errmap::{
    encode_swap_failed, exact_output_family_gap, hooked_pool_approximation, pool_unregistered,
    swap_family_gap, swap_fetch_exhausted, swap_fetch_failed, swap_math_in_overflow,
    swap_math_overflow, swap_not_computable, swap_unknown_pool,
};
use degenbot_bot::bot_core::{
    calculate_tokens_in, calculate_tokens_in_for_pair, calculate_tokens_out,
    calculate_tokens_out_for_pair, calculate_tokens_out_with_fetch, curve_data_provider,
    encode_swap, pool_family, simulate_mainline, simulate_override_with_fetch, RefreshError,
    RefreshOutcome, SwapOpError,
};
use degenbot_pools::TickInfo;
use degenbot_substrate::state_lock::StateLock;
use degenbot_substrate::swap_simulation::{
    Caveats, OverrideOutcome, OverrideState, ReservePairSwapOutcome, SwapOutcome, SwapRead,
    SwapRequest,
};

use super::narrow_reserve;
#[cfg(test)]
use degenbot_core::fee::fee_ratio;
use degenbot_substrate::{BotState, CurveInputsError};

/// Which side of a pair-keyed family's identity a token read names.
#[derive(Clone, Copy)]
enum PairSide {
    Token0,
    Token1,
}

/// `PyO3` adapter wrapping a Python fetch-word callable as a
/// [`TickWordSource`].
/// The callable is `fetcher(word: int, block: int) ->
/// dict[int, tuple[int, int, int]] | None`. It must RETURN the fetched tick data
/// (writing it back would re-enter the state lock the caller holds) — the Rust
/// loop merges the returned [`FetchedTickWord`] itself. See [`PyLiquidityPool::calculate_tokens_out_with_fetch`].
#[derive(Debug)]
struct PyTickWordSource {
    callback: pyo3::Py<pyo3::PyAny>,
}

/// Wrap a Python callable as a stored `Arc<dyn TickWordSource>` for
/// registration-time storage on `V3PoolState`/`V4PoolState` (ADR-006 I/O trait
/// object). The callable signature is `fetcher(word, block) -> dict | None`.
pub(crate) fn make_tick_fetcher(
    callback: pyo3::Py<pyo3::PyAny>,
) -> std::sync::Arc<dyn degenbot_pools::TickWordSource> {
    std::sync::Arc::new(PyTickWordSource { callback })
}

/// Construct a Chain-arm tick-word source from a `PyBotIo`'s native alloy
/// provider, if present, routing the Chain arm through the pure-Rust
/// [`degenbot_rpc::AlloyTickWordSource`].
/// Returns `None` when the `PyBotIo` has no native alloy provider (legacy
/// Python test doubles) → the caller passes `chain=None` to the assemble helper,
/// preserving the current (no-Chain-arm) behavior.
/// The returned `Arc<dyn TickWordSource>` is `Send + Sync` + holds no GIL
/// state — the full choreography (bitmap decode, bit enumeration, per-tick
/// `eth_call`) runs in pure Rust under `py.detach`, no per-RPC GIL re-entry.
#[must_use]
pub(crate) fn make_tick_bootstrap_rpc(
    io: &crate::bot::py_bot_io::PyBotIo,
) -> Option<std::sync::Arc<dyn degenbot_pools::TickWordSource>> {
    io.alloy_provider().map(|provider| {
        std::sync::Arc::new(degenbot_rpc::AlloyTickWordSource::new(provider))
            as std::sync::Arc<dyn degenbot_pools::TickWordSource>
    })
}

impl degenbot_pools::TickWordSource for PyTickWordSource {
    fn fetch_tick_word(
        &self,
        _key: &degenbot_pools::TickWordKey,
        word: i32,
        block: u64,
    ) -> Result<Option<degenbot_pools::FetchedTickWord>, degenbot_pools::TickWordFetchError> {
        use degenbot_pools::{FetchedTickWord, TickWordFetchError};
        Python::attach(|py| {
            let result = self
                .callback
                .call1(py, (word, block))
                .map_err(|_| TickWordFetchError::FetchFailed)?;
            // `None` or `{}` → empty word (known, no initialized ticks).
            let bound = result.bind(py);
            if bound.is_none() {
                return Ok(Some(FetchedTickWord {
                    bitmap: None,
                    word,
                    ticks: HashMap::new(),
                }));
            }
            // The seed boundary owns the arity, the `U128` narrowing, and the
            // malformed-container error.
            let ticks = TickData::from_py(bound).map_err(|_| TickWordFetchError::FetchFailed)?;
            Ok(Some(FetchedTickWord {
                bitmap: None,
                word,
                ticks,
            }))
        })
    }
}

/// `PyO3` adapter wrapping a Python rate-provider callable (or any object
/// exposing `get_rates(block_identifier) -> tuple[int, ...]`) as a stored
/// `Arc<dyn BalancerRateProvider>` for registration-time storage on
/// `BalancerStablePoolState`.
/// The callable signature is `get_rates(block_identifier: int | None) ->
/// tuple[int, ...]` (one rate per token, `1e18` for tokens without a rate
/// provider). Mirrors [`PyTickWordSource`]'s GIL re-entry discipline: the
/// provider re-enters via `Python::attach`, holds no `BotState` lock across
/// the call, and returns the rates for the caller to merge.
#[derive(Debug)]
pub(crate) struct PyBalancerRateProvider {
    callback: pyo3::Py<pyo3::PyAny>,
}

/// Wrap a Python rate-provider object as a stored
/// `Arc<dyn BalancerRateProvider>`.
#[must_use]
pub fn make_balancer_rate_provider(
    callback: pyo3::Py<pyo3::PyAny>,
) -> Arc<dyn degenbot_pools::BalancerRateProvider> {
    Arc::new(PyBalancerRateProvider { callback })
}

impl degenbot_pools::BalancerRateProvider for PyBalancerRateProvider {
    fn get_rates(
        &self,
        block_identifier: Option<u64>,
    ) -> Result<Vec<alloy::primitives::U256>, degenbot_pools::RateProviderError> {
        use degenbot_pools::RateProviderError;
        pyo3::Python::attach(|py| {
            let py_none = pyo3::types::PyNone::get(py);
            let result = match block_identifier {
                Some(b) => self
                    .callback
                    .call_method1(py, "get_rates", (b,))
                    .map_err(|_| RateProviderError::FetchFailed),
                None => self
                    .callback
                    .call_method1(py, "get_rates", (py_none,))
                    .map_err(|_| RateProviderError::FetchFailed),
            }?;
            // The length check stays the caller's (it knows the token count);
            // the SHAPE is this door's, because an iterable that yields nothing
            // reads downstream as a pool with no tokens.
            per_token_ints(result.bind(py), || RateProviderError::FetchFailed)
        })
    }
}

/// `PyO3` adapter wrapping a Python `CurveDataProvider` as a stored
/// `Arc<dyn CurveDataProvider>` (ADR-005 I/O trait object). Each read
/// re-enters via `Python::attach` and calls the matching Python method by
/// name; the return is converted to the Rust type. Caching stays in the
/// Python `PerBlockCache` / the adapter — the trait is the *read* interface.
#[derive(Debug)]
pub(crate) struct PyCurveDataProvider {
    callback: pyo3::Py<pyo3::PyAny>,
}

/// Wrap a Python `CurveDataProvider` object as a stored
/// `Arc<dyn CurveDataProvider>` for registration-time storage on
/// `CurvePoolState`.
#[must_use]
pub fn make_curve_data_provider(
    callback: pyo3::Py<pyo3::PyAny>,
) -> Arc<dyn degenbot_pools::CurveDataProvider> {
    Arc::new(PyCurveDataProvider { callback })
}

impl degenbot_pools::CurveDataProvider for PyCurveDataProvider {
    fn block_number(&self) -> Result<u64, degenbot_pools::CurveDataProviderError> {
        use degenbot_pools::CurveDataProviderError;
        pyo3::Python::attach(|py| {
            let result = self
                .callback
                .call_method0(py, "block_number")
                .map_err(|_| CurveDataProviderError::FetchFailed)?;
            let v: u64 = result
                .extract(py)
                .map_err(|_| CurveDataProviderError::FetchFailed)?;
            Ok(v)
        })
    }

    fn block_timestamp(
        &self,
        block_number: u64,
    ) -> Result<u64, degenbot_pools::CurveDataProviderError> {
        use degenbot_pools::CurveDataProviderError;
        pyo3::Python::attach(|py| {
            let result = self
                .callback
                .call_method1(py, "block_timestamp", (block_number,))
                .map_err(|_| CurveDataProviderError::FetchFailed)?;
            let v: u64 = result
                .extract(py)
                .map_err(|_| CurveDataProviderError::FetchFailed)?;
            Ok(v)
        })
    }

    fn token_balance(
        &self,
        token_address: alloy::primitives::Address,
        holder_address: alloy::primitives::Address,
        block_number: u64,
    ) -> Result<alloy::primitives::U256, degenbot_pools::CurveDataProviderError> {
        use degenbot_pools::CurveDataProviderError;
        pyo3::Python::attach(|py| {
            let tok = address_utils::address_to_checksum_string(&token_address);
            let holder = address_utils::address_to_checksum_string(&holder_address);
            let result = self
                .callback
                .call_method1(py, "token_balance", (tok, holder, block_number))
                .map_err(|_| CurveDataProviderError::FetchFailed)?;
            let v: u128 = result
                .extract(py)
                .map_err(|_| CurveDataProviderError::FetchFailed)?;
            Ok(alloy::primitives::U256::from(v))
        })
    }

    fn token_total_supply(
        &self,
        token_address: alloy::primitives::Address,
        block_number: u64,
    ) -> Result<alloy::primitives::U256, degenbot_pools::CurveDataProviderError> {
        use degenbot_pools::CurveDataProviderError;
        pyo3::Python::attach(|py| {
            let tok = address_utils::address_to_checksum_string(&token_address);
            let result = self
                .callback
                .call_method1(py, "token_total_supply", (tok, block_number))
                .map_err(|_| CurveDataProviderError::FetchFailed)?;
            let v: u128 = result
                .extract(py)
                .map_err(|_| CurveDataProviderError::FetchFailed)?;
            Ok(alloy::primitives::U256::from(v))
        })
    }

    fn lending_rates(
        &self,
        block_number: u64,
    ) -> Result<Vec<alloy::primitives::U256>, degenbot_pools::CurveDataProviderError> {
        self.read_u256_vec("lending_rates", block_number)
    }

    fn invariant_d(
        &self,
        block_number: u64,
    ) -> Result<alloy::primitives::U256, degenbot_pools::CurveDataProviderError> {
        // The Python provider's method name is `d`; only the Rust trait method
        // carries the referent.
        self.read_u256("d", block_number)
    }

    fn gamma(
        &self,
        block_number: u64,
    ) -> Result<alloy::primitives::U256, degenbot_pools::CurveDataProviderError> {
        self.read_u256("gamma", block_number)
    }

    fn price_scale(
        &self,
        block_number: u64,
    ) -> Result<Vec<alloy::primitives::U256>, degenbot_pools::CurveDataProviderError> {
        self.read_u256_vec("price_scale", block_number)
    }

    fn admin_balances(
        &self,
        block_number: u64,
    ) -> Result<Vec<alloy::primitives::U256>, degenbot_pools::CurveDataProviderError> {
        self.read_u256_vec("admin_balances", block_number)
    }

    fn redemption_price(
        &self,
        block_number: u64,
    ) -> Result<alloy::primitives::U256, degenbot_pools::CurveDataProviderError> {
        self.read_u256("redemption_price", block_number)
    }

    fn base_cache_updated(
        &self,
        block_number: u64,
    ) -> Result<u64, degenbot_pools::CurveDataProviderError> {
        use degenbot_pools::CurveDataProviderError;
        pyo3::Python::attach(|py| {
            let result = self
                .callback
                .call_method1(py, "base_cache_updated", (block_number,))
                .map_err(|_| CurveDataProviderError::FetchFailed)?;
            let v: u64 = result
                .extract(py)
                .map_err(|_| CurveDataProviderError::FetchFailed)?;
            Ok(v)
        })
    }

    fn base_virtual_price(
        &self,
        block_number: u64,
    ) -> Result<alloy::primitives::U256, degenbot_pools::CurveDataProviderError> {
        self.read_u256("base_virtual_price", block_number)
    }

    fn virtual_price(
        &self,
        block_number: u64,
    ) -> Result<alloy::primitives::U256, degenbot_pools::CurveDataProviderError> {
        self.read_u256("virtual_price", block_number)
    }
}

impl PyCurveDataProvider {
    /// Call a `(&self, block_number) -> int` Python method → `U256`.
    fn read_u256(
        &self,
        method: &str,
        block_number: u64,
    ) -> Result<alloy::primitives::U256, degenbot_pools::CurveDataProviderError> {
        use degenbot_pools::CurveDataProviderError;
        pyo3::Python::attach(|py| {
            let result = self
                .callback
                .call_method1(py, method, (block_number,))
                .map_err(|_| CurveDataProviderError::FetchFailed)?;
            let v: u128 = result
                .extract(py)
                .map_err(|_| CurveDataProviderError::FetchFailed)?;
            Ok(alloy::primitives::U256::from(v))
        })
    }

    /// Call a `(&self, block_number) -> list[int] | tuple[int, ...]` Python method
    /// → `Vec<U256>`.
    fn read_u256_vec(
        &self,
        method: &str,
        block_number: u64,
    ) -> Result<Vec<alloy::primitives::U256>, degenbot_pools::CurveDataProviderError> {
        use degenbot_pools::CurveDataProviderError;
        pyo3::Python::attach(|py| {
            let result = self
                .callback
                .call_method1(py, method, (block_number,))
                .map_err(|_| CurveDataProviderError::FetchFailed)?;
            per_token_ints(result.bind(py), || CurveDataProviderError::FetchFailed)
        })
    }
}

/// Build a `degenbot.exceptions.arbitrage.NoLiquidity(message=..)` for a
/// core-reported zero-balance metapool refusal. The class stays owned by the
/// Python exceptions module; an import failure means a broken install, so it
/// surfaces directly.
fn curve_no_liquidity_error(py: Python<'_>, message: &str) -> PyErr {
    let exc_type = py
        .import("degenbot.exceptions.arbitrage")
        .and_then(|module| module.getattr("NoLiquidity"));
    match exc_type {
        Ok(exc_type) => {
            let kwargs = PyDict::new(py);
            let _ = kwargs.set_item("message", message);
            match exc_type.call((), Some(&kwargs)) {
                Ok(exc) => PyErr::from_value(exc),
                Err(err) => err,
            }
        }
        Err(err) => err,
    }
}

/// The per-token integers a Python provider returns, from a LIST or TUPLE.
///
/// The provider traits name ordered per-token vectors (rates, lending rates,
/// price scales). A list and a tuple both spell one; a dict, a string, and bytes
/// iterate to nothing, so reading them would report a zero-length return — a
/// pool with no tokens — for a fetch the provider never completed.
fn per_token_ints<E>(
    value: &Bound<'_, PyAny>,
    refuse: impl Fn() -> E,
) -> Result<Vec<alloy::primitives::U256>, E> {
    let items: Vec<Bound<'_, PyAny>> = if let Ok(list) = value.cast::<PyList>() {
        list.iter().collect()
    } else if let Ok(tuple) = value.cast::<pyo3::types::PyTuple>() {
        tuple.iter().collect()
    } else {
        return Err(refuse());
    };
    items
        .into_iter()
        .map(|item| {
            let v: u128 = item.extract().map_err(|_| refuse())?;
            Ok(alloy::primitives::U256::from(v))
        })
        .collect::<Result<Vec<_>, _>>()
}

/// A thin Python handle to a pool registered in `BotState`.
/// Does not own any state — all data lives in Rust inside `BotState`.
#[pyclass(name = "Pool", module = "degenbot._ffi")]
pub struct PyLiquidityPool {
    core: Arc<StateLock<BotState>>,
    pool_id: u64,
    chain_id: u64,
}

impl PyLiquidityPool {
    /// Mechanical lock-freedom probe: the caller thread holds the GIL; the
    /// `BotState` WRITE is required free. `try_write` is instant and
    /// non-blocking - safe at any depth (it never parks).
    #[must_use]
    pub fn state_write_is_free(&self) -> bool {
        self.core
            .try_write_at(degenbot_substrate::state_lock::LockSite::Python)
            .is_some()
    }

    /// Create a new thin pool handle.
    pub(crate) const fn new(core: Arc<StateLock<BotState>>, pool_id: u64, chain_id: u64) -> Self {
        Self {
            core,
            pool_id,
            chain_id,
        }
    }

    /// Sanctioned `BotState` read access for pymethod code (the
    /// GIL/`BotState` inversion class): the guard is acquired INSIDE
    /// `py.detach`. Same invariant contract as `PyBot::with_state` — see the
    /// doc comment there.
    fn with_state<T>(&self, py: Python<'_>, f: impl FnOnce(&BotState) -> T + Send) -> T
    where
        T: Send,
    {
        py.detach(|| {
            // T1-scan-exempt: sanctioned accessor — guard inside py.detach by definition.
            let guard = self
                .core
                .read_at(degenbot_substrate::state_lock::LockSite::Python);
            f(&guard)
        })
    }

    /// Sanctioned `BotState` write access — see [`Self::with_state`].
    fn with_state_mut<T>(&self, py: Python<'_>, f: impl FnOnce(&mut BotState) -> T + Send) -> T
    where
        T: Send,
    {
        py.detach(move || {
            // T1-scan-exempt: sanctioned accessor — guard inside py.detach by definition.
            let mut guard = self
                .core
                .write_at(degenbot_substrate::state_lock::LockSite::Python);
            f(&mut guard)
        })
    }

    /// The registered family tag for this handle's pool id.
    /// Raises `ValueError` when the id is not registered: a handle is built
    /// from a registered pool, so an unknown id is a family gap, never an
    /// `""` sentinel a caller could mistake for a missing field.
    pub(crate) fn family_of(&self, py: Python<'_>) -> PyResult<&'static str> {
        let core = self.core.clone();
        let family = py.detach(move || pool_family(&core, self.pool_id));
        family.ok_or_else(|| pool_unregistered(self.pool_id))
    }

    /// The registered family of this handle's pool id, typed — the dispatch
    /// key every family-dependent getter matches on.
    ///
    /// Raises the same unregistered-pool refusal as [`Self::family_of`]: an id
    /// with no registration has no family to dispatch on, so it can never
    /// answer a not-applicable sentinel.
    fn registered_family_of(&self, py: Python<'_>) -> PyResult<RegisteredPoolFamily> {
        self.with_state(py, |core| core.registered_family(self.pool_id))
            .ok_or_else(|| pool_unregistered(self.pool_id))
    }

    /// Refuse an unregistered id — the guard every family-neutral accessor
    /// answers through, so a vanished registration can never read as that
    /// accessor's not-applicable sentinel.
    fn require_registered(&self, py: Python<'_>) -> PyResult<()> {
        self.registered_family_of(py).map(|_| ())
    }

    /// An identity address read off the arm `T` proves, rendered as EIP-55
    /// hex.
    fn checksummed_identity<T>(
        &self,
        py: Python<'_>,
        read: impl FnOnce(&T) -> Address + Send,
    ) -> PyResult<String>
    where
        T: degenbot_pools::PoolEntrySlice,
    {
        self.require_slice::<T, _>(py, move |identity| {
            address_utils::address_to_checksum_string(&read(identity))
        })
    }

    /// The companion token handle for one side of a pair-keyed family's
    /// identity, or `None` for a family whose identity holds a token SET
    /// instead of a pair (and when the token is not registered in the shared
    /// `BotState`).
    ///
    /// V4's `address(0)` currency is that protocol's private spelling of the
    /// native asset: translated here, at the V4 identity read, and nowhere
    /// else (ADR-097 D3).
    fn pair_token(&self, py: Python<'_>, side: PairSide) -> PyResult<Option<Py<PyAny>>> {
        let family = self.registered_family_of(py)?;
        let token_addr = match (family, side) {
            (RegisteredPoolFamily::V2, PairSide::Token0) => {
                self.require_slice::<degenbot_pools::V2PoolIdentity, _>(py, |i| i.token0)?
            }
            (RegisteredPoolFamily::V2, PairSide::Token1) => {
                self.require_slice::<degenbot_pools::V2PoolIdentity, _>(py, |i| i.token1)?
            }
            (RegisteredPoolFamily::V3, PairSide::Token0) => {
                self.require_slice::<degenbot_pools::V3PoolIdentity, _>(py, |i| i.token0)?
            }
            (RegisteredPoolFamily::V3, PairSide::Token1) => {
                self.require_slice::<degenbot_pools::V3PoolIdentity, _>(py, |i| i.token1)?
            }
            (RegisteredPoolFamily::V4, PairSide::Token0) => self
                .require_slice::<degenbot_pools::V4PoolIdentity, _>(py, |i| i.pool_key.currency0)?,
            (RegisteredPoolFamily::V4, PairSide::Token1) => self
                .require_slice::<degenbot_pools::V4PoolIdentity, _>(py, |i| i.pool_key.currency1)?,
            (RegisteredPoolFamily::AerodromeV2, PairSide::Token0) => {
                self.require_slice::<degenbot_pools::AerodromeV2PoolIdentity, _>(py, |i| i.token0)?
            }
            (RegisteredPoolFamily::AerodromeV2, PairSide::Token1) => {
                self.require_slice::<degenbot_pools::AerodromeV2PoolIdentity, _>(py, |i| i.token1)?
            }
            // Not applicable: the multi-token families carry a token set on
            // their identity, so there is no pair side to answer.
            (
                RegisteredPoolFamily::Curve
                | RegisteredPoolFamily::BalancerWeighted
                | RegisteredPoolFamily::BalancerStable,
                _,
            ) => return Ok(None),
        };
        let slot = if family == RegisteredPoolFamily::V4 && token_addr.is_zero() {
            TokenSlot::Native
        } else if self.with_state(py, |core| core.has_token(&token_addr)) {
            TokenSlot::Erc20(token_addr)
        } else {
            return Ok(None);
        };
        token_slot_object(py, &self.core, self.chain_id, slot).map(Some)
    }

    /// Read one registered state slice and map it through `f`, refusing with the
    /// unregistered-pool error when the slice is absent.
    ///
    /// An arm accessor proves the family before handing out its view, but the
    /// slice lookup reruns under this guard: an unregistration can land between
    /// the two, and a vanished registration must not answer a sentinel a caller
    /// could read as live state.
    fn require_slice<T, U>(&self, py: Python<'_>, f: impl FnOnce(&T) -> U + Send) -> PyResult<U>
    where
        T: degenbot_pools::PoolEntrySlice,
        U: Send,
    {
        let pool_id = self.pool_id;
        self.with_state(py, |core| core.pool_slice::<T>(pool_id).map(f))
            .ok_or_else(|| pool_unregistered(pool_id))
    }

    /// This handle narrowed to one family arm, or the arm's refusal.
    ///
    /// The family is the registration's typed discriminator, so a family the
    /// union does not arm cannot reach a view at all: the arm's methods read
    /// their own slices instead of re-checking the family and answering a
    /// wrong-family sentinel.
    fn narrowed(&self, py: Python<'_>, arm: RegisteredPoolFamily) -> PyResult<Self> {
        let family = self
            .with_state(py, |core| core.registered_family(self.pool_id))
            .ok_or_else(|| pool_unregistered(self.pool_id))?;
        if family != arm {
            return Err(pyo3::exceptions::PyValueError::new_err(format!(
                "pool is not a {} pool",
                arm.tag()
            )));
        }
        Ok(Self::new(
            Arc::clone(&self.core),
            self.pool_id,
            self.chain_id,
        ))
    }

    /// Shared override-sim inner: marshall the hypothetical state for the pool's
    /// REGISTERED family, then drive the gate's override door. The dispatch IS
    /// the registration's, so a wrong-family override cannot be constructed
    /// here — the state variant names the family.
    fn sim_override_inner(
        &self,
        py: Python<'_>,
        zero_for_one: bool,
        amount_specified: I256,
        block: u64,
        override_state: &Bound<'_, PyAny>,
        sqrt_price_limit_x96: Option<&Bound<'_, PyAny>>,
    ) -> PyResult<Option<OverrideOutcome>> {
        let sqrt_price_limit = match sqrt_price_limit_x96 {
            Some(v) if !v.is_none() => Some(crate::conversion::alloy::extract_python_u256(v)?),
            _ => None,
        };
        let state = self.override_state_of(py, override_state)?;
        let mut over = degenbot_substrate::swap_simulation::OverrideSwap {
            pool_id: self.pool_id,
            request: SwapRequest {
                zero_for_one,
                amount_specified,
                sqrt_price_limit,
            },
            state,
        };
        let core = self.core.clone();
        Ok(py.detach(move || simulate_override_with_fetch(&core, &mut over, block)))
    }

    /// Read the pool's hypothetical state off the Python per-family pool-state
    /// object — dispatched by the pool's REGISTERED family. Immutable params
    /// (fees, tick spacing, Camelot decimal scales) are NEVER sent: the core
    /// borrows them from the registration.
    fn override_state_of(
        &self,
        py: Python<'_>,
        override_state: &Bound<'_, PyAny>,
    ) -> PyResult<OverrideState> {
        let to_u256 = crate::conversion::alloy::extract_python_u256;
        Ok(match self.registered_family_of(py)? {
            // Reserve-pair: the caller's view of the pair, narrowed to the
            // on-chain `uint112` width at this ingestion seam.
            RegisteredPoolFamily::V2 | RegisteredPoolFamily::AerodromeV2 => {
                OverrideState::ReservePair {
                    reserves_token0: narrow_reserve(
                        to_u256(&override_state.getattr("reserves_token0")?)?,
                        "reserves_token0",
                    )?,
                    reserves_token1: narrow_reserve(
                        to_u256(&override_state.getattr("reserves_token1")?)?,
                        "reserves_token1",
                    )?,
                }
            }
            // Concentrated liquidity: the hypothetical scalars + tick rows.
            RegisteredPoolFamily::V3 | RegisteredPoolFamily::V4 => {
                let liquidity = u128::try_from(to_u256(&override_state.getattr("liquidity")?)?)
                    .map_err(|_| {
                        pyo3::exceptions::PyOverflowError::new_err(
                            "override_liquidity must fit in u128",
                        )
                    })?;
                let tick =
                    i32::try_from(override_state.getattr("tick")?.extract::<i64>().map_err(
                        |_| pyo3::exceptions::PyTypeError::new_err("override_tick must be an int"),
                    )?)
                    .map_err(|_| {
                        pyo3::exceptions::PyOverflowError::new_err("override_tick must fit in i32")
                    })?;
                OverrideState::ConcentratedLiquidity {
                    sqrt_price_x96: to_u256(&override_state.getattr("sqrt_price_x96")?)?,
                    liquidity,
                    tick,
                    tick_data: TickData::from_py_liquidity_rows(
                        &override_state.getattr("tick_data")?,
                    )?,
                }
            }
            // Balance vector: the caller's view of the balances. Those
            // families answer override reads through their own pair doors
            // (`curve().get_dy` / `calculate_tokens_out_for_pair`), which carry
            // the balances as data.
            RegisteredPoolFamily::Curve
            | RegisteredPoolFamily::BalancerWeighted
            | RegisteredPoolFamily::BalancerStable => {
                let balances = override_state.getattr("balances")?;
                let balances = balances.cast::<pyo3::types::PyList>().map_err(|_| {
                    pyo3::exceptions::PyTypeError::new_err(
                        "override_state.balances must be a list[int]",
                    )
                })?;
                OverrideState::BalanceVector {
                    balances: crate::bot::extract_u256_list(balances)?,
                }
            }
        })
    }

    /// The engine registration index this handle references.
    #[must_use]
    pub const fn id(&self) -> u64 {
        self.pool_id
    }
}

#[pymethods]
impl PyLiquidityPool {
    /// The engine's own identifier for this pool — the registration index
    /// this handle references.
    #[getter]
    #[expect(clippy::missing_const_for_fn)]
    fn engine_pool_id(&self) -> u64 {
        self.pool_id
    }

    /// Structural family discriminator — total over the registered families,
    /// so a family added to the vocabulary is a compile error here rather than
    /// an unsupported-structure refusal at runtime.
    fn structure(&self, py: Python<'_>) -> PyResult<String> {
        Ok(match self.registered_family_of(py)? {
            RegisteredPoolFamily::V2 | RegisteredPoolFamily::AerodromeV2 => "reserve_pair",
            RegisteredPoolFamily::V3 | RegisteredPoolFamily::V4 => "concentrated_liquidity",
            RegisteredPoolFamily::Curve
            | RegisteredPoolFamily::BalancerWeighted
            | RegisteredPoolFamily::BalancerStable => "balance_vector",
        }
        .to_string())
    }

    /// Structural identity and concrete variant discriminator.
    fn identity(&self, py: Python<'_>) -> PyResult<(String, Option<String>)> {
        Ok(match self.registered_family_of(py)? {
            RegisteredPoolFamily::V2 => {
                ("reserve_pair".to_string(), Some("uniswap_v2".to_string()))
            }
            RegisteredPoolFamily::AerodromeV2 => (
                "reserve_pair".to_string(),
                Some(if self.aerodrome_stable(py)? {
                    "aerodrome_v2_stable".to_string()
                } else {
                    "aerodrome_v2_volatile".to_string()
                }),
            ),
            RegisteredPoolFamily::V3 => (
                "concentrated_liquidity".to_string(),
                Some("uniswap_v3".to_string()),
            ),
            RegisteredPoolFamily::V4 => (
                "concentrated_liquidity".to_string(),
                Some("uniswap_v4".to_string()),
            ),
            RegisteredPoolFamily::Curve => {
                ("balance_vector".to_string(), Some("curve".to_string()))
            }
            RegisteredPoolFamily::BalancerWeighted => (
                "balance_vector".to_string(),
                Some("balancer_weighted".to_string()),
            ),
            RegisteredPoolFamily::BalancerStable => (
                "balance_vector".to_string(),
                Some("balancer_stable".to_string()),
            ),
        })
    }

    /// Resolved DEX deployment name, or ``None`` for an unknown deployment.
    #[getter]
    fn dex_name(&self, py: Python<'_>) -> Option<String> {
        self.with_state(py, |core| {
            let entry = core.pool_entry(self.pool_id)?;
            let pool = degenbot_pools::Pool::new(entry, self.chain_id);
            pool.identity().dex().map(|name| name.as_str().to_string())
        })
    }

    /// Calculate the output token amount for a given input amount.
    /// Surfaces the on-chain-equivalent revert: when the constant-
    /// product / concentrated liquidity swap math overflows a `uint256` intermediate (mirroring
    /// on-chain `getAmountOut` `SafeMath` revert), this raises `ValueError` so the
    /// Python companion can translate it to a domain `LiquidityPoolError`.
    /// Every failure raises: only a successfully computed zero returns `0`, so
    /// a V3/V4 sparse-map miss is a typed refusal, not a zero quote. Callers
    /// wanting the missing word fetched and the read retried use
    /// [`calculate_tokens_out_with_fetch`][Self::calculate_tokens_out_with_fetch].
    /// Raises:
    ///     `ValueError`: If the request cannot be priced — the swap-math
    ///         overflow / not-computable on-chain-revert class, an unregistered
    ///         pool, an unsupported family, or a sparse-map miss whose word
    ///         recovery failed or was exhausted.
    #[pyo3(signature = (zero_for_one, amount_in))]
    fn calculate_tokens_out(
        &self,
        py: Python<'_>,
        zero_for_one: bool,
        amount_in: &Bound<'_, PyAny>,
    ) -> PyResult<Py<PyAny>> {
        let amount = crate::conversion::alloy::extract_python_u256(amount_in)?;
        let core = self.core.clone();
        let result =
            py.detach(move || calculate_tokens_out(&core, self.pool_id, zero_for_one, amount));
        match result {
            Ok(out) => {
                let bound = crate::conversion::alloy::u256_to_py(py, &out)?;
                Ok(bound.unbind())
            }
            // The not-computable class keeps its historical overflow surface
            // on the exact-input ops (one `ValueError` text, two typed causes).
            Err(SwapOpError::AmountOverflow | SwapOpError::NotComputable) => {
                Err(swap_math_overflow())
            }
            Err(SwapOpError::UnknownPool { pool_id }) => Err(swap_unknown_pool(pool_id)),
            Err(SwapOpError::UnsupportedFamily { pool_id, family }) => {
                Err(swap_family_gap(pool_id, family))
            }
            Err(SwapOpError::FetchFailed { word }) => {
                Err(swap_fetch_failed("calculate_tokens_out", word))
            }
            Err(SwapOpError::FetchExhausted { word }) => {
                Err(swap_fetch_exhausted("calculate_tokens_out", word))
            }
        }
    }

    /// Calculate the output for an explicit token pair (N-token pools).
    /// The weighted engine's math reads only the in/out pair, so any index
    /// selection of an N-token pool is the same 2-token computation. Surfaced
    /// for the standalone-driver `MultiTokenSwapCalculation` protocol — the
    /// seat engine's hop universe stays the token0/1 pair.
    /// Raises:
    ///     `ValueError`: On out-of-range/equal indices, the on-chain
    ///         `MAX_IN_RATIO` breach, or a uint256 intermediate overflow (the
    ///         same on-chain-parity contracts as [`calculate_tokens_out`]).
    #[pyo3(signature = (index_in, index_out, amount_in, override_balances=None, override_scaling_factors=None))]
    fn calculate_tokens_out_for_pair(
        &self,
        py: Python<'_>,
        index_in: usize,
        index_out: usize,
        amount_in: &Bound<'_, PyAny>,
        override_balances: Option<Vec<Bound<'_, PyAny>>>,
        override_scaling_factors: Option<Vec<Bound<'_, PyAny>>>,
    ) -> PyResult<Py<PyAny>> {
        let to_u256 = |v: &Bound<'_, PyAny>| crate::conversion::alloy::extract_python_u256(v);
        let override_balances = match override_balances {
            Some(list) => {
                let mut parsed = Vec::with_capacity(list.len());
                for item in &list {
                    parsed.push(to_u256(item)?);
                }
                Some(parsed)
            }
            None => None,
        };
        let override_scaling_factors = match override_scaling_factors {
            Some(list) => {
                let mut parsed = Vec::with_capacity(list.len());
                for item in &list {
                    parsed.push(to_u256(item)?);
                }
                Some(parsed)
            }
            None => None,
        };
        let amount = crate::conversion::alloy::extract_python_u256(amount_in)?;
        let core = self.core.clone();
        let outcome = py.detach(move || {
            calculate_tokens_out_for_pair(
                &core,
                self.pool_id,
                index_in,
                index_out,
                amount,
                override_balances.as_deref(),
                override_scaling_factors.as_deref(),
            )
        });
        match outcome {
            Some(out) => {
                let bound = crate::conversion::alloy::u256_to_py(py, &out)?;
                Ok(bound.unbind())
            }
            None => Err(swap_math_overflow()),
        }
    }

    /// Calculate the required input for an explicit token pair (N-token pools).
    /// The standalone-driver companion for the balanced `GIVEN_OUT` protocol arm
    /// (see `calculate_tokens_out_for_pair`): the weighted/stable math reads only
    /// the in/out pair of the registered identity.
    /// Raises:
    ///     `ValueError`: On out-of-range/equal indices, the on-chain `MAX_OUT_RATIO`
    ///         breach, or a uint256 intermediate overflow (the same
    ///         on-chain-parity contracts as [`calculate_tokens_out`]).
    #[pyo3(signature = (index_in, index_out, amount_out, override_balances=None, override_scaling_factors=None))]
    fn calculate_tokens_in_for_pair(
        &self,
        py: Python<'_>,
        index_in: usize,
        index_out: usize,
        amount_out: &Bound<'_, PyAny>,
        override_balances: Option<Vec<Bound<'_, PyAny>>>,
        override_scaling_factors: Option<Vec<Bound<'_, PyAny>>>,
    ) -> PyResult<Py<PyAny>> {
        let override_balances = match override_balances {
            Some(list) => {
                let mut parsed = Vec::with_capacity(list.len());
                for item in &list {
                    parsed.push(crate::conversion::alloy::extract_python_u256(item)?);
                }
                Some(parsed)
            }
            None => None,
        };
        let override_scaling_factors = match override_scaling_factors {
            Some(list) => {
                let mut parsed = Vec::with_capacity(list.len());
                for item in &list {
                    parsed.push(crate::conversion::alloy::extract_python_u256(item)?);
                }
                Some(parsed)
            }
            None => None,
        };
        let amount = crate::conversion::alloy::extract_python_u256(amount_out)?;
        let core = self.core.clone();
        let outcome = py.detach(move || {
            calculate_tokens_in_for_pair(
                &core,
                self.pool_id,
                index_in,
                index_out,
                amount,
                override_balances.as_deref(),
                override_scaling_factors.as_deref(),
            )
        });
        match outcome {
            Some(out) => {
                let bound = crate::conversion::alloy::u256_to_py(py, &out)?;
                Ok(bound.unbind())
            }
            None => Err(swap_math_in_overflow()),
        }
    }

    /// Calculate the required input token amount for a given output amount.
    /// Every failure raises: only a successfully computed zero returns `0`.
    /// Raises:
    ///     `ValueError`: If the request cannot be priced — the request-amount
    ///         overflow, the not-computable class (overdraw, exhausted range,
    ///         or a non-computable invariant), an unregistered pool, the
    ///         exact-output family gap, or a sparse-map miss whose word
    ///         recovery failed or was exhausted.
    #[pyo3(signature = (zero_for_one, amount_out))]
    fn calculate_tokens_in(
        &self,
        py: Python<'_>,
        zero_for_one: bool,
        amount_out: &Bound<'_, PyAny>,
    ) -> PyResult<Py<PyAny>> {
        let amount = crate::conversion::alloy::extract_python_u256(amount_out)?;
        let core = self.core.clone();
        let result =
            py.detach(move || calculate_tokens_in(&core, self.pool_id, zero_for_one, amount));
        match result {
            Ok(out) => {
                let bound = crate::conversion::alloy::u256_to_py(py, &out)?;
                Ok(bound.unbind())
            }
            Err(SwapOpError::AmountOverflow) => Err(swap_math_overflow()),
            Err(SwapOpError::NotComputable) => Err(swap_not_computable("calculate_tokens_in")),
            Err(SwapOpError::UnknownPool { pool_id }) => Err(swap_unknown_pool(pool_id)),
            // A registered family with no exact-output path is a typed gap.
            Err(SwapOpError::UnsupportedFamily { pool_id, family }) => Err(
                exact_output_family_gap("calculate_tokens_in", pool_id, family),
            ),
            Err(SwapOpError::FetchFailed { word }) => {
                Err(swap_fetch_failed("calculate_tokens_in", word))
            }
            Err(SwapOpError::FetchExhausted { word }) => {
                Err(swap_fetch_exhausted("calculate_tokens_in", word))
            }
        }
    }

    /// Fetch+retry exact-input swap for sparse V3/V4 pools.
    /// Like [`calculate_tokens_out`][Self::calculate_tokens_out], but on a
    /// sparse tick-map miss it calls `fetcher(word, block)` to fetch the
    /// missing word's tick data, merges it, and retries (dedup-protected — a
    /// repeated miss on a word refuses) — the missing-liquidity-data loop,
    /// driven from the Rust calc path.
    /// `fetcher` is a Python callable
    /// `fetcher(word: int, block: int) -> dict[int, tuple[int, int, int]] | None`.
    /// It MUST return the fetched tick data mapping tick →
    /// `(liquidity_gross, liquidity_net, block)`; returning `None` or `{}` marks
    /// the word known with no initialized ticks (an all-zero bitmap word).
    /// The fetcher MUST NOT write back into the pool (the Rust loop merges the
    /// returned data itself) — doing so would re-enter the `BotState` write
    /// lock this call holds and deadlock.
    /// Raises:
    ///     `ValueError`: If the request cannot be priced — the swap-math
    ///         overflow / not-computable on-chain-revert class, an unregistered
    ///         pool, an unsupported family, or a word recovery that failed or
    ///         was exhausted. Only a successfully computed zero returns `0`.
    #[pyo3(signature = (zero_for_one, amount_in, block))]
    fn calculate_tokens_out_with_fetch(
        &self,
        py: Python<'_>,
        zero_for_one: bool,
        amount_in: &Bound<'_, PyAny>,
        block: u64,
    ) -> PyResult<Py<PyAny>> {
        let amount = crate::conversion::alloy::extract_python_u256(amount_in)?;
        let core = self.core.clone();
        let result = py.detach(move || {
            calculate_tokens_out_with_fetch(&core, self.pool_id, zero_for_one, amount, block)
        });
        match result {
            Ok(out) => {
                let bound = crate::conversion::alloy::u256_to_py(py, &out)?;
                Ok(bound.unbind())
            }
            // The not-computable class keeps its historical overflow surface
            // on the exact-input ops (one `ValueError` text, two typed causes).
            Err(SwapOpError::AmountOverflow | SwapOpError::NotComputable) => {
                Err(swap_math_overflow())
            }
            Err(SwapOpError::UnknownPool { pool_id }) => Err(swap_unknown_pool(pool_id)),
            Err(SwapOpError::UnsupportedFamily { pool_id, family }) => {
                Err(swap_family_gap(pool_id, family))
            }
            Err(SwapOpError::FetchFailed { word }) => {
                Err(swap_fetch_failed("calculate_tokens_out_with_fetch", word))
            }
            Err(SwapOpError::FetchExhausted { word }) => Err(swap_fetch_exhausted(
                "calculate_tokens_out_with_fetch",
                word,
            )),
        }
    }

    /// THE swap-simulation seam (ADR-037): one verb behind every "what would
    /// this swap do against current pool state" read. `amount_specified` is
    /// signed user-perspective (negative = exact input, positive = exact
    /// output). Returns a typed read dict — `status` is `computed` (with
    /// signed per-token deltas in the deposited-`+`/sent-`-` convention, the
    /// end state, and `specified_met`); otherwise the typed
    /// `SwapRefusalKind` for the refusal (`NotComputable`, `FetchFailed`, or
    /// `FetchExhausted`) — a refusal RAISES the typed `SwapRefused`, whose
    /// `kind` / `word` / `amount` attributes are the verdict. `block` is the
    /// fetch context for sparse-miss recovery: it defaults to this handle's
    /// own `update_block`, so the plain current-state read names no block, and
    /// a caller passes one only for a historical read whose context differs
    /// from the handle's current stamp. Pass `override_state` (this pool's own
    /// pool-state object) to simulate against a hypothetical: the shell
    /// marshalls the state for the pool's REGISTERED family, so a reserve-pair
    /// read carries `reserves_token0` / `reserves_token1` (POST-swap) where a
    /// concentrated-liquidity read carries the end `sqrt_price_x96` /
    /// `liquidity` / `tick`.
    #[pyo3(signature = (zero_for_one, amount_specified, block=None, sqrt_price_limit_x96=None, override_state=None))]
    fn simulate(
        &self,
        py: Python<'_>,
        zero_for_one: bool,
        amount_specified: &Bound<'_, PyAny>,
        block: Option<u64>,
        sqrt_price_limit_x96: Option<&Bound<'_, PyAny>>,
        override_state: Option<&Bound<'_, PyAny>>,
    ) -> PyResult<PySwapRead> {
        let amount_specified = extract_signed_amount(amount_specified)?;
        // `None` resolves to this handle's own freshness stamp, so the plain
        // current-state read names no block: the echo a caller would pass is
        // the value the seam would resolve anyway, one pymethod round-trip
        // later. An explicit block is the historical read — the fetch context
        // that genuinely differs from the handle's current stamp.
        let block = match block {
            Some(block) => block,
            None => match self.with_state(py, |core| {
                core.pool_entry(self.pool_id).map(PoolEntry::update_block)
            }) {
                Some(block) => block,
                // An unregistered id has no current block to resolve; its
                // refusal is explicit here, never a sentinel `0` that a later
                // core read could mistake for a historical block.
                None => return Err(swap_unknown_pool(self.pool_id)),
            },
        };
        if let Some(state) = override_state.filter(|s| !s.is_none()) {
            let outcome = self.sim_override_inner(
                py,
                zero_for_one,
                amount_specified,
                block,
                state,
                sqrt_price_limit_x96,
            )?;
            return match outcome {
                Some(OverrideOutcome::ConcentratedLiquidity(o)) => cl_swap_read(
                    zero_for_one,
                    amount_specified,
                    o.amount0,
                    o.amount1,
                    (o.sqrt_price_x96, o.liquidity, o.tick),
                ),
                Some(OverrideOutcome::ReservePair(o)) => rp_swap_read(zero_for_one, &o),
                // The request the hypothetical could not meet, signed: the
                // negative arm is the exact-input side.
                None => Err(swap_refused_err(
                    py,
                    PySwapRefusalKind::NotComputable,
                    None,
                    Some(amount_specified),
                )),
            };
        }
        let request = SwapRequest {
            zero_for_one,
            amount_specified,
            sqrt_price_limit: match sqrt_price_limit_x96 {
                Some(v) if !v.is_none() => Some(crate::conversion::alloy::extract_python_u256(v)?),
                _ => None,
            },
        };
        let core = self.core.clone();
        let read = py.detach(move || simulate_mainline(&core, self.pool_id, &request, block));
        match read {
            SwapRead::Computed(SwapOutcome::V3(o) | SwapOutcome::V4(o)) => {
                if o.caveats.contains(Caveats::HOOKED_POOL) {
                    return Err(hooked_pool_approximation(
                        o.consumed,
                        o.delivered.into_raw(),
                    ));
                }
                let (amount0, amount1) = o.raw_token_amounts(zero_for_one);
                cl_swap_read(
                    zero_for_one,
                    amount_specified,
                    amount0,
                    amount1,
                    (o.end_sqrt_price_x96, o.end_liquidity, o.end_tick),
                )
            }
            // The mainline route is concentrated-liquidity-only by contract:
            // a reserve-pair payload here would be the route's bug, never a
            // computable read. Both the verdict and the refusal cross as
            // NotComputable.
            SwapRead::Computed(_) | SwapRead::NotComputable => Err(swap_refused_err(
                py,
                PySwapRefusalKind::NotComputable,
                None,
                Some(amount_specified),
            )),
            // The fetch arms carry only the stalled word: the walk never
            // answered for the amount, so the refusal does not pretend to.
            SwapRead::FetchFailed { word } => Err(swap_refused_err(
                py,
                PySwapRefusalKind::FetchFailed,
                Some(word),
                None,
            )),
            SwapRead::FetchExhausted { word } => Err(swap_refused_err(
                py,
                PySwapRefusalKind::FetchExhausted,
                Some(word),
                None,
            )),
            SwapRead::UnsupportedFamily { pool_id, family } => {
                Err(swap_family_gap(pool_id, family))
            }
            SwapRead::UnknownPool { pool_id } => Err(swap_unknown_pool(pool_id)),
        }
    }

    #[pyo3(signature = (zero_for_one, amount_out, recipient))]
    fn encode_swap(
        &self,
        py: Python<'_>,
        zero_for_one: bool,
        amount_out: &Bound<'_, PyAny>,
        recipient: &str,
    ) -> PyResult<Option<(String, String, u64)>> {
        let amount = crate::conversion::alloy::extract_python_u256(amount_out)?;
        let recip = match recipient.parse() {
            Ok(addr) => addr,
            Err(e) => {
                return Err(pyo3::exceptions::PyValueError::new_err(format!(
                    "Invalid address '{recipient}': {e}"
                )));
            }
        };

        let core = self.core.clone();
        let result =
            py.detach(move || encode_swap(&core, self.pool_id, zero_for_one, amount, recip));

        match result {
            Ok(Some(call)) => Ok(Some((
                format!("{:#x}", call.to),
                alloy::hex::encode_prefixed(&call.data),
                call.value.to::<u64>(),
            ))),
            // The Python handle's own `encode_swap` resolves its pool id at
            // construction, so an unregistered id keeps the `None` not-found
            // contract.
            Ok(None) => Ok(None),
            Err(e) => Err(encode_swap_failed(&e.to_string())),
        }
    }

    // These getters read the shared `BotState` under a read guard, off the
    // registered identity slice, so the Python companion's `from_handle` can
    // be self-describing.

    /// Pool contract address (EIP-55 checksummed hex), read off the registered
    /// family's identity. Empty string only for V4, whose identity is its
    /// (`PoolManager`, `pool_id`) key rather than a pool address — its contract
    /// answers from `pool_manager_address`. Raises if the id is not registered.
    #[getter]
    fn address(&self, py: Python<'_>) -> PyResult<String> {
        Ok(match self.registered_family_of(py)? {
            RegisteredPoolFamily::V2 => {
                self.checksummed_identity::<degenbot_pools::V2PoolIdentity>(py, |i| i.address)?
            }
            RegisteredPoolFamily::V3 => {
                self.checksummed_identity::<degenbot_pools::V3PoolIdentity>(py, |i| i.address)?
            }
            // Not applicable: a V4 pool is named by its manager and 32-byte
            // pool id, so its identity carries no pool address.
            RegisteredPoolFamily::V4 => String::new(),
            RegisteredPoolFamily::AerodromeV2 => self
                .checksummed_identity::<degenbot_pools::AerodromeV2PoolIdentity>(py, |i| {
                    i.address
                })?,
            RegisteredPoolFamily::Curve => {
                self.checksummed_identity::<degenbot_pools::CurvePoolIdentity>(py, |i| i.address)?
            }
            RegisteredPoolFamily::BalancerWeighted => {
                self.checksummed_identity::<degenbot_pools::BalancerWeightedPoolIdentity>(
                    py,
                    |i| i.address,
                )?
            }
            RegisteredPoolFamily::BalancerStable => {
                self.checksummed_identity::<degenbot_pools::BalancerStablePoolIdentity>(py, |i| {
                    i.address
                })?
            }
        })
    }

    /// Token0 contract address (EIP-55 checksummed hex). Empty string when the
    /// registered family has no token0 field; raises if the id is not
    /// registered.
    #[getter]
    fn token0_address(&self, py: Python<'_>) -> PyResult<String> {
        Ok(self.token_addresses(py)?.0)
    }

    /// Token1 contract address (EIP-55 checksummed hex). Empty string when the
    /// registered family has no token1 field; raises if the id is not
    /// registered.
    #[getter]
    fn token1_address(&self, py: Python<'_>) -> PyResult<String> {
        Ok(self.token_addresses(py)?.1)
    }

    /// The pair-keyed family's token pair, checksummed hex — the ONE read the
    /// `token0_address`/`token1_address` getters and the seam's
    /// identity-parity guard share. The multi-token families answer `("", "")`:
    /// they carry no token0/token1 field (their set rides the registered
    /// tokens), so there is no pair to answer.
    pub(crate) fn token_addresses(&self, py: Python<'_>) -> PyResult<(String, String)> {
        let pair = match self.registered_family_of(py)? {
            RegisteredPoolFamily::V2 => self
                .require_slice::<degenbot_pools::V2PoolIdentity, _>(py, |i| (i.token0, i.token1))?,
            RegisteredPoolFamily::V3 => self
                .require_slice::<degenbot_pools::V3PoolIdentity, _>(py, |i| (i.token0, i.token1))?,
            RegisteredPoolFamily::V4 => self
                .require_slice::<degenbot_pools::V4PoolIdentity, _>(py, |i| {
                    (i.pool_key.currency0, i.pool_key.currency1)
                })?,
            RegisteredPoolFamily::AerodromeV2 => self
                .require_slice::<degenbot_pools::AerodromeV2PoolIdentity, _>(py, |i| {
                    (i.token0, i.token1)
                })?,
            // Not applicable: the multi-token families carry a token set on
            // their identity, never a token0/token1 pair.
            RegisteredPoolFamily::Curve
            | RegisteredPoolFamily::BalancerWeighted
            | RegisteredPoolFamily::BalancerStable => return Ok((String::new(), String::new())),
        };
        Ok((
            address_utils::address_to_checksum_string(&pair.0),
            address_utils::address_to_checksum_string(&pair.1),
        ))
    }

    /// Factory contract address (EIP-55 checksummed hex). Empty string for a
    /// family whose identity carries no factory field — V4 registers through
    /// its `PoolManager`, and the Curve / Balancer rows name a data provider or
    /// the Vault instead. Raises if the id is not registered.
    #[getter]
    fn factory(&self, py: Python<'_>) -> PyResult<String> {
        Ok(match self.registered_family_of(py)? {
            RegisteredPoolFamily::V2 => {
                self.checksummed_identity::<degenbot_pools::V2PoolIdentity>(py, |i| i.factory)?
            }
            RegisteredPoolFamily::V3 => {
                self.checksummed_identity::<degenbot_pools::V3PoolIdentity>(py, |i| i.factory)?
            }
            RegisteredPoolFamily::AerodromeV2 => self
                .checksummed_identity::<degenbot_pools::AerodromeV2PoolIdentity>(py, |i| {
                    i.factory
                })?,
            // Not applicable: V4 registers through its PoolManager, and the
            // Curve / Balancer identities carry no factory field — the
            // per-family key sits in their own arm views.
            RegisteredPoolFamily::V4
            | RegisteredPoolFamily::Curve
            | RegisteredPoolFamily::BalancerWeighted
            | RegisteredPoolFamily::BalancerStable => String::new(),
        })
    }

    /// The CREATE2 deployer this pool's address was verified against.
    /// The JSON row's `deployer` (or the factory for ``null``), resolved at
    /// registration. Empty string for a family whose identity carries no
    /// deployer field — only the V2 and V3 rows resolve one — and raises if the
    /// id is not registered.
    #[getter]
    fn deployer(&self, py: Python<'_>) -> PyResult<String> {
        Ok(match self.registered_family_of(py)? {
            RegisteredPoolFamily::V2 => {
                self.checksummed_identity::<degenbot_pools::V2PoolIdentity>(py, |i| i.deployer)?
            }
            RegisteredPoolFamily::V3 => {
                self.checksummed_identity::<degenbot_pools::V3PoolIdentity>(py, |i| i.deployer)?
            }
            // Not applicable: the other families carry no CREATE2 deployer on
            // their identity, so there is none to report.
            RegisteredPoolFamily::V4
            | RegisteredPoolFamily::AerodromeV2
            | RegisteredPoolFamily::Curve
            | RegisteredPoolFamily::BalancerWeighted
            | RegisteredPoolFamily::BalancerStable => String::new(),
        })
    }

    /// The CREATE2 init code hash this pool's identity carries, resolved from
    /// its `(chain, factory)` deployment row: the row's *measured* hash — its
    /// own `init_hash`, or the init code hash of the EIP-1167 clone its
    /// `implementation_address` names (the Aerodrome rows) — or, for an
    /// unshipped `(chain, factory)`, the documented Uniswap mainnet default,
    /// which registration admits on chain 1 and the chain-0 placeholder only.
    /// A value reported for any real network is therefore always measured. V2
    /// and V3 pools carry this; other registered families return an empty
    /// string; raises if the id is not registered.
    #[getter]
    fn init_hash(&self, py: Python<'_>) -> PyResult<String> {
        Ok(match self.registered_family_of(py)? {
            RegisteredPoolFamily::V2 => self
                .require_slice::<degenbot_pools::V2PoolIdentity, _>(py, |i| {
                    format!("{:#x}", i.init_hash)
                })?,
            RegisteredPoolFamily::V3 => self
                .require_slice::<degenbot_pools::V3PoolIdentity, _>(py, |i| {
                    format!("{:#x}", i.init_hash)
                })?,
            // Not applicable: only the V2 and V3 rows resolve a CREATE2 init
            // code hash, so the other families have none to report.
            RegisteredPoolFamily::V4
            | RegisteredPoolFamily::AerodromeV2
            | RegisteredPoolFamily::Curve
            | RegisteredPoolFamily::BalancerWeighted
            | RegisteredPoolFamily::BalancerStable => String::new(),
        })
    }

    /// `token0→token1` fee parameters: `(gamma_numer, fee_denom)` — the
    /// retained post-fee fraction (e.g. `(997, 1000)` for 0.3%). `(0, 0)` if
    /// not a V2 pool.
    #[getter]
    fn fee_token0(&self, py: Python<'_>) -> PyResult<(u64, u64)> {
        self.require_registered(py)?;
        Ok(self.with_state(py, |core| {
            core.pool_slice::<degenbot_pools::V2PoolIdentity>(self.pool_id)
                .map_or_default(|s| s.fee_token0.as_pair())
        }))
    }

    /// `token1→token0` fee parameters: `(gamma_numer, fee_denom)`. `(0, 0)` if
    /// not a V2 pool.
    #[getter]
    fn fee_token1(&self, py: Python<'_>) -> PyResult<(u64, u64)> {
        self.require_registered(py)?;
        Ok(self.with_state(py, |core| {
            core.pool_slice::<degenbot_pools::V2PoolIdentity>(self.pool_id)
                .map_or_default(|s| s.fee_token1.as_pair())
        }))
    }

    /// The DEX+variant discriminator as a kebab-case string (e.g.
    /// `"uniswap-v2"`, `"camelot-v2-stable"`). Empty string when the
    /// registered family has no variant field; raises if the id is not
    /// registered.
    #[getter]
    fn variant(&self, py: Python<'_>) -> PyResult<String> {
        Ok(match self.registered_family_of(py)? {
            RegisteredPoolFamily::V2 => self
                .require_slice::<degenbot_pools::V2PoolIdentity, _>(py, |d| {
                    d.variant.as_str().to_string()
                })?,
            RegisteredPoolFamily::AerodromeV2 => self
                .require_slice::<degenbot_pools::AerodromeV2PoolIdentity, _>(py, |d| {
                    d.variant.as_str().to_string()
                })?,
            // Not applicable: this kebab-case discriminator is the reserve-pair
            // families' field; the concentrated-liquidity and balance-vector
            // identities carry their own typed variant axes instead.
            RegisteredPoolFamily::V3
            | RegisteredPoolFamily::V4
            | RegisteredPoolFamily::Curve
            | RegisteredPoolFamily::BalancerWeighted
            | RegisteredPoolFamily::BalancerStable => String::new(),
        })
    }

    /// Camelot solidly-stable strategy flag. `false` for all non-Camelot V2
    /// and for non-V2 `pool_ids`.
    #[getter]
    fn stable_swap(&self, py: Python<'_>) -> PyResult<bool> {
        self.require_registered(py)?;
        Ok(self.with_state(py, |core| {
            core.pool_slice::<degenbot_pools::V2PoolIdentity>(self.pool_id)
                .is_some_and(|d| d.stable_swap)
        }))
    }

    /// The pool-family tag for this handle's registered pool (`"v2"`,
    /// `"v3"`, `"v4"`, `"curve"`, `"balancer-weighted"`,
    /// `"balancer-stable"`). Raises if unregistered.
    /// This is the uniform family-guard primitive every `from_handle`
    /// seam asserts against — dispatches on the `PoolEntry` variant
    /// directly, so it is correct for every registered family. `variant` is
    /// the reserve-pair discriminator (V2 and `AerodromeV2`) and returns `""`
    /// for families with no string variant.
    #[getter]
    fn pool_family(&self, py: Python<'_>) -> PyResult<String> {
        Ok(self.family_of(py)?.to_string())
    }

    /// The identity standing the pool's address guard established:
    /// `"verified"` when a shipped deployment row's measured derivation
    /// reproduces the registered declaration, `"assumed"` when the documented
    /// mainnet default was admitted in its place.
    ///
    /// `None` for a family whose identity is not address-derived (V4's pool
    /// key, Curve's coin set, Balancer's Vault pool): no guard exists there, so
    /// there is no standing to name. Raises if the id is not registered, and an
    /// identity-mismatch refusal if the registered declaration no longer
    /// reproduces its own address.
    // The `Err` payload is the core's `IdentityDivergence`, whose size is that
    // crate's decision; this getter only translates it into a `PyErr`.
    #[expect(clippy::result_large_err)]
    #[getter]
    pub(crate) fn standing(&self, py: Python<'_>) -> PyResult<Option<&'static str>> {
        self.require_registered(py)?;
        let core = Arc::clone(&self.core);
        let (chain_id, pool_id) = (self.chain_id, self.pool_id);
        py.detach(move || {
            degenbot_bot::bot_core::registered_standing(
                core.as_ref(),
                chain_id,
                pool_id,
                degenbot_substrate::state_lock::LockSite::Python,
            )
        })
        .map(|standing| standing.map(degenbot_uniswap::deployments::IdentityStanding::as_str))
        .map_err(|divergence| {
            crate::bot::errmap::map_build_refusal(
                "Pool.standing",
                degenbot_bot::bot_core::RefusalKind::from_identity_divergence(None, &divergence),
            )
        })
    }

    /// Camelot integer fee scaling — the solidly-stable math's denominator,
    /// DERIVED from the identity's retained pair (the pair is the only owner).
    /// `None` for non-Camelot V2 / non-V2.
    #[getter]
    fn fee_denominator(&self, py: Python<'_>) -> PyResult<Option<u64>> {
        self.require_registered(py)?;
        Ok(self.with_state(py, |core| {
            core.pool_slice::<degenbot_pools::V2PoolIdentity>(self.pool_id)
                .and_then(|d| d.stable_swap.then(|| d.fee_token0.denominator()))
        }))
    }

    /// The resolved `DexIdentity` for this pool's registered variant, with the
    /// JSON-sourced deployer + `init_hash` merged in. `None` if
    /// not a V2 pool. The Python companion reads this to recover deployer /
    /// init-hash without taking constructor args. Protocol-const fields
    /// (fees/ABI shape) come from the variant preset; `factory`/`deployer` /
    /// `init_hash` come from the identity — the values the register entry
    /// resolved and admitted, i.e. a shipped row's measured init hash, or the
    /// mainnet default admitted for an unshipped `(chain, factory)` on chain 1
    /// and the chain-0 placeholder.
    #[getter]
    fn dex(&self, py: Python<'_>) -> PyResult<Option<crate::bot::dex_identity::PyDexIdentity>> {
        self.require_registered(py)?;
        Ok(self.with_state(py, |core| {
            let id = core.pool_slice::<degenbot_pools::V2PoolIdentity>(self.pool_id)?;
            let mut ident = degenbot_uniswap::dex_identity::preset_for_variant(id.variant);
            ident.factory = id.factory;
            ident.deployer = id.deployer;
            ident.init_hash = Some(id.init_hash);
            Some(crate::bot::dex_identity::PyDexIdentity::from_core(&ident))
        }))
    }

    // Token-recovery getters read the SAME shared BotState (ADR-006: one Bot
    // per chain owns all assets). The companion wraps these via
    // `Erc20Token.from_handle`, so the `from_handle(py_pool)` seam needs no
    // token args.

    /// Token0 companion handle: `Erc20Token`, or `NativeToken` for V4's
    /// zero-address currency. `None` when the registered family has no token
    /// field or the address is not registered in the shared `BotState`.
    fn get_token0(&self, py: Python<'_>) -> PyResult<Option<Py<PyAny>>> {
        self.pair_token(py, PairSide::Token0)
    }

    /// Token1 companion handle: `Erc20Token`, or `NativeToken` for V4's
    /// zero-address currency. `None` when the registered family has no token
    /// field or the address is not registered in the shared `BotState`.
    fn get_token1(&self, py: Python<'_>) -> PyResult<Option<Py<PyAny>>> {
        self.pair_token(py, PairSide::Token1)
    }

    /// Pool manager contract address (EIP-55 checksummed hex). Empty string if
    /// not a V4 pool.
    #[getter]
    fn pool_manager_address(&self, py: Python<'_>) -> PyResult<String> {
        self.require_registered(py)?;
        Ok(self.with_state(py, |core| {
            core.pool_slice::<degenbot_pools::V4PoolIdentity>(self.pool_id)
                .map_or_default(|i| address_utils::address_to_checksum_string(&i.pool_manager))
        }))
    }

    /// On-chain V4 pool ID (validated 32 bytes).
    ///
    /// Raises:
    ///     `ValueError`: If the handle is not a registered V4 pool.
    #[getter]
    fn pool_id<'py>(&self, py: Python<'py>) -> PyResult<Bound<'py, PyBytes>> {
        let pool_id = self.with_state(py, |core| {
            core.pool_slice::<degenbot_pools::V4PoolIdentity>(self.pool_id)
                .map(|identity| identity.pool_id)
        });
        pool_id
            .map(|pool_id| PyBytes::new(py, &pool_id))
            .ok_or_else(|| pyo3::exceptions::PyValueError::new_err("pool is not a v4 pool"))
    }

    /// Hook contract address (EIP-55 checksummed hex). Empty string if not a
    /// V4 pool.
    #[getter]
    fn hook_address(&self, py: Python<'_>) -> PyResult<String> {
        self.require_registered(py)?;
        Ok(self.with_state(py, |core| {
            core.pool_slice::<degenbot_pools::V4PoolIdentity>(self.pool_id)
                .map_or_default(|i| address_utils::address_to_checksum_string(&i.pool_key.hooks))
        }))
    }

    /// Names of the V4 hook permissions the pool's hook address grant, ascending
    /// by bit — the core's reading of the address's low 16 bits, which is the
    /// only interpretation of that bitmask (Uniswap v4-core `Hooks.sol`).
    /// `[]` if not a V4 pool.
    #[getter]
    fn active_hook_permissions(&self, py: Python<'_>) -> PyResult<Vec<&'static str>> {
        self.require_registered(py)?;
        Ok(self.with_state(py, |core| {
            core.pool_slice::<degenbot_pools::V4PoolIdentity>(self.pool_id)
                .map_or_else(Vec::new, |identity| {
                    degenbot_pools::hook_permissions(degenbot_pools::derive_hook_flags(
                        identity.pool_key.hooks,
                    ))
                    .into_iter()
                    .map(degenbot_pools::HookPermission::name)
                    .collect()
                })
        }))
    }

    /// The amount-modifying subset of `active_hook_permissions` — the grants
    /// whose hook can change a swap's amounts, so a hypothetical read over the
    /// pool is an approximation rather than an answer. `[]` if not a V4 pool.
    #[getter]
    fn amount_modifying_hook_permissions(&self, py: Python<'_>) -> PyResult<Vec<&'static str>> {
        self.require_registered(py)?;
        Ok(self.with_state(py, |core| {
            core.pool_slice::<degenbot_pools::V4PoolIdentity>(self.pool_id)
                .map_or_else(Vec::new, |identity| {
                    degenbot_pools::amount_modifying_hook_permissions(
                        degenbot_pools::derive_hook_flags(identity.pool_key.hooks),
                    )
                    .into_iter()
                    .map(degenbot_pools::HookPermission::name)
                    .collect()
                })
        }))
    }

    /// The `StateView` contract this pool's manager registered (EIP-55
    /// checksummed hex). Empty string if not a V4 pool or no state view was
    /// registered for its manager — the companion's `from_handle` reads it
    /// so no builder-supplied override threads the value (ADR-085 D4).
    #[getter]
    fn state_view_address(&self, py: Python<'_>) -> PyResult<String> {
        self.require_registered(py)?;
        Ok(self.with_state(py, |core| {
            core.state_view_for_pool(self.pool_id)
                .map_or_default(|a| address_utils::address_to_checksum_string(&a))
        }))
    }

    /// The packed `slot0.protocolFee` the core's state machine tracks
    /// (`zero_for_one` in the low 12 bits, `one_for_zero` in the high 12).
    /// `0` if not a V4 pool.
    #[getter]
    fn protocol_fee(&self, py: Python<'_>) -> PyResult<u32> {
        self.require_registered(py)?;
        Ok(self.with_state(py, |core| {
            let identity = core.pool_slice::<degenbot_pools::V4PoolIdentity>(self.pool_id);
            identity
                .and_then(|i| core.try_registered(i.pool_manager, &i.pool_id))
                .map_or_default(|registered| registered.protocol_fee)
        }))
    }

    /// The pool key's `fee` pips — the LP fee on a static pool, and the
    /// `0x800000` dynamic-fee sentinel (NOT a price) on a dynamic-fee pool,
    /// which registers like any other. `0` if not a V4 pool.
    #[getter]
    fn lp_fee(&self, py: Python<'_>) -> PyResult<u32> {
        self.require_registered(py)?;
        Ok(self.with_state(py, |core| {
            core.pool_slice::<degenbot_pools::V4PoolIdentity>(self.pool_id)
                .map_or_default(|i| i.pool_key.fee)
        }))
    }

    /// Aerodrome V2 Solidly stable-invariant flag. `false` for volatile mode
    /// or non-Aerodrome pools.
    #[getter]
    fn aerodrome_stable(&self, py: Python<'_>) -> PyResult<bool> {
        self.require_registered(py)?;
        Ok(self.with_state(py, |core| {
            core.pool_slice::<degenbot_pools::AerodromeV2PoolIdentity>(self.pool_id)
                .is_some_and(|d| d.stable)
        }))
    }

    /// Aerodrome V2 unidirectional fee as `(fee_numer, fee_denom)`. `(0, 0)` if
    /// not an Aerodrome pool.
    #[getter]
    fn aerodrome_fee(&self, py: Python<'_>) -> PyResult<(u64, u64)> {
        self.require_registered(py)?;
        Ok(self.with_state(py, |core| {
            core.pool_slice::<degenbot_pools::AerodromeV2PoolIdentity>(self.pool_id)
                .map_or_default(|d| (d.fee.fee_numer(), d.fee.denominator()))
        }))
    }

    /// Aerodrome V2 token0 ERC-20 decimal count. `0` for non-Aerodrome pools.
    #[getter]
    fn aerodrome_token0_decimals(&self, py: Python<'_>) -> PyResult<u8> {
        self.require_registered(py)?;
        Ok(self.with_state(py, |core| {
            core.pool_slice::<degenbot_pools::AerodromeV2PoolIdentity>(self.pool_id)
                .map_or_default(|d| d.token0_decimals)
        }))
    }

    /// Aerodrome V2 token1 ERC-20 decimal count. `0` for non-Aerodrome pools.
    #[getter]
    fn aerodrome_token1_decimals(&self, py: Python<'_>) -> PyResult<u8> {
        self.require_registered(py)?;
        Ok(self.with_state(py, |core| {
            core.pool_slice::<degenbot_pools::AerodromeV2PoolIdentity>(self.pool_id)
                .map_or_default(|d| d.token1_decimals)
        }))
    }

    /// Registration/seed genesis anchor (two-stamp rule): push a
    /// `before == after` reorg-journal delta at `block_number` WITHOUT
    /// advancing either clock, so a split-seed (price at HEAD, tick map at the
    /// DB block) pool keeps a non-empty journal for mid-window reorg restore.
    ///
    /// Test-fixture door (ADR-084 D2(b)): production seeding is
    /// the construction arm's — the V3 construction arm seeds atomically with
    /// registration (ADR-085 D5) — so this pymethod's only remaining caller is
    /// the test suite's pool factory, which builds handles directly through
    /// the register verbs rather than the construction door.
    /// Returns `True` on a registered V3/V4 pool; raises `ValueError` for a
    /// registered non-concentrated-liquidity family (no concentrated liquidity journal to seed) or an unregistered id.
    #[pyo3(signature = (block_number))]
    fn seed_genesis(&self, py: Python<'_>, block_number: u64) -> PyResult<bool> {
        match self.with_state_mut(py, |s| {
            s.seed_genesis_by_pool_id(self.pool_id, block_number)
        }) {
            Ok(_) => Ok(true),
            Err(e) => Err(pyo3::exceptions::PyValueError::new_err(format!(
                "seed_genesis: {e}"
            ))),
        }
    }

    fn reserve_pair(&self, py: Python<'_>) -> PyResult<PyReservePairView> {
        let values = self.with_state(py, |core| match core.pool_entry(self.pool_id) {
            Some(PoolEntry::V2(pool)) => Some((
                address_utils::address_to_checksum_string(&pool.0.token0),
                address_utils::address_to_checksum_string(&pool.0.token1),
                pool.1.reserve0.to::<U256>(),
                pool.1.reserve1.to::<U256>(),
                pool.1.update_block,
            )),
            Some(PoolEntry::AerodromeV2(pool)) => Some((
                address_utils::address_to_checksum_string(&pool.0.token0),
                address_utils::address_to_checksum_string(&pool.0.token1),
                pool.1.reserve0.to::<U256>(),
                pool.1.reserve1.to::<U256>(),
                pool.1.update_block,
            )),
            Some(_) | None => None,
        });
        let Some((token0, token1, reserve0, reserve1, update_block)) = values else {
            return Err(pyo3::exceptions::PyValueError::new_err(
                "pool is not a reserve-pair pool",
            ));
        };
        Ok(PyReservePairView {
            token0,
            token1,
            reserve0,
            reserve1,
            update_block,
        })
    }

    /// Structural concentrated-liquidity snapshot. Family mismatch is a loud refusal.
    fn concentrated_liquidity(&self, py: Python<'_>) -> PyResult<PyConcentratedLiquidityView> {
        let values = self.with_state(py, |core| match core.pool_entry(self.pool_id) {
            Some(PoolEntry::V3(pool)) => Some(concentrated_liquidity_snapshot_fields(
                address_utils::address_to_checksum_string(&pool.0.token0),
                address_utils::address_to_checksum_string(&pool.0.token1),
                pool.0.fee,
                pool.0.tick_spacing,
                &pool.1,
            )),
            Some(PoolEntry::V4(pool)) => Some(concentrated_liquidity_snapshot_fields(
                address_utils::address_to_checksum_string(&pool.0.pool_key.currency0),
                address_utils::address_to_checksum_string(&pool.0.pool_key.currency1),
                pool.0.pool_key.fee,
                pool.0.pool_key.tick_spacing,
                &pool.1,
            )),
            Some(_) | None => None,
        });
        let Some((
            token0,
            token1,
            fee,
            tick_spacing,
            sqrt_price_x96,
            liquidity,
            tick,
            update_block,
            tick_data,
            tick_bitmap_words,
            tick_data_block,
            coverage,
        )) = values
        else {
            return Err(pyo3::exceptions::PyValueError::new_err(
                "pool is not a concentrated-liquidity pool",
            ));
        };
        Ok(PyConcentratedLiquidityView {
            token0,
            token1,
            fee,
            tick_spacing,
            sqrt_price_x96,
            liquidity,
            tick,
            update_block,
            tick_data,
            tick_bitmap_words,
            tick_data_block,
            coverage,
        })
    }

    /// Structural balance-vector snapshot. Family mismatch is a loud refusal.
    fn balance_vector(&self, py: Python<'_>) -> PyResult<PyBalanceVectorView> {
        let values = self.with_state(py, |core| match core.pool_entry(self.pool_id) {
            Some(PoolEntry::Curve(pool)) => Some((
                pool.0
                    .tokens
                    .iter()
                    .map(address_utils::address_to_checksum_string)
                    .collect::<Vec<_>>(),
                pool.1.balances.to_vec(),
                pool.1.update_block,
            )),
            Some(PoolEntry::BalancerWeighted(pool)) => Some((
                pool.0
                    .tokens
                    .iter()
                    .map(address_utils::address_to_checksum_string)
                    .collect::<Vec<_>>(),
                pool.1.balances.to_vec(),
                pool.1.update_block,
            )),
            Some(PoolEntry::BalancerStable(pool)) => Some((
                pool.0
                    .tokens
                    .iter()
                    .map(address_utils::address_to_checksum_string)
                    .collect::<Vec<_>>(),
                pool.1.balances.to_vec(),
                pool.1.update_block,
            )),
            Some(_) | None => None,
        });
        let Some((tokens, balances, update_block)) = values else {
            return Err(pyo3::exceptions::PyValueError::new_err(
                "pool is not a balance-vector pool",
            ));
        };
        Ok(PyBalanceVectorView {
            tokens,
            balances,
            update_block,
        })
    }

    /// The Curve balance-vector arm: the pool's Curve identity and state reads,
    /// its swap and LP calculations, and its data-provider read-throughs.
    ///
    /// Refuses a handle registered under any other family, so the arm's methods
    /// never answer a wrong-family sentinel.
    fn curve(&self, py: Python<'_>) -> PyResult<PyCurveView> {
        Ok(PyCurveView {
            pool: self.narrowed(py, RegisteredPoolFamily::Curve)?,
        })
    }

    /// The Balancer-weighted balance-vector arm. Refuses a handle registered
    /// under any other family, including the Balancer-stable sibling.
    fn balancer_weighted(&self, py: Python<'_>) -> PyResult<PyBalancerWeightedView> {
        Ok(PyBalancerWeightedView {
            pool: self.narrowed(py, RegisteredPoolFamily::BalancerWeighted)?,
        })
    }

    /// The Balancer-stable balance-vector arm. Refuses a handle registered under
    /// any other family, including the Balancer-weighted sibling.
    fn balancer_stable(&self, py: Python<'_>) -> PyResult<PyBalancerStableView> {
        Ok(PyBalancerStableView {
            pool: self.narrowed(py, RegisteredPoolFamily::BalancerStable)?,
        })
    }

    /// Number of reorg journal deltas for this registered pool, or `None`
    /// when this pool carries no journal at all — an ABSENT journal, which is a
    /// different fact from an EMPTY one (`0`).
    fn journal_len(&self, py: Python<'_>) -> Option<usize> {
        self.with_state(py, |core| core.pool_journal_len(self.pool_id))
    }
    #[pyo3(signature = (balances, block_number))]
    fn apply_balances(
        &self,
        py: Python<'_>,
        balances: &Bound<'_, PyList>,
        block_number: u64,
    ) -> PyResult<bool> {
        match self.registered_family_of(py)? {
            RegisteredPoolFamily::Curve
            | RegisteredPoolFamily::BalancerWeighted
            | RegisteredPoolFamily::BalancerStable => {}
            family @ (RegisteredPoolFamily::V2
            | RegisteredPoolFamily::V3
            | RegisteredPoolFamily::V4
            | RegisteredPoolFamily::AerodromeV2) => {
                return Err(pyo3::exceptions::PyValueError::new_err(format!(
                    "apply_balances requires a balance-vector pool, got {}",
                    family.tag()
                )));
            }
        }
        let values = balances
            .iter()
            .map(|item| crate::conversion::alloy::extract_python_u256(&item))
            .collect::<PyResult<Vec<_>>>()?;
        Ok(self.with_state_mut(py, |core| {
            core.apply_balance_update_by_pool_id(self.pool_id, values, block_number)
                .is_some()
        }))
    }

    /// Fetch this pool's current on-chain state and apply it when it differs —
    /// the update path's ONE core entry (`refresh_pool`).
    ///
    /// `io` is the driver's `BotIo` façade; the family's fetch/compare/apply
    /// choreography runs core-side against this handle's shared `BotState`.
    /// `block_number` is a resolved number, a canonical block tag
    /// (`"earliest"` / `"latest"` / `"pending"`), or `None` for the chain head.
    /// A tag resolves to a number here — at the seam that owns the RPC clock —
    /// before the core entry is called, so `refresh_pool` stays numeric.
    /// Returns `True` when a differing state was applied, `False` when the
    /// on-chain state already matches.
    ///
    /// Raises:
    ///     `ValueError`: The handle's pool id is not registered, or
    ///         `block_number` is a string that is not a canonical tag.
    #[pyo3(signature = (io, block_number=None))]
    fn refresh_via(
        &self,
        py: Python<'_>,
        io: &Bound<'_, crate::bot::py_bot_io::PyBotIo>,
        block_number: Option<&Bound<'_, PyAny>>,
    ) -> PyResult<bool> {
        let construction_io = io.borrow().construction_io();
        let block_number =
            crate::bot::py_bot_io::resolve_block_against(py, &construction_io, block_number)?;
        let core = self.core.clone();
        let pool_id = self.pool_id;
        let outcome = py.detach(move || {
            runtime::get_runtime().block_on(async move {
                degenbot_bot::bot_core::refresh_pool(&core, pool_id, &construction_io, block_number)
                    .await
            })
        });
        match outcome {
            Ok(RefreshOutcome::Changed) => Ok(true),
            Ok(RefreshOutcome::Unchanged) => Ok(false),
            // A refresh-phase spec refusal shares the spec class with the
            // build arms but carries no `BuildFailure` arm: `kind` stays
            // `None`, `detail` is the refusal's own rendering.
            Err(RefreshError::Spec { message, .. }) => {
                Err(crate::bot::engine::refusal_err::<
                    crate::bot::engine::SpecViolationError,
                >(message.clone(), None, Some(&message)))
            }
            Err(RefreshError::Provider(e)) => Err(e.into()),
            // The write side refused the row the refresh had just compared: the
            // entry is registered, but it is not the family the dispatcher
            // resolved, so no write landed. An engine invariant, never a
            // Python-input refusal — reported as such instead of read as a
            // successful (or uninteresting) refresh.
            Err(RefreshError::ApplyRefused { op, .. }) => {
                Err(pyo3::exceptions::PyRuntimeError::new_err(format!(
                    "pool {pool_id} refresh could not apply: {op} refused the row"
                )))
            }
            Err(RefreshError::UnknownPool(_) | RefreshError::MissingIdentity { .. }) => {
                Err(pool_unregistered(pool_id))
            }
        }
    }
}

type ConcentratedLiquiditySnapshotFields = (
    String,
    String,
    u32,
    i32,
    U256,
    u128,
    i32,
    u64,
    Vec<(i32, (u128, i128, u64))>,
    Vec<i32>,
    u64,
    PyPoolTickCoverage,
);

fn concentrated_liquidity_snapshot_fields(
    token0: String,
    token1: String,
    fee: u32,
    tick_spacing: i32,
    state: &dyn degenbot_pools::ConcentratedLiquidityPool,
) -> ConcentratedLiquiditySnapshotFields {
    use degenbot_pools::PoolTickCoverage;
    let tick_data = state
        .tick_data()
        .iter()
        .map(|(tick, info)| {
            (
                *tick,
                (
                    info.liquidity_gross.to::<u128>(),
                    info.liquidity_net,
                    info.block,
                ),
            )
        })
        .collect();
    // The bitmap WORD positions the pool knows — the load-bearing key set.
    // The per-word bitmap VALUE is derived (dead); only which words are known
    // matters (Tracked words from the tick rows, Sparse words also from the
    // Rust `known_bitmap_words`). A `BTreeSet` keeps the emitted order stable.
    let mut words: std::collections::BTreeSet<i32> = std::collections::BTreeSet::new();
    for tick in state.tick_data().keys() {
        let compressed = *tick / tick_spacing;
        words.insert(compressed >> 8);
    }
    if state.coverage() == PoolTickCoverage::Sparse {
        for word in state.known_bitmap_words() {
            words.insert(*word);
        }
    }
    let coverage = PyPoolTickCoverage::from_core(state.coverage());
    (
        token0,
        token1,
        fee,
        tick_spacing,
        state.sqrt_price_x96(),
        state.liquidity(),
        state.tick(),
        state.update_block(),
        tick_data,
        words.into_iter().collect(),
        state.tick_data_block(),
        coverage,
    )
}

/// Extract a signed user-perspective request amount (negative = exact input).
/// The magnitude may span the full `uint256` range (a max-int256 probe), so
/// the sign is read off the integer and the absolute value narrows to `I256`.
fn extract_signed_amount(obj: &Bound<'_, PyAny>) -> PyResult<I256> {
    let type_error = || pyo3::exceptions::PyTypeError::new_err("amount_specified must be an int");
    let negative = obj.lt(0).map_err(|_| type_error())?;
    let magnitude = if negative {
        let absolute = obj.call_method0("__abs__").map_err(|_| type_error())?;
        crate::conversion::alloy::extract_python_u256(&absolute)?
    } else {
        crate::conversion::alloy::extract_python_u256(obj)?
    };
    let magnitude = I256::try_from(magnitude).map_err(|_| swap_math_overflow())?;
    Ok(if negative { -magnitude } else { magnitude })
}

/// The swap-simulation read's family arm (ADR-037): the computed read is
/// a sum by family, carried as data (never a subclass test).
#[pyclass(
    name = "SwapReadFamily",
    eq,
    eq_int,
    frozen,
    from_py_object,
    module = "degenbot._ffi"
)]
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum PySwapReadFamily {
    /// A constant-product read: the deltas plus the POST-swap reserves.
    ReservePair,
    /// A concentrated-liquidity read: the deltas plus the end price state.
    ConcentratedLiquidity,
}

/// THE computed swap-simulation read (ADR-037): `Pool.simulate` returns
/// this value; every refusal RAISES [`SwapRefused`] instead of borrowing a
/// status key. The arm is named by [`Self::family`] (data, never a subclass
/// test); the arm's own fields carry its end state (the other arm's are
/// `None` by construction).
#[pyclass(name = "SwapRead", module = "degenbot._ffi")]
pub struct PySwapRead {
    family: PySwapReadFamily,
    /// Signed per-token deltas, deposited-`+`/sent-`-` (the input side
    /// positive, the output side negative), keyed by token index.
    amount0_delta: I256,
    amount1_delta: I256,
    /// The concentrated-liquidity end price state (`None` on the
    /// reserve-pair arm: a constant-product pool has no price/tick state).
    sqrt_price_x96: Option<U256>,
    liquidity: Option<u128>,
    tick: Option<i32>,
    /// Whether the requested side was fully met (the concentrated-liquidity
    /// arm; the reserve-pair arm's exact-output semantics answer on the
    /// deltas alone).
    specified_met: bool,
    /// The POST-swap reserves (the reserve-pair arm only — the hypothetical
    /// read's own end state, which no caller may re-derive from the deltas).
    reserves_token0: Option<u128>,
    reserves_token1: Option<u128>,
}

#[pymethods]
impl PySwapRead {
    /// The family arm this read computed.
    #[getter]
    const fn family(&self) -> PySwapReadFamily {
        self.family
    }

    /// Signed token0 delta (deposited `+`, sent `-`).
    #[getter]
    fn amount0_delta(&self, py: Python<'_>) -> PyResult<Py<PyAny>> {
        Ok(crate::conversion::alloy::i256_to_py(py, &self.amount0_delta)?.unbind())
    }

    /// Signed token1 delta (deposited `+`, sent `-`).
    #[getter]
    fn amount1_delta(&self, py: Python<'_>) -> PyResult<Py<PyAny>> {
        Ok(crate::conversion::alloy::i256_to_py(py, &self.amount1_delta)?.unbind())
    }

    /// The end `sqrt_price_x96` (the concentrated-liquidity arm).
    #[getter]
    fn sqrt_price_x96(&self, py: Python<'_>) -> PyResult<Option<Py<PyAny>>> {
        self.sqrt_price_x96
            .map(|v| crate::conversion::alloy::u256_to_py(py, &v).map(pyo3::Bound::unbind))
            .transpose()
    }

    /// The end in-range liquidity (the concentrated-liquidity arm).
    #[getter]
    const fn liquidity(&self) -> Option<u128> {
        self.liquidity
    }

    /// The end tick (the concentrated-liquidity arm).
    #[getter]
    const fn tick(&self) -> Option<i32> {
        self.tick
    }

    /// Whether the requested side was fully met (the concentrated-liquidity
    /// arm).
    #[getter]
    const fn specified_met(&self) -> bool {
        self.specified_met
    }

    /// The POST-swap token0 reserve (the reserve-pair arm).
    #[getter]
    const fn reserves_token0(&self) -> Option<u128> {
        self.reserves_token0
    }

    /// The POST-swap token1 reserve (the reserve-pair arm).
    #[getter]
    const fn reserves_token1(&self) -> Option<u128> {
        self.reserves_token1
    }
}

/// The swap-simulation refusal vocabulary (ADR-037): the kind the ONE
/// Python adapter maps to the companions' exception tree.
// `hash` rides with `eq`: a refusal kind crosses as a VALUE (`==`/`in`), never
// as a class-attribute singleton — the seam builds a fresh instance per
// refusal, so identity comparison silently answers "not this kind" and an
// unhashable kind cannot even be tested for membership in a set literal.
#[pyclass(
    name = "SwapRefusalKind",
    eq,
    eq_int,
    hash,
    frozen,
    from_py_object,
    module = "degenbot._ffi"
)]
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum PySwapRefusalKind {
    /// Zero amount, a non-computable arithmetic/invariant outcome, or a
    /// non-computable family payload.
    NotComputable,
    /// Miss recovery ran but the fetch itself failed for the refused word.
    FetchFailed,
    /// Miss recovery was impossible or exhausted for the refused word.
    FetchExhausted,
}

pyo3::create_exception!(
    degenbot._ffi,
    SwapRefused,
    pyo3::exceptions::PyException,
    "The swap-simulation seam refused the read (ADR-037). Typed attributes:
     `kind` is a `SwapRefusalKind` member; `word` is the bitmap word the walk
     stalled on for the fetch arms, `None` elsewhere; `amount` is the signed
     request the read could not meet (negative = exact input, positive = exact
     output), `None` on the fetch arms, which never got to answer for an amount."
);

/// Raise the typed [`SwapRefused`], attaching the verdict as the
/// `kind` / `word` / `amount` attributes so a consumer reads the refusal
/// instead of decoding a positional args tuple. The `(kind, word)` args stay
/// for the exception's own text; the attributes are the contract, and an
/// instance that failed to carry them is itself the error to raise.
pub(crate) fn swap_refused_err(
    py: Python<'_>,
    kind: PySwapRefusalKind,
    word: Option<i32>,
    amount: Option<I256>,
) -> PyErr {
    let typed = (|| -> PyResult<PyErr> {
        let kind_arg = Bound::new(py, kind)?;
        let word_arg: Bound<'_, PyAny> = match word {
            // `i32::into_pyobject` is infallible, so the error arm is
            // uninhabited.
            Some(w) => match w.into_pyobject(py) {
                Ok(o) => o.into_any(),
                Err(e) => match e {},
            },
            None => py.None().into_bound(py),
        };
        let amount_arg: Bound<'_, PyAny> = match amount {
            Some(a) => crate::conversion::alloy::i256_to_py(py, &a)?,
            None => py.None().into_bound(py),
        };
        let instance = py
            .get_type::<SwapRefused>()
            .call1((kind_arg.clone(), word_arg.clone()))?;
        instance.setattr("kind", kind_arg)?;
        instance.setattr("word", word_arg)?;
        instance.setattr("amount", amount_arg)?;
        Ok(PyErr::from_value(instance))
    })();
    typed.unwrap_or_else(|error| error)
}

/// THE sign-mapping site (ADR-037): an unsigned per-token amount pair becomes
/// signed per-token deltas in the deposited-`+`/sent-`-` convention — the
/// input side positive, the output side negative — keyed by the direction.
fn token_deltas(zero_for_one: bool, input: U256, output: U256) -> PyResult<(I256, I256)> {
    let input_delta = I256::try_from(input).map_err(|_| swap_math_overflow())?;
    let output_delta = -I256::try_from(output).map_err(|_| swap_math_overflow())?;
    Ok(if zero_for_one {
        (input_delta, output_delta)
    } else {
        (output_delta, input_delta)
    })
}

/// The concentrated-liquidity computed read: the signed deltas, the end
/// price state, and whether the requested side was fully met.
fn cl_swap_read(
    zero_for_one: bool,
    amount_specified: I256,
    amount0: U256,
    amount1: U256,
    end: (U256, u128, i32),
) -> PyResult<PySwapRead> {
    let (sqrt_price_x96, liquidity, tick) = end;
    let (input, output) = if zero_for_one {
        (amount0, amount1)
    } else {
        (amount1, amount0)
    };
    let (amount0_delta, amount1_delta) = token_deltas(zero_for_one, input, output)?;
    let specified_met = if amount_specified.is_negative() {
        (-amount_specified).into_raw() <= input
    } else {
        amount_specified.into_raw() <= output
    };
    Ok(PySwapRead {
        family: PySwapReadFamily::ConcentratedLiquidity,
        amount0_delta,
        amount1_delta,
        sqrt_price_x96: Some(sqrt_price_x96),
        liquidity: Some(liquidity),
        tick: Some(tick),
        specified_met,
        reserves_token0: None,
        reserves_token1: None,
    })
}

/// The reserve-pair computed read — the deltas PLUS the POST-swap reserves
/// (the hypothetical read's own end state, which no caller may re-derive
/// from the deltas). The concentrated-liquidity end scalars are absent by
/// construction: a constant-product pool has no price or tick state.
fn rp_swap_read(zero_for_one: bool, outcome: &ReservePairSwapOutcome) -> PyResult<PySwapRead> {
    let input = (-outcome.consumed).into_raw();
    let output = outcome.delivered.into_raw();
    let (amount0_delta, amount1_delta) = token_deltas(zero_for_one, input, output)?;
    Ok(PySwapRead {
        family: PySwapReadFamily::ReservePair,
        amount0_delta,
        amount1_delta,
        sqrt_price_x96: None,
        liquidity: None,
        tick: None,
        specified_met: false,
        reserves_token0: Some(outcome.end_reserves_token0.try_into().unwrap_or(u128::MAX)),
        reserves_token1: Some(outcome.end_reserves_token1.try_into().unwrap_or(u128::MAX)),
    })
}

/// The registration-lifecycle tick-data seed boundary: a Python
/// `{tick: (gross, net, block)}` mapping <-> the Rust
/// `HashMap<i32, TickInfo>`.
///
/// One home for the wire contract — the tuple arity, the `U128` gross
/// narrowing, the per-tick `block`, and the single error raised for a
/// malformed container, so no two seed sites can disagree about the shape.
/// The 2-tuple `(gross, net)` backfill form (the engine state-sync seams) is
/// the same contract with `block` filled from the caller's sync block — the
/// block at which each tick was last mutated/confirmed (the event block, the
/// registration seed block, or the bulk-sync block) — not a second error
/// vocabulary; `0` is a legal stamp, never a sentinel. `None` is the empty-map
/// convention on the registration entry points.
pub(crate) struct TickData;

impl TickData {
    /// The wire shape a malformed seed container is reported against; sharing
    /// one string keeps every seed site's failure indistinguishable.
    const MALFORMED: &str = "tick_data must be {tick: (liquidity_gross, liquidity_net, block)}";

    /// The ONE malformed-container error every seed entry point reports.
    fn malformed() -> PyErr {
        pyo3::exceptions::PyTypeError::new_err(Self::MALFORMED)
    }

    /// Narrow one `(gross, net, block)` triple onto the Rust tick row.
    fn info(gross: u128, net: i128, block: u64) -> TickInfo {
        TickInfo {
            liquidity_gross: alloy::primitives::U128::from(gross),
            liquidity_net: net,
            block,
        }
    }

    /// 3-tuple seed form: `{tick: (gross, net, block)}` -> `HashMap<i32, TickInfo>`.
    pub(crate) fn from_py(container: &Bound<'_, PyAny>) -> PyResult<HashMap<i32, TickInfo>> {
        let parsed: std::collections::HashMap<i32, (u128, i128, u64)> =
            container.extract().map_err(|_| Self::malformed())?;
        Ok(parsed
            .into_iter()
            .map(|(tick, (gross, net, block))| (tick, Self::info(gross, net, block)))
            .collect())
    }

    /// Override-state seed form: the Python `{tick: LiquidityAtTick}` mapping
    /// the concentrated liquidity companions carry, whose rows expose `liquidity_gross` /
    /// `liquidity_net` / `block` by name. The `TickInfo` translation stays in
    /// this one boundary, so no Python caller re-flattens the rows.
    pub(crate) fn from_py_liquidity_rows(
        container: &Bound<'_, PyAny>,
    ) -> PyResult<HashMap<i32, TickInfo>> {
        let dict = container.cast::<PyDict>().map_err(|_| Self::malformed())?;
        let mut out = HashMap::with_capacity(dict.len());
        for (key, row) in dict.iter() {
            let tick: i32 = key.extract().map_err(|_| Self::malformed())?;
            let gross: u128 = row
                .getattr("liquidity_gross")
                .and_then(|v| v.extract())
                .map_err(|_| Self::malformed())?;
            let net: i128 = row
                .getattr("liquidity_net")
                .and_then(|v| v.extract())
                .map_err(|_| Self::malformed())?;
            let block: u64 = row
                .getattr("block")
                .and_then(|v| v.extract())
                .map_err(|_| Self::malformed())?;
            out.insert(tick, Self::info(gross, net, block));
        }
        Ok(out)
    }

    /// `register_*_pool(tick_data=...)` convention: `None` -> empty map.
    pub(crate) fn from_py_optional(
        container: Option<Bound<'_, PyDict>>,
    ) -> PyResult<HashMap<i32, TickInfo>> {
        match container {
            Some(dict) => Self::from_py(dict.as_any()),
            None => Ok(HashMap::new()),
        }
    }

    /// 2-tuple backfill form: `{tick: (gross, net)}` -> `HashMap<i32, TickInfo>`
    /// with `block` filled from the caller's sync block (the block at which
    /// each tick was last mutated/confirmed — event block, registration seed,
    /// or bulk-sync block). `0` is a legal stamp, never a sentinel.
    pub(crate) fn from_py_pairs(
        container: &Bound<'_, PyAny>,
        block: u64,
    ) -> PyResult<HashMap<i32, TickInfo>> {
        let parsed: std::collections::HashMap<i32, (u128, i128)> =
            container.extract().map_err(|_| Self::malformed())?;
        Ok(parsed
            .into_iter()
            .map(|(tick, (gross, net))| (tick, Self::info(gross, net, block)))
            .collect())
    }

    /// Rust -> Python: serialize `(tick, gross, net, block)` rows into the
    /// `{tick: (gross, net, block)}` dict [`Self::from_py`] accepts, so a
    /// snapshot round-trips through one wire shape.
    pub(crate) fn to_py(
        py: Python<'_>,
        rows: impl IntoIterator<Item = (i32, u128, i128, u64)>,
    ) -> PyResult<Bound<'_, PyDict>> {
        let dict = PyDict::new(py);
        for (tick, gross, net, block) in rows {
            let tuple = PyTuple::new(
                py,
                [
                    gross.into_pyobject(py)?.into_any(),
                    net.into_pyobject(py)?.into_any(),
                    block.into_pyobject(py)?.into_any(),
                ],
            )?;
            dict.set_item(tick, tuple)?;
        }
        Ok(dict)
    }
}

#[cfg(test)]
mod tests {
    #![expect(clippy::unwrap_used, clippy::expect_used)]

    use super::*;
    use degenbot_pools::{
        DVariant, LendingRateStyle, MetapoolRateStyle, MetapoolUnderlyingStyle, SwapStyle,
        YDVariant, YVariant,
    };

    /// The green path: a 3-tuple seed narrows onto the Rust row and serializes
    /// back through the same wire shape.
    #[test]
    fn tick_data_seed_round_trips_through_the_one_wire_shape() {
        Python::attach(|py| {
            let dict = PyDict::new(py);
            dict.set_item(42, (7u128, -3i128, 100u64)).unwrap();
            let map = TickData::from_py(dict.as_any()).unwrap();
            let info = map.get(&42).unwrap();
            assert_eq!(info.liquidity_gross.to::<u128>(), 7);
            assert_eq!(info.liquidity_net, -3);
            assert_eq!(info.block, 100);

            let back = TickData::to_py(py, [(42, 7, -3, 100)]).unwrap();
            let row = back.get_item(42).unwrap().unwrap();
            assert_eq!(row.extract::<(u128, i128, u64)>().unwrap(), (7, -3, 100));
        });
    }

    /// The swap read's signed deltas round-trip the full int256 range through
    /// Python: a value past int128 must never clamp to `i128::MAX/MIN`.
    #[test]
    fn swap_read_deltas_are_exact_int256_not_clamped_to_i128() {
        Python::attach(|py| {
            let read = PySwapRead {
                family: PySwapReadFamily::ConcentratedLiquidity,
                amount0_delta: I256::MAX,
                amount1_delta: I256::MIN,
                sqrt_price_x96: None,
                liquidity: None,
                tick: None,
                specified_met: false,
                reserves_token0: None,
                reserves_token1: None,
            };
            let amount0 = read.amount0_delta(py).unwrap();
            let amount1 = read.amount1_delta(py).unwrap();
            assert_eq!(
                amount0.bind(py).str().unwrap().to_string(),
                I256::MAX.to_string()
            );
            assert_eq!(
                amount1.bind(py).str().unwrap().to_string(),
                I256::MIN.to_string()
            );
        });
    }

    /// The delta sign mapping refuses a uint256 input that cannot fit int256
    /// instead of silently saturating it.
    #[test]
    fn token_deltas_refuses_an_amount_above_int256() {
        assert!(token_deltas(true, U256::MAX, U256::ZERO).is_err());
        assert!(token_deltas(true, U256::ZERO, U256::MAX).is_err());
    }

    /// The 2-tuple backfill variant fills the caller's REAL sync block onto
    /// every row (a real block, never a hardcoded `0`).
    #[test]
    fn tick_data_two_tuple_backfill_fills_the_real_sync_block() {
        Python::attach(|py| {
            let dict = PyDict::new(py);
            dict.set_item(42, (7u128, -3i128)).unwrap();
            let map = TickData::from_py_pairs(dict.as_any(), 21_000_000).unwrap();
            assert_eq!(map.get(&42).unwrap().block, 21_000_000);
        });
    }

    /// The computed read is the typed `SwapRead` pyclass with the CL arm's
    /// scalars; a refusal RAISES `SwapRefused` whose typed attributes
    /// (`kind` / `word` / `amount`) ARE the verdict — no status key, and no
    /// consumer decoding an args tuple.
    #[test]
    fn simulate_read_is_the_typed_value_and_refusals_raise() {
        Python::attach(|py| {
            let computed = cl_swap_read(
                true,
                I256::try_from(-1_000_i64).unwrap(),
                U256::from(1_000_u64),
                U256::from(400_u64),
                (U256::from(1_u64), 7, 3),
            )
            .unwrap();
            assert_eq!(computed.family, PySwapReadFamily::ConcentratedLiquidity);
            assert!(computed.specified_met);
            assert_eq!(computed.liquidity, Some(7));
            assert_eq!(computed.tick, Some(3));

            // The fetch arms name the stalled word and carry no request
            // context: the walk never got far enough to answer for an amount.
            {
                let err = swap_refused_err(py, PySwapRefusalKind::FetchFailed, Some(-7), None);
                assert!(err.is_instance_of::<SwapRefused>(py));
                let value = err.value(py);
                assert_eq!(
                    value
                        .getattr("kind")
                        .unwrap()
                        .extract::<PySwapRefusalKind>()
                        .unwrap(),
                    PySwapRefusalKind::FetchFailed
                );
                assert_eq!(value.getattr("word").unwrap().extract::<i32>().unwrap(), -7);
                assert!(value.getattr("amount").unwrap().is_none());
            }

            // The not-computable arm names the signed request it could not
            // meet: negative = exact input, i.e. the side the read was asked
            // to meet.
            {
                let err = swap_refused_err(
                    py,
                    PySwapRefusalKind::NotComputable,
                    None,
                    Some(I256::try_from(-1_000_i64).unwrap()),
                );
                let value = err.value(py);
                assert_eq!(
                    value
                        .getattr("kind")
                        .unwrap()
                        .extract::<PySwapRefusalKind>()
                        .unwrap(),
                    PySwapRefusalKind::NotComputable
                );
                assert!(value.getattr("word").unwrap().is_none());
                assert_eq!(
                    value.getattr("amount").unwrap().extract::<i64>().unwrap(),
                    -1_000
                );
            }
        });
    }

    /// The red path: a wrong-arity container raises the ONE typed error.
    #[test]
    fn tick_data_wrong_arity_raises_the_one_error() {
        Python::attach(|py| {
            let dict = PyDict::new(py);
            dict.set_item(42, (7u128, -3i128)).unwrap();
            let err = TickData::from_py(dict.as_any())
                .expect_err("a 2-tuple is not the 3-tuple seed shape");
            assert_eq!(
                err.to_string(),
                format!("TypeError: {}", TickData::MALFORMED)
            );
        });
    }

    /// A `PyLiquidityPool` handle over `pool_id` in a fresh state lock.
    fn handle_for(state: BotState, pool_id: u64) -> PyLiquidityPool {
        PyLiquidityPool::new(Arc::new(StateLock::new(state)), pool_id, 1)
    }

    /// A registered V2 pool — the reserve-pair family, so every balance-vector
    /// arm refuses it.
    fn v2_handle() -> PyLiquidityPool {
        let mut state = BotState::new();
        let pool_id = state
            .register_v2_pool(&degenbot_pools::RegisterV2PoolParams {
                address: Address::repeat_byte(0x11),
                token0: Address::repeat_byte(0x01),
                token1: Address::repeat_byte(0x02),
                reserve0: alloy::primitives::aliases::U112::from(1_000_000u64),
                reserve1: alloy::primitives::aliases::U112::from(2_000_000u64),
                fee_token0: fee_ratio(997, 1000),
                fee_token1: fee_ratio(997, 1000),
                factory: Address::repeat_byte(0xfa),
                update_block: 7,
                deployer: Address::ZERO,
                init_hash: alloy::primitives::B256::ZERO,
                variant: degenbot_uniswap::dex_identity::DexVariant::UniswapV2,
                stable_swap: false,
            })
            .expect("v2 registration");
        handle_for(state, pool_id)
    }

    /// A registered Curve stableswap pool.
    fn curve_handle() -> PyLiquidityPool {
        let one_e18 = U256::from(10u64).pow(U256::from(18u64));
        let mut state = BotState::new();
        let pool_id = state
            .register_curve_pool(&degenbot_pools::RegisterCurvePoolParams {
                address: Address::repeat_byte(0xd1),
                tokens: vec![Address::repeat_byte(0x01), Address::repeat_byte(0x02)],
                a_coefficient: 10,
                a_precision: 100,
                fee: 4_000_000,
                admin_fee: 0,
                rate_multipliers: vec![one_e18, one_e18],
                balances: vec![
                    U256::from(1_000u64) * one_e18,
                    U256::from(2_000u64) * one_e18,
                ],
                update_block: 0,
                swap_style: SwapStyle::Standard,
                lending_rate_style: LendingRateStyle::None,
                d_variant: DVariant::Standard,
                y_variant: YVariant::Standard,
                yd_variant: YDVariant::Standard,
                base_pool: None,
                initial_a_coefficient: None,
                future_a_coefficient: None,
                initial_a_coefficient_time: None,
                future_a_coefficient_time: None,
                create_timestamp: None,
                fee_gamma: None,
                mid_fee: None,
                offpeg_fee_multiplier: None,
                out_fee: None,
                gamma: None,
                lp_token: None,
                use_lending: vec![false, false],
                precision_multipliers: vec![one_e18, one_e18],
                tokens_underlying: None,
                metapool_rate_style: MetapoolRateStyle::Standard,
                metapool_underlying_style: MetapoolUnderlyingStyle::Standard,
                data_provider: None,
            })
            .expect("curve registration");
        handle_for(state, pool_id)
    }

    /// Both Balancer arms over one state, so each can refuse the other's handle.
    fn balancer_handles() -> (PyLiquidityPool, PyLiquidityPool) {
        let one_e18 = U256::from(10u64).pow(U256::from(18u64));
        let mut state = BotState::new();
        let weighted_id = state
            .register_balancer_weighted_pool(&degenbot_pools::RegisterBalancerWeightedPoolParams {
                address: Address::repeat_byte(0xb1),
                vault: Address::repeat_byte(0xba),
                pool_id: [0x07u8; 32],
                tokens: vec![Address::repeat_byte(0x01), Address::repeat_byte(0x02)],
                weights: vec![
                    one_e18 / U256::from(4u64),
                    one_e18 * U256::from(3u64) / U256::from(4u64),
                ],
                scaling_factors: vec![U256::from(1u64), U256::from(1u64)],
                swap_fee: 5_000_000_000_000_000,
                pow_version: 2,
                balances: vec![U256::from(500_000u64), U256::from(1_500_000u64)],
                update_block: 3,
            })
            .expect("balancer weighted registration");
        let stable_id = state
            .register_balancer_stable_pool(&degenbot_pools::RegisterBalancerStablePoolParams {
                address: Address::repeat_byte(0xb2),
                vault: Address::repeat_byte(0xba),
                pool_id: [0x08u8; 32],
                tokens: vec![Address::repeat_byte(0x01), Address::repeat_byte(0x02)],
                amp: 200,
                scaling_factors: vec![U256::from(1u64), U256::from(1u64)],
                swap_fee: 1_000_000_000_000_000,
                bpt_idx: None,
                invariant_version: 2,
                balances: vec![U256::from(800_000u64), U256::from(800_000u64)],
                update_block: 4,
                rate_provider: None,
            })
            .expect("balancer stable registration");
        // One shared core, two handles — the topology the arms ride.
        let core = Arc::new(StateLock::new(state));
        let weighted = PyLiquidityPool::new(Arc::clone(&core), weighted_id, 1);
        let stable = PyLiquidityPool::new(core, stable_id, 1);
        (weighted, stable)
    }

    /// The calc pymethods refuse with a typed `ValueError` — a failing pool
    /// never answers a zero quote — and the computed zero still returns `0`.
    #[test]
    fn calc_pymethods_type_refusals_and_keep_only_the_computed_zero() {
        Python::attach(|py| {
            let amount = |v: u64| crate::conversion::alloy::u256_to_py(py, &U256::from(v)).unwrap();
            let zero = crate::conversion::alloy::u256_to_py(py, &U256::ZERO).unwrap();

            // Unknown pool: the typed refusal in both directions and through
            // the fetch path — never a zero.
            let unknown = handle_for(BotState::new(), 999);
            for refused in [
                unknown.calculate_tokens_out(py, true, &amount(100)),
                unknown.calculate_tokens_in(py, true, &amount(100)),
                unknown.calculate_tokens_out_with_fetch(py, true, &amount(100), 100),
            ] {
                let err = refused.expect_err("an unregistered pool refuses");
                assert!(err.is_instance_of::<pyo3::exceptions::PyValueError>(py));
                assert_eq!(
                    err.to_string(),
                    "ValueError: swap_simulation: pool 999 is not registered"
                );
            }

            // The exact-output overdraw refuses as the named typed class.
            let err = v2_handle()
                .calculate_tokens_in(py, true, &amount(2_000_000))
                .expect_err("the overdraw refuses");
            assert!(err.is_instance_of::<crate::bot::engine::SwapNotComputableError>(py));
            assert_eq!(
                err.to_string(),
                "SwapNotComputableError: calculate_tokens_in: swap is not computable (overdraw, exhausted range, or a non-computable invariant)"
            );

            // A computed zero is the only zero a calc returns.
            for computed in [
                v2_handle().calculate_tokens_out(py, true, &zero),
                v2_handle().calculate_tokens_in(py, true, &zero),
                v2_handle().calculate_tokens_out_with_fetch(py, true, &zero, 100),
            ] {
                let answer = computed.expect("the zero request computes");
                assert_eq!(
                    crate::conversion::alloy::extract_python_u256(answer.bind(py)).unwrap(),
                    U256::ZERO
                );
            }
        });
    }

    /// A wrong-family handle is the arm accessor's typed `ValueError` refusal —
    /// the sibling structural views' convention — never a sentinel.
    #[test]
    fn arm_accessors_refuse_a_foreign_family() {
        Python::attach(|py| {
            let handle = v2_handle();
            assert_eq!(
                handle
                    .reserve_pair(py)
                    .expect("the V2 arm answers")
                    .reserve0,
                U256::from(1_000_000u64)
            );

            for (refused, family) in [
                (handle.curve(py).map(|_| ()).unwrap_err(), "curve"),
                (
                    handle.balancer_weighted(py).map(|_| ()).unwrap_err(),
                    "balancer-weighted",
                ),
                (
                    handle.balancer_stable(py).map(|_| ()).unwrap_err(),
                    "balancer-stable",
                ),
            ] {
                assert!(refused.is_instance_of::<pyo3::exceptions::PyValueError>(py));
                assert_eq!(
                    refused.to_string(),
                    format!("ValueError: pool is not a {family} pool")
                );
            }
        });
    }

    /// The Curve arm reads the registered identity through its own slices — no
    /// family probe, no zero/empty sentinel — and the Balancer arms refuse the
    /// same handle.
    #[test]
    fn curve_arm_reads_its_registered_identity() {
        Python::attach(|py| {
            let handle = curve_handle();
            let arm = handle.curve(py).expect("a Curve handle narrows to its arm");
            assert_eq!(arm.fee(py).unwrap(), 4_000_000);
            assert_eq!(arm.a_coefficient(py).unwrap(), 10);
            assert_eq!(arm.admin_fee(py).unwrap(), 0);
            assert_eq!(arm.swap_style(py).unwrap(), 1); // STANDARD
            assert_eq!(arm.y_variant(py).unwrap(), "STANDARD");
            assert_eq!(arm.yd_variant(py).unwrap(), "STANDARD");
            assert!(!arm.has_data_provider(py).unwrap());
            assert!(arm.lp_token(py).unwrap().is_none());
            assert_eq!(arm.a_ramp(py).unwrap(), (None, None, None, None, None));
            assert_eq!(arm.token_addresses(py).unwrap().len(), 2);
            assert_eq!(
                arm.precision_multipliers(py)
                    .unwrap()
                    .bind(py)
                    .len()
                    .unwrap(),
                2
            );

            assert!(handle.balancer_weighted(py).map(|_| ()).is_err());
            assert!(handle.balancer_stable(py).map(|_| ()).is_err());
        });
    }

    /// The two Balancer arms narrow apart: each reads its own identity and
    /// refuses the sibling's handle.
    #[test]
    fn balancer_arms_narrow_each_to_its_own_family() {
        Python::attach(|py| {
            let (weighted, stable) = balancer_handles();

            let w = weighted
                .balancer_weighted(py)
                .expect("a weighted handle narrows to its arm");
            assert_eq!(w.swap_fee(py).unwrap(), 5_000_000_000_000_000);
            assert_eq!(w.pow_version(py).unwrap(), 2);
            assert_eq!(
                w.vault(py).unwrap(),
                address_utils::address_to_checksum_string(&Address::repeat_byte(0xba))
            );
            assert_eq!(w.weights(py).unwrap().bind(py).len().unwrap(), 2);

            let s = stable
                .balancer_stable(py)
                .expect("a stable handle narrows to its arm");
            assert_eq!(s.amp(py).unwrap(), 200);
            assert_eq!(s.invariant_version(py).unwrap(), 2);
            assert!(s.bpt_index(py).unwrap().is_none());
            assert!(s.rate_provider_is_static(py).unwrap());
            // No provider registered: the static 1e18 fallback, one per token.
            assert_eq!(
                s.fetch_rates(py, None).unwrap(),
                vec![1_000_000_000_000_000_000u128; 2]
            );

            assert!(weighted.balancer_stable(py).map(|_| ()).is_err());
            assert!(stable.balancer_weighted(py).map(|_| ()).is_err());
        });
    }

    /// Every family whose identity carries an address answers THAT address:
    /// the typed family match has one arm per family, so a registered family
    /// cannot fall through to the empty-string sentinel a string table's
    /// catch-all used to answer.
    #[test]
    fn address_answers_every_address_carrying_family() {
        Python::attach(|py| {
            let (weighted, stable) = balancer_handles();
            assert_eq!(
                weighted.address(py).unwrap(),
                address_utils::address_to_checksum_string(&Address::repeat_byte(0xb1))
            );
            assert_eq!(
                stable.address(py).unwrap(),
                address_utils::address_to_checksum_string(&Address::repeat_byte(0xb2))
            );
        });
    }

    /// A field a family genuinely lacks answers its documented sentinel from a
    /// NAMED arm, asserted family by family — the sentinel is a decision, not a
    /// catch-all that also hides a missing registration.
    #[test]
    fn not_applicable_fields_answer_their_documented_sentinels() {
        Python::attach(|py| {
            let checksum = address_utils::address_to_checksum_string;
            let token_pair = |t0: u8, t1: u8| {
                (
                    checksum(&Address::repeat_byte(t0)),
                    checksum(&Address::repeat_byte(t1)),
                )
            };

            // The reserve-pair V2 arm carries every optional identity field.
            let v2 = v2_handle();
            assert_eq!(
                v2.address(py).unwrap(),
                checksum(&Address::repeat_byte(0x11))
            );
            assert_eq!(
                v2.factory(py).unwrap(),
                checksum(&Address::repeat_byte(0xfa))
            );
            assert_eq!(v2.variant(py).unwrap(), "uniswap-v2");
            assert_eq!(v2.token_addresses(py).unwrap(), token_pair(0x01, 0x02));

            // V4's identity is its manager + 32-byte pool id: no pool address,
            // no factory, no CREATE2 deployer or init hash, no V2 variant.
            let v4 = v4_handle();
            assert_eq!(v4.address(py).unwrap(), "");
            assert_eq!(v4.factory(py).unwrap(), "");
            assert_eq!(v4.deployer(py).unwrap(), "");
            assert_eq!(v4.init_hash(py).unwrap(), "");
            assert_eq!(v4.variant(py).unwrap(), "");
            assert_eq!(v4.token_addresses(py).unwrap(), token_pair(0x01, 0x02));

            // The multi-token families carry a token set, not a token pair.
            let curve = curve_handle();
            assert_eq!(
                curve.address(py).unwrap(),
                checksum(&Address::repeat_byte(0xd1))
            );
            assert_eq!(curve.factory(py).unwrap(), "");
            assert_eq!(curve.deployer(py).unwrap(), "");
            assert_eq!(curve.init_hash(py).unwrap(), "");
            assert_eq!(curve.variant(py).unwrap(), "");
            assert_eq!(
                curve.token_addresses(py).unwrap(),
                (String::new(), String::new())
            );
            assert!(curve.get_token0(py).unwrap().is_none());
            assert!(curve.get_token1(py).unwrap().is_none());
        });
    }

    /// An unregistered id has no family to dispatch on, so every family getter
    /// refuses through the typed lookup instead of answering the sentinel a
    /// family gap or an empty value would leave behind.
    #[test]
    fn an_unregistered_id_refuses_instead_of_answering_a_sentinel() {
        Python::attach(|py| {
            let unknown = handle_for(BotState::new(), 999);
            for refused in [
                unknown.address(py).map(|_| ()),
                unknown.token_addresses(py).map(|_| ()),
                unknown.factory(py).map(|_| ()),
                unknown.deployer(py).map(|_| ()),
                unknown.init_hash(py).map(|_| ()),
                unknown.variant(py).map(|_| ()),
                unknown.get_token0(py).map(|_| ()),
                unknown.get_token1(py).map(|_| ()),
                unknown.pool_family(py).map(|_| ()),
                unknown.structure(py).map(|_| ()),
                unknown.identity(py).map(|_| ()),
                unknown.fee_token0(py).map(|_| ()),
                unknown.fee_token1(py).map(|_| ()),
                unknown.stable_swap(py).map(|_| ()),
                unknown.fee_denominator(py).map(|_| ()),
                unknown.dex(py).map(|_| ()),
                unknown.pool_manager_address(py).map(|_| ()),
                unknown.hook_address(py).map(|_| ()),
                unknown.active_hook_permissions(py).map(|_| ()),
                unknown.amount_modifying_hook_permissions(py).map(|_| ()),
                unknown.state_view_address(py).map(|_| ()),
                unknown.protocol_fee(py).map(|_| ()),
                unknown.lp_fee(py).map(|_| ()),
                unknown.aerodrome_stable(py).map(|_| ()),
                unknown.aerodrome_fee(py).map(|_| ()),
                unknown.aerodrome_token0_decimals(py).map(|_| ()),
                unknown.aerodrome_token1_decimals(py).map(|_| ()),
            ] {
                let err = refused.expect_err("an unregistered id has no family to answer for");
                assert!(err.is_instance_of::<pyo3::exceptions::PyValueError>(py));
                assert_eq!(err.to_string(), "ValueError: pool 999 is not registered");
            }
        });
    }

    /// An unregistered id refuses at the default-block resolution instead of
    /// passing a sentinel block 0 into a historical read.
    #[test]
    fn simulate_unregistered_id_refuses_without_a_block_sentinel() {
        Python::attach(|py| {
            let unknown = handle_for(BotState::new(), 999);
            let amount = pyo3::types::PyInt::new(py, -1_000i64);
            let error = unknown
                .simulate(py, true, amount.as_any(), None, None, None)
                .map(|_| ())
                .expect_err("an unregistered pool cannot resolve a current block");
            assert!(error.is_instance_of::<pyo3::exceptions::PyValueError>(py));
            assert!(
                error.to_string().contains("pool 999 is not registered"),
                "{error}"
            );
        });
    }

    /// A registered V4 pool — the family whose domain identity is its
    /// 32-byte pool ID.
    fn v4_handle() -> PyLiquidityPool {
        let mut state = BotState::new();
        let pool_id = state
            .register_v4_pool(&degenbot_pools::RegisterV4PoolParams {
                pool_manager: Address::repeat_byte(0x44),
                pool_id: [0x5au8; 32],
                pool_key: degenbot_pools::V4PoolKey {
                    currency0: Address::repeat_byte(0x01),
                    currency1: Address::repeat_byte(0x02),
                    fee: 3000,
                    tick_spacing: 60,
                    hooks: Address::ZERO,
                },
                protocol_fee: 0,
                sqrt_price_x96: U256::from(2u64).pow(U256::from(96u64)),
                liquidity: 1_000_000,
                tick: 0,
                update_block: 9,
                state_view: alloy::primitives::Address::ZERO,
                tick_data: hashbrown::HashMap::new(),
                tick_data_block: None,
                coverage: degenbot_pools::PoolTickCoverage::Sparse,
                fetcher: None,
                known_bitmap_words: Vec::new(),
            })
            .expect("v4 registration");
        handle_for(state, pool_id)
    }

    /// The hook-permission getters answer the TABLE's reading of the stored
    /// hook address — the seam carries permission names, never a mask for the
    /// driver to decode.
    #[test]
    fn hook_permissions_cross_the_seam_as_table_names() {
        Python::attach(|py| {
            let mut state = BotState::new();
            let hooks: Address = "0x64f4861c0A45C0Ab9Ec7E4B076dCFA05898f4888"
                .parse()
                .expect("the pinned mainnet hook address parses");
            let pool_id = state
                .register_v4_pool(&degenbot_pools::RegisterV4PoolParams {
                    pool_manager: Address::repeat_byte(0x44),
                    pool_id: [0x5bu8; 32],
                    pool_key: degenbot_pools::V4PoolKey {
                        currency0: Address::repeat_byte(0x01),
                        currency1: Address::repeat_byte(0x02),
                        fee: 0,
                        tick_spacing: 10,
                        hooks,
                    },
                    protocol_fee: 0,
                    sqrt_price_x96: U256::from(2u64).pow(U256::from(96u64)),
                    liquidity: 1_000_000,
                    tick: 0,
                    update_block: 9,
                    state_view: alloy::primitives::Address::ZERO,
                    tick_data: hashbrown::HashMap::new(),
                    tick_data_block: None,
                    coverage: degenbot_pools::PoolTickCoverage::Sparse,
                    fetcher: None,
                    known_bitmap_words: Vec::new(),
                })
                .expect("v4 registration");
            let handle = handle_for(state, pool_id);

            assert_eq!(
                handle
                    .active_hook_permissions(py)
                    .expect("the pool is registered"),
                vec![
                    "BEFORE_SWAP_RETURNS_DELTA",
                    "BEFORE_SWAP",
                    "BEFORE_ADD_LIQUIDITY",
                ]
            );
            assert_eq!(
                handle
                    .amount_modifying_hook_permissions(py)
                    .expect("the pool is registered"),
                vec!["BEFORE_SWAP_RETURNS_DELTA", "BEFORE_SWAP"]
            );
        });
    }

    /// The pool-ID getters answer the exact registered 32 bytes — the byte
    /// shape crosses the FFI; hex lives only at text/JSON boundaries.
    #[test]
    fn pool_id_getters_round_trip_the_registered_32_bytes() {
        Python::attach(|py| {
            let (weighted, stable) = balancer_handles();
            let weighted_id = weighted
                .balancer_weighted(py)
                .expect("a weighted handle narrows to its arm")
                .pool_id(py)
                .expect("the weighted arm carries its pool ID");
            assert_eq!(weighted_id.as_bytes(), &[0x07u8; 32]);
            let stable_id = stable
                .balancer_stable(py)
                .expect("a stable handle narrows to its arm")
                .pool_id(py)
                .expect("the stable arm carries its pool ID");
            assert_eq!(stable_id.as_bytes(), &[0x08u8; 32]);

            let v4 = v4_handle();
            let v4_id = v4.pool_id(py).expect("a V4 handle carries its pool ID");
            assert_eq!(v4_id.as_bytes(), &[0x5au8; 32]);
        });
    }

    /// The handle's pool-ID read refuses a registered family with no 32-byte
    /// pool ID — never a sentinel.
    #[test]
    fn handle_pool_id_refuses_a_foreign_family() {
        Python::attach(|py| {
            let err = v2_handle()
                .pool_id(py)
                .expect_err("a V2 handle carries no 32-byte pool ID");
            assert!(err.is_instance_of::<pyo3::exceptions::PyValueError>(py));
            assert_eq!(err.to_string(), "ValueError: pool is not a v4 pool");
        });
    }

    /// A Python provider object with the one method the seam calls, returning
    /// `body` (a Python expression: the shape under test).
    fn provider_with(py: Python<'_>, method: &str, body: &str) -> pyo3::Py<pyo3::PyAny> {
        let source = std::ffi::CString::new(format!(
            "type('P', (), {{'{method}': lambda self, block: {body}}})()"
        ))
        .expect("no NUL in the source");
        py.eval(&source, None, None)
            .expect("a provider object")
            .unbind()
    }

    /// The Balancer rate provider's return is a SEQUENCE of per-token rates: the
    /// provider's contract names a tuple, a list spells the same ordered rates,
    /// and a dict, a string or empty bytes iterate to nothing — a return that
    /// named no rate at all, which the length check downstream can only report
    /// as a token-count mismatch.
    #[test]
    fn the_balancer_rate_provider_refuses_non_sequence_returns() {
        Python::attach(|py| {
            let rates = |body: &str| {
                make_balancer_rate_provider(provider_with(py, "get_rates", body)).get_rates(None)
            };

            assert_eq!(rates("[1, 2]").expect("a list of rates").len(), 2);
            assert_eq!(
                rates("(1, 2)")
                    .expect("the tuple the provider's contract names")
                    .len(),
                2
            );

            for body in ["{}", "''", "b''"] {
                let error = rates(body)
                    .expect_err("a non-sequence return is refused, not read as no rates");
                assert!(matches!(
                    error,
                    degenbot_pools::RateProviderError::FetchFailed
                ));
            }
        });
    }

    /// The Curve data provider's list reads name `iterable[int]`, and the Python
    /// providers return lists or tuples: a dict, a string or empty bytes iterate
    /// to nothing and would read as a coin list of zero length rather than a
    /// return the provider never made.
    #[test]
    fn the_curve_data_provider_refuses_non_sequence_returns() {
        Python::attach(|py| {
            let read = |body: &str| {
                PyCurveDataProvider {
                    callback: provider_with(py, "lending_rates", body),
                }
                .read_u256_vec("lending_rates", 1)
            };

            assert_eq!(read("[1, 2]").expect("a list").len(), 2);
            assert_eq!(read("(1, 2)").expect("a tuple").len(), 2);

            for body in ["{}", "''", "b''"] {
                let error =
                    read(body).expect_err("a non-sequence return is refused, not read as no coins");
                assert!(matches!(
                    error,
                    degenbot_pools::CurveDataProviderError::FetchFailed
                ));
            }
        });
    }
}

/// Read-only reserve-pair view exposed to Python.
#[pyclass(name = "ReservePairView", module = "degenbot._ffi")]
pub struct PyReservePairView {
    token0: String,
    token1: String,
    reserve0: U256,
    reserve1: U256,
    update_block: u64,
}

#[pymethods]
impl PyReservePairView {
    #[getter]
    fn token0(&self) -> String {
        self.token0.clone()
    }

    #[getter]
    fn token1(&self) -> String {
        self.token1.clone()
    }

    #[getter]
    fn reserve0(&self, py: Python<'_>) -> PyResult<Py<PyAny>> {
        crate::conversion::alloy::u256_to_py(py, &self.reserve0).map(pyo3::Bound::unbind)
    }

    #[getter]
    fn reserve1(&self, py: Python<'_>) -> PyResult<Py<PyAny>> {
        crate::conversion::alloy::u256_to_py(py, &self.reserve1).map(pyo3::Bound::unbind)
    }

    #[getter]
    fn update_block(&self) -> u64 {
        self.update_block
    }
}

/// The concentrated liquidity tick-map coverage discriminant crossing the FFI:
/// Python compares this enum instead of probing a stringified twin.
/// Mirrors `degenbot_pools::PoolTickCoverage` (the fact's home).
#[pyclass(
    name = "PoolTickCoverage",
    eq,
    hash,
    frozen,
    from_py_object,
    module = "degenbot._ffi"
)]
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum PyPoolTickCoverage {
    Sparse,
    Tracked,
}

impl PyPoolTickCoverage {
    /// Convert from the core enum.
    #[must_use]
    pub const fn from_core(coverage: degenbot_pools::PoolTickCoverage) -> Self {
        match coverage {
            degenbot_pools::PoolTickCoverage::Sparse => Self::Sparse,
            degenbot_pools::PoolTickCoverage::Tracked => Self::Tracked,
        }
    }

    /// The matching core enum.
    #[must_use]
    pub const fn to_core(self) -> degenbot_pools::PoolTickCoverage {
        match self {
            Self::Sparse => degenbot_pools::PoolTickCoverage::Sparse,
            Self::Tracked => degenbot_pools::PoolTickCoverage::Tracked,
        }
    }
}

/// Read-only concentrated-liquidity view exposed to Python.
#[pyclass(name = "ConcentratedLiquidityView", module = "degenbot._ffi")]
pub struct PyConcentratedLiquidityView {
    token0: String,
    token1: String,
    fee: u32,
    tick_spacing: i32,
    sqrt_price_x96: U256,
    liquidity: u128,
    tick: i32,
    update_block: u64,
    tick_data: Vec<(i32, (u128, i128, u64))>,
    tick_bitmap_words: Vec<i32>,
    tick_data_block: u64,
    coverage: PyPoolTickCoverage,
}

#[pymethods]
impl PyConcentratedLiquidityView {
    #[getter]
    fn token0(&self) -> String {
        self.token0.clone()
    }

    #[getter]
    fn token1(&self) -> String {
        self.token1.clone()
    }

    #[getter]
    fn fee(&self) -> u32 {
        self.fee
    }

    #[getter]
    fn tick_spacing(&self) -> i32 {
        self.tick_spacing
    }

    #[getter]
    fn sqrt_price_x96(&self, py: Python<'_>) -> PyResult<Py<PyAny>> {
        crate::conversion::alloy::u256_to_py(py, &self.sqrt_price_x96).map(pyo3::Bound::unbind)
    }

    #[getter]
    fn liquidity(&self) -> u128 {
        self.liquidity
    }

    #[getter]
    fn tick(&self) -> i32 {
        self.tick
    }

    #[getter]
    fn update_block(&self) -> u64 {
        self.update_block
    }

    #[getter]
    fn tick_data_block(&self) -> u64 {
        self.tick_data_block
    }

    #[getter]
    fn coverage(&self) -> PyPoolTickCoverage {
        self.coverage
    }

    #[getter]
    fn tick_data(&self, py: Python<'_>) -> PyResult<Py<PyAny>> {
        let dict = PyDict::new(py);
        for (tick, (gross, net, block)) in &self.tick_data {
            dict.set_item(
                tick,
                PyTuple::new(
                    py,
                    [
                        gross.into_pyobject(py)?.into_any().unbind(),
                        net.into_pyobject(py)?.into_any().unbind(),
                        block.into_pyobject(py)?.into_any().unbind(),
                    ],
                )?,
            )?;
        }
        Ok(dict.into_any().unbind())
    }

    /// The bitmap WORD positions the pool knows (the load-bearing key set).
    /// The per-word bitmap VALUE derives from `tick_data` and is not carried.
    #[getter]
    fn tick_bitmap<'py>(&self, py: Python<'py>) -> PyResult<Bound<'py, PySet>> {
        let set = PySet::empty(py)?;
        for word in &self.tick_bitmap_words {
            set.add(*word)?;
        }
        Ok(set)
    }
}

/// Read-only balance-vector view exposed to Python.
#[pyclass(name = "BalanceVectorView", module = "degenbot._ffi")]
pub struct PyBalanceVectorView {
    tokens: Vec<String>,
    balances: Vec<U256>,
    update_block: u64,
}

#[pymethods]
impl PyBalanceVectorView {
    #[getter]
    fn tokens(&self, py: Python<'_>) -> PyResult<Py<PyAny>> {
        Ok(pyo3::types::PyList::new(py, self.tokens.clone())?
            .into_any()
            .unbind())
    }

    #[getter]
    fn balances(&self, py: Python<'_>) -> PyResult<Py<PyAny>> {
        let py_vals: Vec<Py<PyAny>> = self
            .balances
            .iter()
            .map(|b| crate::conversion::alloy::u256_to_py(py, b).map(pyo3::Bound::unbind))
            .collect::<PyResult<_>>()?;
        Ok(pyo3::types::PyList::new(py, py_vals)?.into_any().unbind())
    }

    #[getter]
    fn n_tokens(&self) -> usize {
        self.tokens.len()
    }

    #[getter]
    fn update_block(&self) -> u64 {
        self.update_block
    }
}

// Family arm views: the structural views above are per-call snapshots — the
// caller reads them and owns the values. The family arms are handles instead —
// the pool handle, narrowed to one registered family — because their methods
// are live state reads and swap calculations, not snapshots of one.
// `PyLiquidityPool::curve` / `balancer_weighted` / `balancer_stable` refuse a
// handle registered under another family, so no arm method re-checks the
// family or answers a wrong-family sentinel.

/// A Python list of `U256` values — the arms' per-token vector wire shape.
fn u256_list(py: Python<'_>, values: &[U256]) -> PyResult<Py<PyAny>> {
    let py_vals: Vec<Py<PyAny>> = values
        .iter()
        .map(|v| crate::conversion::alloy::u256_to_py(py, v).map(pyo3::Bound::unbind))
        .collect::<PyResult<_>>()?;
    Ok(pyo3::types::PyList::new(py, py_vals)?.into_any().unbind())
}

/// The token companion handles for `addresses`, or `None` when one of them
/// resolves to nothing (the caller pre-registers ERC-20s via
/// `Bot.register_token`).
///
/// This is a PROTOCOL call site: a Curve coin list may spell its native coin
/// with the old Vyper all-Es placeholder, and that one spelling translates
/// here (and back, at the coin-read call sites) to the conceptual
/// `NativeToken` (ADR-097 D3) — every other codeless coin stays absent. The
/// raw protocol view never reaches Python.
fn token_handles(
    state: &BotState,
    core: &Arc<StateLock<BotState>>,
    addresses: &[Address],
) -> Option<Vec<PyErc20Token>> {
    addresses
        .iter()
        .map(|address| {
            state
                .has_token(address)
                .then(|| PyErc20Token::new(Arc::clone(core), *address))
        })
        .collect()
}

/// What one projected token slot resolves to: the `Erc20Token | NativeToken`
/// union (ADR-097) before it becomes a Python handle. Plain data so a
/// `BotState` read closure can produce it — the Python object is built after
/// the guard drops, under the GIL.
#[derive(Clone, Copy)]
enum TokenSlot {
    /// A registered ERC-20 token at this contract address.
    Erc20(Address),
    /// The session chain's conceptual native token.
    Native,
}

/// One slot's Python handle: `Erc20Token` or `NativeToken`, the public union.
fn token_slot_object(
    py: Python<'_>,
    core: &Arc<StateLock<BotState>>,
    chain_id: u64,
    slot: TokenSlot,
) -> PyResult<Py<PyAny>> {
    match slot {
        TokenSlot::Erc20(address) => Ok(PyErc20Token::new(Arc::clone(core), address)
            .into_pyobject(py)?
            .into_any()
            .unbind()),
        TokenSlot::Native => Ok(PyNativeToken::new(chain_id)
            .into_pyobject(py)?
            .into_any()
            .unbind()),
    }
}

/// The Curve coin companion handles: [`token_handles`] plus the Curve
/// protocol's own native translation — the all-Es coin of the old Vyper
/// deployments becomes the conceptual `NativeToken` here (and is spelled back
/// only at the coin-read call sites). Zero stays the coin-enumeration
/// terminator upstream and never reaches this projection; any other codeless
/// coin is absent, exactly like an unregistered token.
fn curve_token_handles(state: &BotState, addresses: &[Address]) -> Option<Vec<TokenSlot>> {
    addresses
        .iter()
        .map(|address| {
            if *address == NATIVE_SENTINEL_ALL_ES {
                return Some(TokenSlot::Native);
            }
            state
                .has_token(address)
                .then_some(TokenSlot::Erc20(*address))
        })
        .collect()
}

/// The Curve balance-vector arm of `Pool`, exposed to Python.
#[pyclass(name = "CurveView", module = "degenbot._ffi")]
pub struct PyCurveView {
    pool: PyLiquidityPool,
}

/// Translate a Curve provider failure into a Python exception naming what
/// failed, instead of letting callers read it as a provider-less pool.
#[expect(clippy::needless_pass_by_value)]
fn curve_provider_err(context: &str, error: CurveDataProviderError) -> pyo3::PyErr {
    let reason = match error {
        CurveDataProviderError::FetchFailed => "RPC fetch failed",
        CurveDataProviderError::LengthMismatch => "returned vector length mismatched the pool",
        CurveDataProviderError::Unsupported => "the request is outside the provider's support",
    };
    pyo3::exceptions::PyRuntimeError::new_err(format!(
        "curve data provider {context} failed: {reason}"
    ))
}

impl PyCurveView {
    /// The Curve identity for this handle, mapped through `f`.
    ///
    /// [`PyLiquidityPool::curve`] proved the family before handing out this
    /// view, but the slice lookup reruns under this read guard: an
    /// unregistration can land between the two, and a vanished registration is
    /// a refusal rather than a zero a caller could read as live state.
    fn identity<U>(
        &self,
        py: Python<'_>,
        f: impl FnOnce(&CurvePoolIdentity) -> U + Send,
    ) -> PyResult<U>
    where
        U: Send,
    {
        self.pool.require_slice(py, f)
    }

    /// The Curve state for this handle — [`Self::identity`]'s immutable
    /// state-slice twin.
    fn state<U>(&self, py: Python<'_>, f: impl FnOnce(&CurvePoolState) -> U + Send) -> PyResult<U>
    where
        U: Send,
    {
        self.pool.require_slice(py, f)
    }

    /// Clone-out the stored `CurveDataProvider` (if any), releasing the read
    /// guard before a (potentially re-entrant) provider call.
    fn curve_provider(&self, py: Python<'_>) -> Option<Arc<dyn CurveDataProvider>> {
        let core = Arc::clone(&self.pool.core);
        let pool_id = self.pool.pool_id;
        py.detach(move || curve_data_provider(&core, pool_id))
    }

    /// Read a `Vec<U256>` from the stored Curve data provider via `f`,
    /// converting to a Python list. An empty list means a stored pool has no
    /// provider; a provider failure raises rather than masquerading as one.
    fn read_provider_vec(
        &self,
        py: Python<'_>,
        f: impl Fn(&Arc<dyn CurveDataProvider>) -> Result<Vec<U256>, CurveDataProviderError>,
    ) -> PyResult<Py<PyAny>> {
        let Some(provider) = self.curve_provider(py) else {
            return Ok(pyo3::types::PyList::empty(py).into_any().unbind());
        };
        let values = f(&provider).map_err(|error| curve_provider_err("vector read", error))?;
        u256_list(py, &values)
    }

    /// Read a single `U256` from the stored Curve data provider via `f`,
    /// converting to a Python int. `None` means no stored provider; a provider
    /// failure raises instead of reporting the pool as provider-less.
    fn read_provider_opt(
        &self,
        py: Python<'_>,
        f: impl Fn(&Arc<dyn CurveDataProvider>) -> Result<U256, CurveDataProviderError>,
    ) -> PyResult<Option<Py<PyAny>>> {
        let Some(provider) = self.curve_provider(py) else {
            return Ok(None);
        };
        let value = f(&provider).map_err(|error| curve_provider_err("scalar read", error))?;
        Ok(Some(
            crate::conversion::alloy::u256_to_py(py, &value)?.unbind(),
        ))
    }
}

#[pymethods]
impl PyCurveView {
    /// Curve A-ramping: `(initial_a, future_a, initial_a_time,
    /// future_a_time, create_timestamp)` — `None` for a non-ramping pool.
    /// Each element is the option value so a non-ramping pool reports `None`
    /// for every field instead of a sentinel zero.
    // The nested-`Option` tuple is the Python-facing Curve ramp shape.
    #[expect(clippy::type_complexity)]
    fn a_ramp(
        &self,
        py: Python<'_>,
    ) -> PyResult<(
        Option<u128>,
        Option<u128>,
        Option<u64>,
        Option<u64>,
        Option<u64>,
    )> {
        self.identity(py, |id| {
            (
                id.initial_a_coefficient,
                id.future_a_coefficient,
                id.initial_a_coefficient_time,
                id.future_a_coefficient_time,
                id.create_timestamp,
            )
        })
    }

    /// Curve crypto-pool fees: `(fee_gamma, mid_fee, offpeg_fee_multiplier,
    /// out_fee, gamma)` — `None` for a standard stableswap pool.
    // The nested-`Option` tuple is the Python-facing Curve fee shape.
    #[expect(clippy::type_complexity)]
    fn crypto_fees(
        &self,
        py: Python<'_>,
    ) -> PyResult<(
        Option<u64>,
        Option<u64>,
        Option<u64>,
        Option<u64>,
        Option<u64>,
    )> {
        self.identity(py, |id| {
            (
                id.fee_gamma,
                id.mid_fee,
                id.offpeg_fee_multiplier,
                id.out_fee,
                id.gamma,
            )
        })
    }

    /// Curve dedicated LP token address (EIP-55 checksummed) — `None` when the
    /// pool token itself is the LP.
    fn lp_token(&self, py: Python<'_>) -> PyResult<Option<String>> {
        self.identity(py, |id| {
            id.lp_token
                .map(|address| address_utils::address_to_checksum_string(&address))
        })
    }

    /// Curve per-token `use_lending` flags.
    #[getter]
    fn use_lending(&self, py: Python<'_>) -> PyResult<Vec<bool>> {
        self.identity(py, |id| id.use_lending.to_vec())
    }

    /// Curve per-token `precision_multipliers` (one `U256` per token).
    #[getter]
    fn precision_multipliers(&self, py: Python<'_>) -> PyResult<Py<PyAny>> {
        let multipliers = self.identity(py, |id| id.precision_multipliers.to_vec())?;
        u256_list(py, &multipliers)
    }

    /// Whether a Curve data-provider I/O trait object is stored on this pool's
    /// state. `False` for a Curve pool registered without a provider (the
    /// no-I/O fixture case).
    #[getter]
    fn has_data_provider(&self, py: Python<'_>) -> PyResult<bool> {
        self.state(py, |state| state.data_provider.is_some())
    }

    /// Curve amplification coefficient `A` (raw).
    #[getter]
    fn a_coefficient(&self, py: Python<'_>) -> PyResult<u128> {
        self.identity(py, |id| id.a_coefficient)
    }

    /// Curve swap fee (`FEE_DENOMINATOR` units).
    #[getter]
    fn fee(&self, py: Python<'_>) -> PyResult<u64> {
        self.identity(py, |id| id.fee)
    }

    /// Curve admin-fee share (`FEE_DENOMINATOR` units).
    #[getter]
    fn admin_fee(&self, py: Python<'_>) -> PyResult<u64> {
        self.identity(py, |id| id.admin_fee)
    }

    /// Curve rate multipliers (one `U256` per token).
    #[getter]
    fn rate_multipliers(&self, py: Python<'_>) -> PyResult<Py<PyAny>> {
        let multipliers = self.identity(py, |id| id.rate_multipliers.to_vec())?;
        u256_list(py, &multipliers)
    }

    /// Curve `swap_style` discriminant (`PoolStrategies.swap_style.value`).
    ///
    /// The stored axis is typed in the core; this reader projects it back onto
    /// the discriminant the Python enum's `.value` carries.
    #[getter]
    fn swap_style(&self, py: Python<'_>) -> PyResult<u8> {
        self.identity(py, |id| id.swap_style as u8)
    }

    /// Curve `lending_rate_style` discriminant.
    #[getter]
    fn lending_rate_style(&self, py: Python<'_>) -> PyResult<u8> {
        self.identity(py, |id| id.lending_rate_style as u8)
    }

    /// Curve `d_variant` discriminant.
    #[getter]
    fn d_variant(&self, py: Python<'_>) -> PyResult<u8> {
        self.identity(py, |id| id.d_variant as u8)
    }

    /// Curve `y_variant` member name (`"STANDARD"` / `"VARIANT_0"` /
    /// `"VARIANT_1"`).
    ///
    /// A NAME, not the discriminant: the driver rebuilds its enum by name
    /// (`YVariant[handle.y_variant]`), so the spelling the core hands back is
    /// checked by the lookup instead of trusted as a byte.
    #[getter]
    fn y_variant(&self, py: Python<'_>) -> PyResult<&'static str> {
        self.identity(py, |id| id.y_variant.name())
    }

    /// Curve `yd_variant` member name (`"STANDARD"` / `"VARIANT_0"`).
    #[getter]
    fn yd_variant(&self, py: Python<'_>) -> PyResult<&'static str> {
        self.identity(py, |id| id.yd_variant.name())
    }

    /// Curve `metapool_rate_style` discriminant.
    #[getter]
    fn metapool_rate_style(&self, py: Python<'_>) -> PyResult<u8> {
        self.identity(py, |id| id.metapool_rate_style as u8)
    }

    /// Curve `metapool_underlying_style` discriminant.
    #[getter]
    fn metapool_underlying_style(&self, py: Python<'_>) -> PyResult<u8> {
        self.identity(py, |id| id.metapool_underlying_style as u8)
    }

    /// Curve base-pool address (EIP-55 checksummed). `None` for plain pools.
    fn base_pool_address(&self, py: Python<'_>) -> PyResult<Option<String>> {
        self.identity(py, |id| {
            id.base_pool
                .map(|address| address_utils::address_to_checksum_string(&address))
        })
    }

    /// The pool's token companion handles, resolved via the shared `BotState`
    /// token registry. `None` when a token is not registered (the companion
    /// wraps each handle as `Erc20Token` or `NativeToken`). The all-Es coin
    /// of the old Vyper deployments projects as the conceptual `NativeToken`.
    fn get_tokens(&self, py: Python<'_>) -> PyResult<Option<Vec<Py<PyAny>>>> {
        let tokens = self.identity(py, |id| id.tokens.clone())?;
        let slots = self
            .pool
            .with_state(py, move |state| curve_token_handles(state, &tokens));
        let chain_id = self.pool.chain_id;
        let core = Arc::clone(&self.pool.core);
        slots
            .map(|slots| {
                slots
                    .into_iter()
                    .map(|slot| token_slot_object(py, &core, chain_id, slot))
                    .collect()
            })
            .transpose()
    }

    /// The pool's *underlying* token companion handles (metapool coins beneath
    /// the base-pool intermediaries). `None` for a plain pool, or when an
    /// underlying token is not registered.
    fn get_tokens_underlying(&self, py: Python<'_>) -> PyResult<Option<Vec<Py<PyAny>>>> {
        let Some(underlying) = self.identity(py, |id| id.tokens_underlying.clone())? else {
            return Ok(None);
        };
        let slots = self
            .pool
            .with_state(py, move |state| curve_token_handles(state, &underlying));
        let chain_id = self.pool.chain_id;
        let core = Arc::clone(&self.pool.core);
        slots
            .map(|slots| {
                slots
                    .into_iter()
                    .map(|slot| token_slot_object(py, &core, chain_id, slot))
                    .collect()
            })
            .transpose()
    }

    /// The pool's dedicated LP-token companion handle. `None` ⇔ the pool token
    /// is itself the LP (the common plain-pool case; the companion falls back to
    /// `tokens[0]`), or the LP token is not registered.
    fn get_lp_token(&self, py: Python<'_>) -> PyResult<Option<PyErc20Token>> {
        let Some(lp) = self.identity(py, |id| id.lp_token)? else {
            return Ok(None);
        };
        let core = Arc::clone(&self.pool.core);
        Ok(self.pool.with_state(py, move |state| {
            state
                .has_token(&lp)
                .then(|| PyErc20Token::new(Arc::clone(&core), lp))
        }))
    }

    /// The pool's raw ERC-20 coin addresses in canonical order. Unlike
    /// `get_tokens`, this does NOT require the tokens to be registered
    /// first — it is the builder/companion-orchestration seam that lets a caller
    /// construct ERC20 companions *before* `from_handle`.
    fn token_addresses(&self, py: Python<'_>) -> PyResult<Vec<String>> {
        self.identity(py, |id| {
            id.tokens
                .iter()
                .map(address_utils::address_to_checksum_string)
                .collect()
        })
    }

    /// The pool's raw *underlying* coin addresses (metapool coins beneath the
    /// base-pool intermediaries). `None` for a plain pool. Not
    /// registration-gated (twin of `token_addresses`).
    fn token_addresses_underlying(&self, py: Python<'_>) -> PyResult<Option<Vec<String>>> {
        self.identity(py, |id| {
            id.tokens_underlying.as_ref().map(|underlying| {
                underlying
                    .iter()
                    .map(address_utils::address_to_checksum_string)
                    .collect()
            })
        })
    }

    /// The pool's raw dedicated LP-token address, or `None` if the pool token is
    /// itself the LP. Not registration-gated (twin of `token_addresses`).
    fn lp_token_address(&self, py: Python<'_>) -> PyResult<Option<String>> {
        self.identity(py, |id| {
            id.lp_token
                .map(|address| address_utils::address_to_checksum_string(&address))
        })
    }

    /// **The go-between.** A `Pool` handle over this metapool's
    /// *base pool*, sharing the same `BotState` core. Resolves the stored
    /// `base_pool` address through the existing `pool_id_by_address` index — no
    /// Python registry needed. `None` for plain pools or when the base pool
    /// isn't registered. The companion recurses:
    /// `CurveStableswapPool.from_handle(handle.curve().base_pool())`.
    fn base_pool(&self, py: Python<'_>) -> PyResult<Option<PyLiquidityPool>> {
        let Some(base_address) = self.identity(py, |id| id.base_pool)? else {
            return Ok(None);
        };
        let core = Arc::clone(&self.pool.core);
        let chain_id = self.pool.chain_id;
        Ok(self.pool.with_state(py, move |state| {
            let base_id = state.pool_id_by_address(&base_address)?;
            // The read guard releases when this returns; `new` takes no lock.
            Some(PyLiquidityPool::new(Arc::clone(&core), base_id, chain_id))
        }))
    }

    /// Rust-owned Curve stableswap `get_dy(i, j, dx, block_number,
    /// override_balances)` on this arm's pool — the single-call shape the
    /// companion `CurveStableswapPool.get_dy` delegates to. Mirrors
    /// `PyBot.curve_get_dy` but bound to the handle's `pool_id`, so a swap runs
    /// start-to-finish with no Python provider / cache / calculator.
    #[pyo3(signature = (i, j, dx, block_number, override_balances=None))]
    fn get_dy(
        &self,
        py: Python<'_>,
        i: usize,
        j: usize,
        dx: &Bound<'_, PyAny>,
        block_number: u64,
        override_balances: Option<&Bound<'_, PyAny>>,
    ) -> PyResult<Py<PyAny>> {
        let amount = crate::conversion::alloy::extract_python_u256(dx)?;
        let overrides = match override_balances {
            Some(list) => {
                let cast = list.cast::<pyo3::types::PyList>().map_err(|_| {
                    pyo3::exceptions::PyTypeError::new_err("override_balances must be a list[int]")
                })?;
                Some(crate::bot::extract_u256_list(cast)?)
            }
            None => None,
        };

        let result = self.pool.with_state(py, |core| {
            core.get_dy(
                self.pool.pool_id,
                i,
                j,
                amount,
                block_number,
                overrides.as_deref(),
            )
        });

        let out = match result {
            Ok(v) => v,
            Err(CurveInputsError::NoLiquidity) => {
                return Err(curve_no_liquidity_error(
                    py,
                    "One or more of the tokens has a zero balance.",
                ));
            }
            Err(e) => {
                return Err(pyo3::exceptions::PyValueError::new_err(format!(
                    "Curve get_dy failure: {e:?}"
                )));
            }
        };
        Ok(crate::conversion::alloy::u256_to_py(py, &out)?.unbind())
    }

    /// Rust-owned Curve metapool `get_dy_underlying(i, j, dx, block_number,
    /// override_balances)` on this arm's pool — the single-call shape the
    /// companion `CurveStableswapPool._get_dy_underlying` delegates to.
    /// Base-pool ops go through the Rust port (`BotCurveBasePoolPort`).
    #[pyo3(signature = (i, j, dx, block_number, override_balances=None))]
    fn get_dy_underlying(
        &self,
        py: Python<'_>,
        i: usize,
        j: usize,
        dx: &Bound<'_, PyAny>,
        block_number: u64,
        override_balances: Option<&Bound<'_, PyAny>>,
    ) -> PyResult<Py<PyAny>> {
        let amount = crate::conversion::alloy::extract_python_u256(dx)?;
        let overrides = match override_balances {
            Some(list) => {
                let cast = list.cast::<pyo3::types::PyList>().map_err(|_| {
                    pyo3::exceptions::PyTypeError::new_err("override_balances must be a list[int]")
                })?;
                Some(crate::bot::extract_u256_list(cast)?)
            }
            None => None,
        };

        let result = self.pool.with_state(py, |core| {
            core.get_dy_underlying(
                self.pool.pool_id,
                i,
                j,
                amount,
                block_number,
                overrides.as_deref(),
            )
        });

        let out = match result {
            Ok(v) => v,
            Err(CurveInputsError::NoLiquidity) => {
                return Err(curve_no_liquidity_error(
                    py,
                    "One or more of the tokens has a zero balance.",
                ));
            }
            Err(e) => {
                return Err(pyo3::exceptions::PyValueError::new_err(format!(
                    "Curve get_dy_underlying failure: {e:?}"
                )));
            }
        };
        Ok(crate::conversion::alloy::u256_to_py(py, &out)?.unbind())
    }

    /// Rust-owned Curve `calc_token_amount(amounts, deposit, block_number)` on
    /// this arm's pool — the single-call shape the companion
    /// `CurveStableswapPool.calc_token_amount` delegates to. No Python provider
    /// / cache / calculator on the path.
    fn calc_token_amount(
        &self,
        py: Python<'_>,
        amounts: &Bound<'_, PyAny>,
        deposit: bool,
        block_number: u64,
    ) -> PyResult<Py<PyAny>> {
        let cast = amounts
            .cast::<pyo3::types::PyList>()
            .map_err(|_| pyo3::exceptions::PyTypeError::new_err("amounts must be a list[int]"))?;
        let amounts = crate::bot::extract_u256_list(cast)?;

        let result = self.pool.with_state(py, |core| {
            core.calc_token_amount(self.pool.pool_id, &amounts, deposit, block_number)
        });

        let out = match result {
            Ok(v) => v,
            Err(e) => {
                return Err(pyo3::exceptions::PyValueError::new_err(format!(
                    "Curve calc_token_amount failure: {e:?}"
                )));
            }
        };
        Ok(crate::conversion::alloy::u256_to_py(py, &out)?.unbind())
    }

    /// Rust-owned Curve `calc_withdraw_one_coin(token_amount, i,
    /// block_number)` on this arm's pool — the single-call shape the companion
    /// `CurveStableswapPool.calc_withdraw_one_coin` delegates to. Returns only
    /// the coin-`i` `dy` (the companion's extra tuple fields aren't consumed
    /// anywhere).
    fn calc_withdraw_one_coin(
        &self,
        py: Python<'_>,
        token_amount: &Bound<'_, PyAny>,
        i: usize,
        block_number: u64,
    ) -> PyResult<Py<PyAny>> {
        let token_amount = crate::conversion::alloy::extract_python_u256(token_amount)?;

        let result = self.pool.with_state(py, |core| {
            core.calc_withdraw_one_coin(self.pool.pool_id, token_amount, i, block_number)
        });

        let out = match result {
            Ok(v) => v,
            Err(e) => {
                return Err(pyo3::exceptions::PyValueError::new_err(format!(
                    "Curve calc_withdraw_one_coin failure: {e:?}"
                )));
            }
        };
        Ok(crate::conversion::alloy::u256_to_py(py, &out)?.unbind())
    }

    // Data-provider read-throughs, so the companion's `PerBlockCache` reads
    // through the stored trait object rather than holding a Python provider
    // mirror (the Balancer `_HandleRateProviderAdapter` shape). No provider
    // stored — or a provider error — answers `None`/empty, so the Python calc
    // path raises the `MissingCurveData` it already expects.

    fn fetch_block_number(&self, py: Python<'_>) -> PyResult<Option<u64>> {
        let Some(provider) = self.curve_provider(py) else {
            return Ok(None);
        };
        provider
            .block_number()
            .map(Some)
            .map_err(|error| curve_provider_err("block_number", error))
    }

    fn fetch_block_timestamp(&self, py: Python<'_>, block_number: u64) -> PyResult<Option<u64>> {
        let Some(provider) = self.curve_provider(py) else {
            return Ok(None);
        };
        provider
            .block_timestamp(block_number)
            .map(Some)
            .map_err(|error| curve_provider_err("block_timestamp", error))
    }

    fn fetch_token_balance(
        &self,
        py: Python<'_>,
        token_address: &str,
        holder_address: &str,
        block_number: u64,
    ) -> PyResult<Option<Py<PyAny>>> {
        let Some(provider) = self.curve_provider(py) else {
            return Ok(None);
        };
        let token = address_utils::parse_address(token_address).map_err(|error| {
            pyo3::exceptions::PyValueError::new_err(format!(
                "token_address {token_address:?} is not an address: {error}"
            ))
        })?;
        let holder = address_utils::parse_address(holder_address).map_err(|error| {
            pyo3::exceptions::PyValueError::new_err(format!(
                "holder_address {holder_address:?} is not an address: {error}"
            ))
        })?;
        let value = provider
            .token_balance(token, holder, block_number)
            .map_err(|error| curve_provider_err("token_balance", error))?;
        Ok(Some(
            crate::conversion::alloy::u256_to_py(py, &value)?.unbind(),
        ))
    }

    fn fetch_token_total_supply(
        &self,
        py: Python<'_>,
        token_address: &str,
        block_number: u64,
    ) -> PyResult<Option<Py<PyAny>>> {
        let Some(provider) = self.curve_provider(py) else {
            return Ok(None);
        };
        let token = address_utils::parse_address(token_address).map_err(|error| {
            pyo3::exceptions::PyValueError::new_err(format!(
                "token_address {token_address:?} is not an address: {error}"
            ))
        })?;
        let value = provider
            .token_total_supply(token, block_number)
            .map_err(|error| curve_provider_err("token_total_supply", error))?;
        Ok(Some(
            crate::conversion::alloy::u256_to_py(py, &value)?.unbind(),
        ))
    }

    fn fetch_lending_rates(&self, py: Python<'_>, block_number: u64) -> PyResult<Py<PyAny>> {
        self.read_provider_vec(py, |p| p.lending_rates(block_number))
    }

    fn fetch_d(&self, py: Python<'_>, block_number: u64) -> PyResult<Option<Py<PyAny>>> {
        self.read_provider_opt(py, |p| p.invariant_d(block_number))
    }

    fn fetch_gamma(&self, py: Python<'_>, block_number: u64) -> PyResult<Option<Py<PyAny>>> {
        self.read_provider_opt(py, |p| p.gamma(block_number))
    }

    fn fetch_price_scale(&self, py: Python<'_>, block_number: u64) -> PyResult<Py<PyAny>> {
        self.read_provider_vec(py, |p| p.price_scale(block_number))
    }

    fn fetch_admin_balances(&self, py: Python<'_>, block_number: u64) -> PyResult<Py<PyAny>> {
        self.read_provider_vec(py, |p| p.admin_balances(block_number))
    }

    fn fetch_redemption_price(
        &self,
        py: Python<'_>,
        block_number: u64,
    ) -> PyResult<Option<Py<PyAny>>> {
        self.read_provider_opt(py, |p| p.redemption_price(block_number))
    }

    fn fetch_base_cache_updated(&self, py: Python<'_>, block_number: u64) -> PyResult<Option<u64>> {
        let Some(provider) = self.curve_provider(py) else {
            return Ok(None);
        };
        provider
            .base_cache_updated(block_number)
            .map(Some)
            .map_err(|error| curve_provider_err("base_cache_updated", error))
    }

    fn fetch_base_virtual_price(
        &self,
        py: Python<'_>,
        block_number: u64,
    ) -> PyResult<Option<Py<PyAny>>> {
        self.read_provider_opt(py, |p| p.base_virtual_price(block_number))
    }

    fn fetch_virtual_price(
        &self,
        py: Python<'_>,
        block_number: u64,
    ) -> PyResult<Option<Py<PyAny>>> {
        self.read_provider_opt(py, |p| p.virtual_price(block_number))
    }
}

/// The Balancer-weighted balance-vector arm of `Pool`, exposed to Python.
#[pyclass(name = "BalancerWeightedView", module = "degenbot._ffi")]
pub struct PyBalancerWeightedView {
    pool: PyLiquidityPool,
}

impl PyBalancerWeightedView {
    /// The Balancer-weighted identity for this handle, mapped through `f` —
    /// [`PyCurveView::identity`]'s contract, over this arm's slice.
    fn identity<U>(
        &self,
        py: Python<'_>,
        f: impl FnOnce(&BalancerWeightedPoolIdentity) -> U + Send,
    ) -> PyResult<U>
    where
        U: Send,
    {
        self.pool.require_slice(py, f)
    }
}

#[pymethods]
impl PyBalancerWeightedView {
    /// The pool's token companion handles, resolved via the shared `BotState`
    /// token registry. `None` when a token is not registered (the caller
    /// pre-registers them via `Bot.register_token`).
    fn get_tokens(&self, py: Python<'_>) -> PyResult<Option<Vec<PyErc20Token>>> {
        let tokens = self.identity(py, |id| id.tokens.clone())?;
        let core = Arc::clone(&self.pool.core);
        Ok(self
            .pool
            .with_state(py, move |state| token_handles(state, &core, &tokens)))
    }

    /// Balancer V2 pool contract address (EIP-55 checksummed hex).
    #[getter]
    fn address(&self, py: Python<'_>) -> PyResult<String> {
        self.identity(py, |id| {
            address_utils::address_to_checksum_string(&id.address)
        })
    }

    /// Balancer V2 vault contract address (EIP-55 checksummed hex).
    #[getter]
    fn vault(&self, py: Python<'_>) -> PyResult<String> {
        self.identity(py, |id| {
            address_utils::address_to_checksum_string(&id.vault)
        })
    }

    /// Balancer V2 pool ID (validated 32 bytes).
    #[getter]
    fn pool_id<'py>(&self, py: Python<'py>) -> PyResult<Bound<'py, PyBytes>> {
        let pool_id = self.identity(py, |id| id.pool_id)?;
        Ok(PyBytes::new(py, &pool_id))
    }

    /// Balancer weighted denormalized weights (one `U256` per token).
    #[getter]
    fn weights(&self, py: Python<'_>) -> PyResult<Py<PyAny>> {
        let weights = self.identity(py, |id| id.weights.to_vec())?;
        u256_list(py, &weights)
    }

    /// Balancer weighted scaling factors (one `U256` per token).
    #[getter]
    fn scaling_factors(&self, py: Python<'_>) -> PyResult<Py<PyAny>> {
        let factors = self.identity(py, |id| id.scaling_factors.to_vec())?;
        u256_list(py, &factors)
    }

    /// Balancer weighted swap fee (fixed-point, 1e18 scale).
    #[getter]
    fn swap_fee(&self, py: Python<'_>) -> PyResult<u128> {
        self.identity(py, |id| id.swap_fee)
    }

    /// Balancer weighted Math pool implementation version (1 or 2).
    #[getter]
    fn pow_version(&self, py: Python<'_>) -> PyResult<u8> {
        self.identity(py, |id| id.pow_version)
    }
}

/// The Balancer-stable balance-vector arm of `Pool`, exposed to Python.
#[pyclass(name = "BalancerStableView", module = "degenbot._ffi")]
pub struct PyBalancerStableView {
    pool: PyLiquidityPool,
}

impl PyBalancerStableView {
    /// The Balancer-stable identity for this handle, mapped through `f` —
    /// [`PyCurveView::identity`]'s contract, over this arm's slice.
    fn identity<U>(
        &self,
        py: Python<'_>,
        f: impl FnOnce(&BalancerStablePoolIdentity) -> U + Send,
    ) -> PyResult<U>
    where
        U: Send,
    {
        self.pool.require_slice(py, f)
    }

    /// The Balancer-stable state for this handle — [`Self::identity`]'s
    /// immutable state-slice twin.
    fn state<U>(
        &self,
        py: Python<'_>,
        f: impl FnOnce(&BalancerStablePoolState) -> U + Send,
    ) -> PyResult<U>
    where
        U: Send,
    {
        self.pool.require_slice(py, f)
    }
}

#[pymethods]
impl PyBalancerStableView {
    /// The pool's token companion handles (one per token, including BPT for
    /// Composable). `None` when a token is not registered (the caller
    /// pre-registers them via `Bot.register_token`).
    fn get_tokens(&self, py: Python<'_>) -> PyResult<Option<Vec<PyErc20Token>>> {
        let tokens = self.identity(py, |id| id.tokens.clone())?;
        let core = Arc::clone(&self.pool.core);
        Ok(self
            .pool
            .with_state(py, move |state| token_handles(state, &core, &tokens)))
    }

    /// The BPT index for a `ComposableStable` pool. `None` for a `MetaStable`
    /// pool, where the absent BPT index is a valid value — `invariant_version`
    /// distinguishes the two.
    #[getter]
    fn bpt_index(&self, py: Python<'_>) -> PyResult<Option<usize>> {
        self.identity(py, |id| id.bpt_idx)
    }

    /// Amplification coefficient `amp` (immutable after registration — A
    /// ramping is resolved by the builder at registration).
    #[getter]
    fn amp(&self, py: Python<'_>) -> PyResult<u128> {
        self.identity(py, |id| id.amp)
    }

    /// `invariant_version` discriminator (1 = V1 always-roundDown `D_P`
    /// accumulation; 2 = V2 roundUp-param `P_D` accumulation) — the
    /// systematic-1-wei-error guard.
    #[getter]
    fn invariant_version(&self, py: Python<'_>) -> PyResult<u8> {
        self.identity(py, |id| id.invariant_version)
    }

    /// Balancer V2 stable pool's Vault singleton (EIP-55 checksummed).
    #[getter]
    fn vault(&self, py: Python<'_>) -> PyResult<String> {
        self.identity(py, |id| {
            address_utils::address_to_checksum_string(&id.vault)
        })
    }

    /// Balancer V2 stable pool ID (validated 32 bytes).
    #[getter]
    fn pool_id<'py>(&self, py: Python<'py>) -> PyResult<Bound<'py, PyBytes>> {
        let pool_id = self.identity(py, |id| id.pool_id)?;
        Ok(PyBytes::new(py, &pool_id))
    }

    /// Balancer stable scaling factors (one ``U256`` per token,
    /// rate-multiplied).
    #[getter]
    fn scaling_factors(&self, py: Python<'_>) -> PyResult<Py<PyAny>> {
        let factors = self.identity(py, |id| id.scaling_factors.to_vec())?;
        u256_list(py, &factors)
    }

    /// Balancer stable swap fee (fraction of `FEE_DENOMINATOR=1e18`).
    #[getter]
    fn swap_fee(&self, py: Python<'_>) -> PyResult<u128> {
        self.identity(py, |id| id.swap_fee)
    }

    /// Whether the stored rate provider is static (performs no I/O) — `True`
    /// when no provider was registered (the static ``1e18`` fallback). Drives
    /// the Python companion's `requires_io_at_calculation_time` /
    /// `_should_warn_stale_rates` flags.
    #[getter]
    fn rate_provider_is_static(&self, py: Python<'_>) -> PyResult<bool> {
        self.state(py, |state| {
            state
                .rate_provider
                .as_ref()
                .is_none_or(|provider| provider.is_static())
        })
    }

    /// Fetch rates from the stored rate provider at ``block_identifier``
    /// (``None`` ⇔ latest), falling back to the static ``1e18`` per token when
    /// none was registered.
    ///
    /// Raises:
    ///     `ValueError`: If the dynamic provider fetch failed.
    fn fetch_rates(&self, py: Python<'_>, block_identifier: Option<u64>) -> PyResult<Vec<u128>> {
        let provider = self.state(py, |state| state.rate_provider.clone())?;
        let Some(provider) = provider else {
            // Static 1e18 fallback — one per token.
            let n_tokens = self.identity(py, |id| id.tokens.len())?;
            return Ok(vec![1_000_000_000_000_000_000u128; n_tokens]);
        };
        let rates = provider
            .get_rates(block_identifier)
            .map_err(|_e| pyo3::exceptions::PyValueError::new_err("rate provider fetch failed"))?;
        Ok(rates.into_iter().map(|r| r.to::<u128>()).collect())
    }
}
