//! Distinct Python exception types for the engine-wrapper surface.
//!
//! `create_exception!` registers the Rust type in *this* module
//! (`crate::bot::engine::errors`); `engine::mod` re-exports them so the root
//! `#[pymodule]`
//! and the sibling concern files reference them as `crate::bot::engine::*`.

use crate::prelude::*;
use degenbot_pools::BuildFailure;
use pyo3::types::PyAny;
use pyo3::{create_exception, PyErr, PyTypeInfo};

// Distinct Python exception types for the two verification failure
// categories. Both subclass `RuntimeError` so existing
// `except RuntimeError` handlers keep catching them, but they let callers
// classify by *type* instead of string matching on "tick data mismatch" —
// a string match masks RPC/transport errors that should surface loudly
// (an unverifiable pool is no safer to operate on than a mismatched one).
//
// - `VerificationMismatchError`: the engine's tick data does NOT match
//   on-chain. Fatal — the bot must shut down rather than trade on stale data.
// - `VerificationRpcError`: the verification RPC could not be performed
//   (provider construction failure OR a per-call RPC transport failure).
//   Not safe to silently skip; surfaced as a distinct type so the
//   caller can choose retry/backoff vs abort without re-introducing the
//   swallowing bug.
//
// Per-call RPC transport failures inside `liquidity_verifier` are the
// one refusal vocabulary's `VerifyOrigin::Transport` class, mapped to
// `VerificationRpcError` (never flattened to a mismatch). The distinction here
// covers the `VerifyOrigin::ProviderConstruction` category AND the
// `VerifyOrigin::Transport` (per-call transport) category the seam routes to
// the retryable `VerificationRpcError`.
create_exception!(
    degenbot._ffi,
    VerificationMismatchError,
    pyo3::exceptions::PyRuntimeError,
    "A verification mismatch: the engine's tick data does not match on-chain state."
);
create_exception!(
    degenbot._ffi,
    VerificationRpcError,
    pyo3::exceptions::PyRuntimeError,
    "An RPC/transport error during on-chain verification (e.g. provider construction failed)."
);

// The construction route's LOUD refusal (ADR-055 D4):
// a family-level stable construction refusal — no route rung serves the
// pool's factory, the factory has no built-in DEX preset, no identity
// selector answered, or CREATE2 verification failed. The registration unit
// re-raises this type (never swallowed into the next route rung and never
// counted as a benign skip): aborting loudly is the whole point of the
// loud-abort rule. Distinct from `PoolRegistrationError` (admission refusals
// of an OTHERWISE-served family keep skip semantics there).
create_exception!(
    degenbot._ffi,
    UnsupportedPoolFamilyError,
    pyo3::exceptions::PyRuntimeError,
    "A construction route refused a pool whose factory no rung serves (no built-in DEX variant preset, no identity selector answered, or CREATE2 verification failed). Loud typed abort under the loud-abort rule (ADR-055 D4) — never a silent skip."
);

// V4 pool-admission refusals. The Rust core refuses
// amount-modifying-hook, dynamic-fee, and high-static-fee pools as a
// *correctness floor* (the solver's V3-concentrated-liquidity math assumes no hook
// intervention + a fixed fee; the cmd_executor encodes fee as u16 so
// fees > 65535 are un-encodable). Per ADR-005 that floor must protect a
// standalone Rust consumer, so the refusal lives in
// `BotState::register_v4_pool` and surfaces here as typed exceptions. All the pool-registration admission refusals subclass
// `PoolRegistrationError` (which subclasses `PyValueError`) — unified
// the family so `except PoolRegistrationError:` catches every admission
// refusal across V2/V3/V4 (already-registered + spec violation + V4 hook +
// V4 dynamic fee), and the older V4-specific names (`HookedPoolRejectedError` /
// `DynamicFeePoolRejectedError`) reparent under `PoolRegistrationError` so a
// broader catch keeps working AND classification is by type.
//
// The unified hierarchy:
//
//   ValueError
//   └─ PoolRegistrationError
//      ├─ HookedPoolRejectedError                    (V4 admission —
//      │                                              amount-modifying hook)
//      ├─ DynamicFeePoolRejectedError                (V4 admission — dynamic fee)
//      ├─ HighFeePoolRejectedError                   (V4 admission — static
//      │                                              fee > 65535)
//      ├─ PoolAlreadyRegisteredError                (V2/V3/V4 — duplicate
//      │                                              address at registration)
//      ├─ SpecViolationError                        (V2/V3/V4 — out-of-spec
//      │                                              field: sqrt/tick/fee/
//      │                                              tickSpacing/reserve)
//      ├─ PoolBuildRpcError                         (build — the I/O read
//      │                                              itself failed: retryable)
//      └─ PoolBuildDecodeError                      (build — the read succeeded
//                                                     but its value is invalid:
//                                                     permanent for that state)
create_exception!(
    degenbot._ffi,
    PoolRegistrationError,
    pyo3::exceptions::PyValueError,
    "A pool was refused at registration (duplicate address, out-of-spec field, V4 amount-modifying hook, V4 dynamic fee, or V4 high static fee > 65535). Subclasses classify the specific admission reason so build_paths skips rejected pools by type, not string matching."
);
create_exception!(
    degenbot._ffi,
    HookedPoolRejectedError,
    crate::bot::engine::PoolRegistrationError,
    "A V4 pool with an amount-modifying hook was rejected at registration: the solver's concentrated liquidity math assumes no hook intervention."
);
create_exception!(
    degenbot._ffi,
    DynamicFeePoolRejectedError,
    crate::bot::engine::PoolRegistrationError,
    "A V4 pool with a dynamic fee was rejected at registration: the solver assumes a fixed fee."
);
create_exception!(
    degenbot._ffi,
    HighFeePoolRejectedError,
    crate::bot::engine::PoolRegistrationError,
    "A V4 pool whose static fee exceeds the cmd_executor's 2-byte encoding limit (fee > 65535) was rejected at registration: the executor encodes fee as u16 in both V4_SWAP_COMPACT and V4_SWAP_DYNAMIC, so such pools cannot be encoded."
);
create_exception!(
    degenbot._ffi,
    PoolAlreadyRegisteredError,
    crate::bot::engine::PoolRegistrationError,
    "A pool at this address is already registered. Subclasses PoolRegistrationError (a wiring/programming error surfaced at admission time, distinct from per-field spec violations / V4 admission categories)."
);
create_exception!(
    degenbot._ffi,
    SpecViolationError,
    crate::bot::engine::PoolRegistrationError,
    "A pool was refused as out of spec, either at registration (a field violates its on-chain Solidity bound: e.g. V2 reserve > uint112, V3/V4 sqrtPriceX96 / tick / fee / tickSpacing out of range) or at build (the pool is unbuildable, e.g. a known-broken pool, too few coins, an unreadable coin). The message identifies the offending field, its value, and the bound it violates; a build refusal names its reason in parentheses, e.g. `pool build refused: out of spec (curve broken pool)`."
);

// The build taxonomy's two I/O arms. A build can fail before admission is ever
// decided, and the two ways it does need different caller behaviour: a
// transport failure says only that the chain could not be reached (retry
// later), while a decode failure says the chain answered with a value no pool
// can hold (retrying re-reads the same answer). They ride the ONE admission
// parent so a single `except PoolRegistrationError:` still covers the whole
// build/admission taxonomy, and the distinction is carried by the TYPE instead
// of the message text.
create_exception!(
    degenbot._ffi,
    PoolBuildRpcError,
    crate::bot::engine::PoolRegistrationError,
    "A pool build could not complete because a provider call failed (transport error, failed eth_call, unreachable endpoint). Transient and retry-worthy: the refusal says nothing about the pool's admissibility because its state was never read."
);
create_exception!(
    degenbot._ffi,
    PoolBuildDecodeError,
    crate::bot::engine::PoolRegistrationError,
    "A pool build read chain data successfully but the returned values do not decode into a valid pool shape (e.g. a token reporting more than 18 decimals, a value that does not fit its field). Permanent for the observed state: re-reading the same data decodes the same way, so the pool is inadmissible rather than momentarily unreachable."
);

// The tick-map intake arm's STABLE sub-case. A tracked pool whose DB snapshot
// rows and chain word bits disagree is refused at intake; the snapshot does not
// change under a crawl, so re-building the pool answers the same way. It rides
// the admission parent (like the two I/O arms) so one `except
// PoolRegistrationError:` still covers the whole build/admission taxonomy, and
// `build_paths` memoizes the pool instead of re-paying the build.
create_exception!(
    degenbot._ffi,
    TickMapIntakeInconsistentError,
    crate::bot::engine::PoolRegistrationError,
    "A tracked pool was refused at intake: the database snapshot's tick rows and the chain word bits disagree. Stable for the session — the snapshot does not change under the crawl — so the refusal memoizes as a pool fact instead of being retried."
);

// ADR-037: hooked V4 pools are admitted but their simulations use
// standard concentrated liquidity math that hooks may invalidate. Raised by the pool-handle
// sim seams with the APPROXIMATE consumed/delivered magnitudes attached so
// callers can decide whether a possibly-wrong number is usable.
create_exception!(
    degenbot._ffi,
    PossibleInaccurateResult,
    pyo3::exceptions::PyValueError,
    "The simulated swap crosses a pool whose amount-modifying hook may have invalidated the result; the attached amounts are the standard-math approximation."
);

// The swap-calc refusal taxonomy: two distinct `ValueError` subclasses so a
// caller classifies a calc refusal by TYPE instead of matching the message.
// Both subclass `ValueError` so existing `except ValueError` handlers keep
// catching them; the distinction lets a quoter translate only the class it
// owns and let the rest propagate.
//
// - `SwapMathOverflowError`: the on-chain `getAmountOut`/`getAmountIn`
//   `SafeMath` revert parity — a request amount that did not fit the signed
//   delta or a constant-product `uint256` intermediate overflow. On the
//   exact-input ops this is the whole not-computable surface (one shared
//   text, two typed causes); on exact-output it is the request-amount overflow
//   alone.
// - `SwapNotComputableError`: a swap the sim ran but could not compute on the
//   exact-output op (an overdraw of the output reserve, an exhausted range, or
//   a non-computable invariant) — distinct from the request-amount overflow so
//   a reserve-pair quoter reads it as its overdraw verdict and nothing else.
create_exception!(
    degenbot._ffi,
    SwapMathOverflowError,
    pyo3::exceptions::PyValueError,
    "The swap math overflowed a uint256 intermediate (the on-chain getAmountOut/getAmountIn SafeMath revert)."
);
create_exception!(
    degenbot._ffi,
    SwapNotComputableError,
    pyo3::exceptions::PyValueError,
    "The exact-output swap is not computable: an overdraw of the output reserve, an exhausted range, or a non-computable invariant."
);

// The registered-path cap refusal. A BENIGN stop signal, not
// an error: the crawl catches it and stops discovery. Deliberately NOT under
// PoolRegistrationError — a full registry is a state, not a pool-admission
// refusal.
create_exception!(
    degenbot._ffi,
    PathRegistryFullError,
    pyo3::exceptions::PyValueError,
    "The engine path registry is at its configured registered-path cap. Benign stop: discovery must stop offering new candidate paths."
);

// The fleet boot refusal is a TYPED error —
// the library never aborts the host process on the boot-refusal arm. Both
// refusal families surface HERE as
// the same exception: the budget floor family (BudgetError's
// QuotaTooSmallForPinnedRoles / Oversubscribed / TooFewSolverCpus) and
// the boot invariants (SlotLayout's dead-station refusals). Reuse, not a
// new mechanism: the Rust carriers are the workers' existing BootError
// family; this is the pyo3 surface. The message carries the detected
// budget, the floor, and ONE operator hint. The degenbot binary maps
// this exception to its loud named fail-fast exit — fail-fast stays
// BINARY-only, never a library abort.
create_exception!(
    degenbot._ffi,
    BootRefused,
    pyo3::exceptions::PyRuntimeError,
    "The fleet host refused to boot: the detected CPU budget is below the pinned-role floor, or a boot invariant failed. The library never aborts the host process on this arm; the message carries the detected budget, the floor, and one operator hint."
);

/// Map the workers' typed `BootError` family onto the
/// `BootRefused` exception — the ONE owner of the message shape (detected
/// budget + floor + one operator hint), so the wording cannot drift per
/// seam. Every pyo3 surface that can surface a fleet boot refusal maps
/// through here.
pub(crate) fn boot_refused(err: degenbot_workers::dispatcher::BootError) -> PyErr {
    use degenbot_workers::budget::BudgetError;
    use degenbot_workers::dispatcher::BootError;
    match err {
        BootError::Budget(BudgetError::QuotaTooSmallForPinnedRoles { quota, required }) => {
            BootRefused::new_err(format!(
                "fleet boot refused: detected CPU budget {quota:.2} cores is below the pinned-role floor of {required} cores — give the host at least {required} usable cores (cgroup quota / CPU affinity); the serial binding for 2-5-core hosts is pending"
            ))
        }
        BootError::Budget(BudgetError::Oversubscribed {
            quota,
            floor,
            declared,
        }) => BootRefused::new_err(format!(
            "fleet boot refused: declared peak shares {declared} cores exceed floor(quota {quota:.2}) = {floor} — lower the fleet.* share overrides; oversubscription is a configuration bug, refused at boot"
        )),
        BootError::Budget(BudgetError::BelowHostFloor { quota }) => BootRefused::new_err(format!(
            "fleet boot refused: detected CPU budget {quota:.2} cores is below the 2-core host floor (one core for I/O work, one core for solve work) — no binding can host the fleet there; give the host at least 2 usable cores (cgroup quota / CPU affinity)"
        )),
        BootError::Budget(BudgetError::IoWorkersOutOfBounds { requested, binding }) => {
            BootRefused::new_err(format!(
                "fleet boot refused: runtime.io_workers override {requested} is out of bounds for the {binding} binding (pinned: A >= 1, the ambient floor; serial: exactly one ambient I/O lane) — fix or drop the override, never a silent clamp"
            ))
        }
        BootError::Budget(BudgetError::TooFewSolverCpus { solver, min }) => {
            BootRefused::new_err(format!(
                "fleet boot refused: the Solver share derives to {solver} cores, below the {min}-core minimum — raise the quota or lower the other fleet.* shares"
            ))
        }
        other => BootRefused::new_err(format!(
            "fleet boot refused: {other} — the fleet cannot host this configuration; check the fleet.* overrides"
        )),
    }
}

// Strategy-host operator refusals. The host's FSM declines are typed; these
// exceptions make them classifiable by type on the Python side instead of by
// message. `StrategyHostError` is the base (a lifecycle transition refusal);
// the two named subclasses cover the operator's two admission mistakes — a
// name the host never registered, and a registered name whose config facet
// carried none of its required keys.
create_exception!(
    degenbot._ffi,
    StrategyHostError,
    pyo3::exceptions::PyRuntimeError,
    "A strategy-host operator verb was refused (a lifecycle transition the FSM does not allow)."
);
create_exception!(
    degenbot._ffi,
    UnknownStrategyError,
    crate::bot::engine::StrategyHostError,
    "The named strategy is not registered on the host: the operator named a driver the host never admitted."
);
create_exception!(
    degenbot._ffi,
    UnconfiguredStrategyError,
    crate::bot::engine::StrategyHostError,
    "The named strategy is registered but unconfigured: no config facet with its required keys was booted, so it cannot be enabled."
);

/// The build-refusal taxonomy's typed `kind` vocabulary on the Python
/// surface — the core's closed [`BuildFailure`] arm set verbatim, so the
/// shell re-classifies nothing (the `bot::pool::PySwapRefusalKind` /
/// `ConsumerErrorKind` precedent: the classification crosses as data on the
/// exception instance, never as prose in the message).
///
// `hash` rides with `eq`: a kind crosses as a VALUE (`==`/`in`), never as a
// class-attribute singleton — the seam builds a fresh instance per refusal,
// so identity comparison silently answers "not this kind".
#[pyclass(
    name = "BuildFailureKind",
    eq,
    eq_int,
    hash,
    frozen,
    from_py_object,
    module = "degenbot._ffi"
)]
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum PyBuildFailureKind {
    /// The V4 hooked-pool admission refusal.
    HookedPool,
    /// The V4 dynamic-fee admission refusal.
    DynamicFee,
    /// A fee above the encoder's limit — a stable pool fact for every family.
    HighFee,
    /// A fee refusal that is a stable pool fact.
    Fee,
    /// A builder RPC / transport failure (retryable).
    Rpc,
    /// The builder refused the pool as out of spec.
    Spec,
    /// A builder decode failure (permanent for the observed state).
    Decoding,
    /// A builder DB read failure.
    Db,
    /// An incomplete V4 identity — an intake rejection.
    MissingIdentity,
    /// A tracked tick map the intake reconciliation rejected for a retryable
    /// reason.
    TickAssembly,
    /// A tracked tick map whose snapshot rows and chain word bits disagree at
    /// intake (stable).
    TickMapInconsistent,
    /// Any other failure: transient, never memoized.
    Transient,
}

impl PyBuildFailureKind {
    /// The ONE read of the core's closed [`BuildFailure`] vocabulary: the
    /// arm's `kind` and its structured `detail` — the payload arm's source
    /// rendering, the spec arm's reason label, and nothing on the unit arms,
    /// exactly `RefusalKind::detail()`'s read of the same vocabulary.
    ///
    /// Exhaustive by construction: a new core arm fails this match until it
    /// names its kind here.
    #[must_use]
    pub fn read(failure: &BuildFailure) -> (Self, Option<&str>) {
        match failure {
            BuildFailure::HookedPool => (Self::HookedPool, None),
            BuildFailure::DynamicFee => (Self::DynamicFee, None),
            BuildFailure::HighFee => (Self::HighFee, None),
            BuildFailure::Fee(detail) => (Self::Fee, Some(detail)),
            BuildFailure::Rpc(detail) => (Self::Rpc, Some(detail)),
            BuildFailure::Spec(reason) => (Self::Spec, Some(reason.as_str())),
            BuildFailure::Decoding(detail) => (Self::Decoding, Some(detail)),
            BuildFailure::Db(detail) => (Self::Db, Some(detail)),
            BuildFailure::MissingIdentity(detail) => (Self::MissingIdentity, Some(detail)),
            BuildFailure::TickAssembly(detail) => (Self::TickAssembly, Some(detail)),
            BuildFailure::TickMapInconsistent(detail) => (Self::TickMapInconsistent, Some(detail)),
            BuildFailure::Transient(detail) => (Self::Transient, Some(detail)),
        }
    }
}

/// The ONE stamped-construction builder for refusal exceptions that carry the
/// typed `kind` / `detail` attributes (the `swap_refused_err` /
/// `simulation::session::abort_error` instance-construction precedent): the
/// attributes are the contract, so a consumer reads the refusal instead of
/// parsing the message.
///
/// `kind` is `None` only where the refusal carries no [`BuildFailure`] arm —
/// the register-phase and seam-boundary spec refusals that share an exception
/// class with build arms (the `ConsumerErrorKind` precedent: `None` where the
/// core stamps no classification). `detail` follows
/// [`PyBuildFailureKind::read`]: the refusal's source rendering, `None` on
/// the arms that carry no payload.
pub(crate) fn refusal_err<T: PyTypeInfo>(
    message: String,
    kind: Option<PyBuildFailureKind>,
    detail: Option<&str>,
) -> PyErr {
    Python::attach(|py| {
        let instance = match T::type_object(py).call1((message.clone(),)) {
            Ok(instance) => instance,
            Err(error) => {
                tracing::error!(
                    %error,
                    kind = ?kind,
                    detail = ?detail,
                    "refusal exception construction failed; classification attributes lost"
                );
                return PyErr::new::<T, _>(message);
            }
        };
        let stamp = (|| -> pyo3::PyResult<()> {
            let kind_arg: Bound<'_, PyAny> = match kind {
                Some(kind) => Bound::new(py, kind)?.into_any(),
                None => py.None().into_bound(py),
            };
            instance.setattr("kind", kind_arg)?;
            let detail_arg: Bound<'_, PyAny> = match detail {
                // `&str::into_pyobject` is infallible; the arm documents that.
                Some(detail) => match detail.into_pyobject(py) {
                    Ok(rendered) => rendered.into_any(),
                    Err(error) => match error {},
                },
                None => py.None().into_bound(py),
            };
            instance.setattr("detail", detail_arg)?;
            Ok(())
        })();
        if let Err(error) = stamp {
            tracing::error!(
                %error,
                kind = ?kind,
                detail = ?detail,
                "refusal exception attributes could not be stamped; classification lost"
            );
        }
        PyErr::from_value(instance)
    })
}

// The settlement path-registration capability refusal (ADR-107 D7). A route
// outside static command composition is refused at registration: it is not a
// malformed path, not an unencodable pool family, and not a capacity stop, so
// it gets its own type instead of sharing the legacy ValueError. The
// classification crosses as DATA — `kind` says which static check refused,
// `family` and `hop` name the offending hop when a hop-anchored check does.
create_exception!(
    degenbot._ffi,
    UnsupportedPathCapabilityError,
    pyo3::exceptions::PyValueError,
    "The path is permanently outside settlement command composition: a hop family declares no command composition for the arm, the mixed solver has no composition row for the route's family set, or the hop sequence has no command-stream producer. Typed attributes: `kind` is an `UnsupportedCapabilityKind` member, `family` the offending family label (`None` when the refusal names a whole family set), `hop` its route index (`None` for a route-level refusal)."
);

/// The static compose-capability refusal vocabulary on the Python surface — the
/// core's closed `ComposeCapabilityKind` arm set verbatim, so the shell
/// re-classifies nothing.
#[pyclass(
    name = "UnsupportedCapabilityKind",
    eq,
    eq_int,
    hash,
    frozen,
    from_py_object,
    module = "degenbot._ffi"
)]
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum PyUnsupportedCapabilityKind {
    /// The declaration table has no cell for the family on the arm (fail closed).
    MissingDeclaration,
    /// The family declares no command composition for the arm.
    Family,
    /// The mixed solver has no composition row for the route's family set.
    SolverComposition,
    /// The hop sequence is outside the encoder's shape key.
    RouteShape,
}

impl PyUnsupportedCapabilityKind {
    /// The ONE read of the core's closed compose-capability vocabulary.
    #[must_use]
    pub fn read(kind: degenbot_bot::arb_engine::ComposeCapabilityKind) -> Self {
        use degenbot_bot::arb_engine::ComposeCapabilityKind;

        match kind {
            ComposeCapabilityKind::MissingDeclaration => Self::MissingDeclaration,
            ComposeCapabilityKind::Family => Self::Family,
            ComposeCapabilityKind::SolverComposition => Self::SolverComposition,
            ComposeCapabilityKind::RouteShape => Self::RouteShape,
        }
    }
}

/// The ONE stamped builder for the compose-capability refusal: the attributes
/// are the contract, so a consumer reads the refusal instead of parsing the
/// message (the [`refusal_err`] precedent).
pub(crate) fn unsupported_capability_err(
    refusal: &degenbot_bot::arb_engine::ComposeCapabilityRefusal,
) -> PyErr {
    let message = format!("unsupported path capability: {refusal}");
    let kind = PyUnsupportedCapabilityKind::read(refusal.kind());
    let family = refusal.family().map(degenbot_pools::Family::label);
    let hop = refusal.hop();
    Python::attach(|py| {
        let built = (|| -> pyo3::PyResult<PyErr> {
            let instance =
                UnsupportedPathCapabilityError::type_object(py).call1((message.clone(),))?;
            instance.setattr("kind", Bound::new(py, kind)?)?;
            let family_arg: Bound<'_, PyAny> = match family {
                Some(label) => match label.into_pyobject(py) {
                    Ok(rendered) => rendered.into_any(),
                    Err(error) => match error {},
                },
                None => py.None().into_bound(py),
            };
            instance.setattr("family", family_arg)?;
            let hop_arg: Bound<'_, PyAny> = match hop {
                Some(index) => index.into_pyobject(py)?.into_any(),
                None => py.None().into_bound(py),
            };
            instance.setattr("hop", hop_arg)?;
            Ok(PyErr::from_value(instance))
        })();
        built.unwrap_or_else(|_error| PyErr::new::<UnsupportedPathCapabilityError, _>(message))
    })
}

#[cfg(test)]
#[expect(clippy::unwrap_used, reason = "test assertions fail loudly")]
mod tests {
    use super::*;

    /// The refusal builder keeps its typed `kind`/`detail` attributes on the
    /// normal path; a stamping failure is logged and keeps the instance rather
    /// than silently dropping the classification.
    #[test]
    fn refusal_err_stamps_kind_and_detail_attributes() {
        Python::attach(|py| {
            let error = refusal_err::<pyo3::exceptions::PyValueError>(
                "boom".to_string(),
                Some(PyBuildFailureKind::HookedPool),
                Some("detail"),
            );
            let value = error.value(py);
            assert_eq!(
                value
                    .getattr("detail")
                    .unwrap()
                    .extract::<String>()
                    .unwrap(),
                "detail"
            );
            assert!(value.getattr("kind").is_ok());
        });
    }
}
