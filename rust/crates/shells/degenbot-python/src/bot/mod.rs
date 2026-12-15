//! Per-domain binding-crate modules.

pub mod build_flights;
pub mod deployments;
pub mod dex_identity;
pub mod engine;
mod errmap;
pub mod pool;
pub mod pump;
pub mod py_bot_io;
pub(crate) mod registration_lifecycle;
pub mod session_registry;
#[cfg(feature = "auto-initialize")]
pub mod test_gil;
pub mod token;

use crate::prelude::*;
use std::sync::Arc;

use alloy::primitives::Address;

use degenbot_bot::crawl::FlightKey;

use crate::bot::engine::{hex_string_to_pool_id, refusal_err, SpecViolationError};
use crate::bot::errmap::{
    map_build_refusal, map_calc_tokens_in_err, map_calc_tokens_out_err, map_connect_err,
    map_no_construction_io, map_refusal,
};

/// Narrow a Python-supplied `U256` reserve to `U112` (the on-chain `uint112`
/// width), raising `SpecViolationError` if bits ≥ 112 are set.
fn narrow_reserve(
    value: alloy::primitives::U256,
    field: &'static str,
) -> PyResult<alloy::primitives::aliases::U112> {
    degenbot_pools::narrow_v2_reserve(value, field).map_err(|sv| {
        // A seam-boundary spec refusal shares the spec class with the build
        // arms but carries no `BuildFailure` arm: `kind` stays `None`,
        // `detail` is the refusal's own rendering.
        let rendered = format!("{sv}");
        refusal_err::<SpecViolationError>(rendered.clone(), None, Some(&rendered))
    })
}
pub use crate::bot::pool::PyLiquidityPool;
use crate::bot::pool::TickData;
use crate::bot::token::{PyErc20Token, PyNativeToken};
use degenbot_bot::bot_core::registered_standing;
use degenbot_bot::bot_core::BuiltIdentity;
use degenbot_bot::bot_core::PoolConstruction;
use degenbot_bot::bot_core::RefusalKind;
use degenbot_bot::bot_core::RegisteredPool;
use degenbot_bot::bot_core::{
    Bot, RegisterBalancerStablePoolParams, RegisterBalancerWeightedPoolParams,
    RegisterCurvePoolParams,
};
use degenbot_core::fee::{FeeRatio, V2Fee};
use degenbot_pools::PoolTickCoverage;
use degenbot_pools::RegisterAerodromeV2PoolParams;
use degenbot_pools::RegisterV2PoolParams;
use degenbot_pools::RegisterV3PoolParams;
use degenbot_pools::RegisteredPoolFamily;
use degenbot_pools::SpecRefusal;
use degenbot_pools::{
    DVariant, LendingRateStyle, MetapoolRateStyle, MetapoolUnderlyingStyle, RegisterV4PoolParams,
    SwapStyle, V4PoolKey, YDVariant, YVariant,
};
use degenbot_substrate::state_lock::LockSite;
use degenbot_substrate::{PoolLookup, PoolRegistration};
use degenbot_uniswap::deployments::IdentityStanding;
use degenbot_uniswap::dex_identity::DexVariant;
use pyo3::types::{PyDict, PyList};
use pyo3::Bound;

/// The construction database half a boot opens (ADR-070 D7: the open lives in
/// the shell, a writer-enabled crate — the engine crate never opens one).
///
/// The two halves are one path's two capabilities: `reads` is the held
/// read-only handle every construction read routes through, and `metadata` is
/// the boot's only write — the token-metadata write-back, over its own
/// write-capable connection under shared maintenance participation. Nothing
/// here carries general write authority.
pub(crate) struct ConstructionDb {
    pub(crate) reads: std::sync::Arc<degenbot_db::DegenbotDb>,
    pub(crate) metadata: degenbot_db::MetadataWriter,
}

/// Open the construction database half for `attach_construction_io`.
///
/// `Ok(None)` is the session's declared no-DB shape and answers ONLY
/// `database_path = None`. A path whose file does not exist yet is the
/// cold-start boot: `SQLite` creates the file and the open applies the embedded
/// schema, so the session starts on an EMPTY database and its first write lands
/// in a schema it already knows.
///
/// The read handle is opened `query_only=on` (ADR-070 binding #2) and the
/// metadata capability is the only writer, so the construction executor cannot
/// mutate the database through the handle it reads with.
///
/// # Errors
///
/// Every open the database refuses — an unreadable or non-file path, a foreign
/// or corrupt file, a schema ahead of this binary, a database whose maintenance
/// is exclusive — propagates through the shell's DB error mapper with the path
/// attached. Degrading a refused open to `NoDb` would present a mistyped or
/// unreadable database as a healthy session holding no state, which is
/// indistinguishable from a genuinely empty one.
pub(crate) fn open_construction_db(
    database_path: Option<&str>,
) -> PyResult<Option<ConstructionDb>> {
    let Some(path) = database_path else {
        return Ok(None);
    };
    let path = std::path::Path::new(path);
    match open_construction_capabilities(path) {
        Ok((reads, metadata)) => Ok(Some(ConstructionDb {
            reads: std::sync::Arc::new(reads),
            metadata,
        })),
        Err(e) => {
            degenbot_core::diag!(
                domain = state,
                path = %path.display(),
                %e,
                "Construction-I/O DB open refused"
            );
            Err(crate::db::db_open_err_to_py(path, &e))
        }
    }
}

fn open_construction_capabilities(
    path: &std::path::Path,
) -> Result<(degenbot_db::DegenbotDb, degenbot_db::MetadataWriter), degenbot_db::DbError> {
    let (reads, _state) = degenbot_db::DegenbotDb::open(path)?;
    let metadata = degenbot_db::MetadataWriter::open(path)?;
    Ok((reads, metadata))
}

/// Wrap the opened (or declared-absent) database into a construction handle's
/// DB half.
///
/// `None` is the session's declared no-database shape — `NoDb`, which answers
/// every read empty. It is never the result of a refused open: a path the
/// database will not open refuses at the boot, so a mistyped or unreadable
/// database cannot present as a healthy session holding no state.
pub(crate) fn construction_db_half(
    db: Option<ConstructionDb>,
) -> std::sync::Arc<dyn degenbot_bot::bot_core::DbConstruction + Send + Sync> {
    match db {
        Some(ConstructionDb { reads, metadata }) => std::sync::Arc::new(
            degenbot_bot::bot_core::DegenbotDbConstruction::new(reads, metadata),
        ),
        None => std::sync::Arc::new(degenbot_bot::bot_core::NoDb),
    }
}

/// Python handle to the per-chain `Bot` orchestrator (ADR-006 D4).
///
/// Python constructs a `PyBot` (or receives a shared handle), registers
/// pools/tokens, then reads results. `PyBot` owns a [`Bot`] via `Arc` and hands
/// out clones of its shared `Arc<RwLock<BotState>>` (`state_arc`) so
/// `PyLiquidityPool` / `PyErc20Token` / the engine wrapper all reach ONE
/// Rust-owned `BotState`; the engine's pump clones the same `Arc<Bot>` so its
/// `dispatch_log` writes flow through to the solve slices' reads (N handles →
/// one state — the Polars three-layer invariant, preserved + generalized by
/// D4).
#[pyclass(name = "Bot", module = "degenbot._ffi")]
pub struct PyBot {
    bot: Arc<Bot>,
    /// ADR-006 D4: the pump lifecycle driver, shared with the `PyArbEngine`
    /// this bot owns. `None` until an engine is constructed against this bot
    /// (the engine attaches its `Arc<EngineDriver>` back here). Once
    /// attached, the pump verbs — `connect` and `close` — are drivable from
    /// `PyBot` and drive the SAME `EngineDriver` the engine's
    /// snapshot/solve slices read.
    pump: parking_lot::Mutex<Option<Arc<degenbot_bot::arb_engine::EngineDriver>>>,
    /// The one frozen boot-view cut, armed at `load_snapshot_from_db` time
    /// (Decisions 5 (B) + 9 (A)). `None` for cold-start (no DB) or before the
    /// snapshot load is attempted. The registration-path `PyO3` functions ask
    /// this slot for a tracked holder of the cut
    /// ([`degenbot_substrate::held_tick_maps::HeldTickMaps`]) to feed `&dyn TickMapDb` to
    /// the tick-map assembly helper's Db arm.
    ///
    /// The slot is shared (`Arc<Mutex<…>>`) because a consumer that runs its own
    /// loop asks it per use instead of taking a handle at boot — see
    /// [`Self::db_slot`].
    ///
    /// The slot holds the core's [`degenbot_db::HeldRead`]: one read-only
    /// connection, a held deferred read transaction, and the database's shared
    /// maintenance participation for the cut's whole life, so the snapshot load
    /// and every per-pool read share one frozen DB cut across `build_paths`
    /// (WAL MVCC). `close_snapshot_tx()` refuses new holders, drains the ones
    /// reading, and commits at the end of `build_paths`.
    db: Arc<parking_lot::Mutex<Option<Arc<degenbot_db::HeldRead<degenbot_db::Observe>>>>>,
    /// The single-flight build table: the core's, instantiated with this
    /// driver's failure payload (the leader's exact exception value).
    flights: build_flights::PythonBuildFlights,
}

/// Crate-internal Rust surface on `PyBot` (not Python-visible).
impl PyBot {
    /// Hand out a clone of the shared `Arc<Bot>` so the engine wrapper drives
    /// the SAME `Bot`'s `dispatch_log` + state that `PyBot` owns (ADR-006 D4).
    #[must_use]
    pub(crate) fn bot_arc(&self) -> Arc<Bot> {
        Arc::clone(&self.bot)
    }

    /// One tracked holder of the boot-view cut, wrapped as the tick-map seam,
    /// or `None` on the cold-start path (no DB configured, the snapshot load
    /// has not run, or `close_snapshot_tx()` closed the cut). The
    /// registration-path `PyO3` functions (`assemble_v3_tick_map` /
    /// `assemble_v4_tick_map`) pass it as `&dyn TickMapDb` to
    /// `degenbot_substrate::tick_assembly::assemble_*`'s `db` param.
    ///
    /// The answered holder is a tracked reader: the close waits for it, so a
    /// call in flight never races the commit.
    #[must_use]
    pub(crate) fn db_handle(&self) -> Option<degenbot_substrate::held_tick_maps::HeldTickMaps> {
        self.db
            .lock()
            .as_ref()
            .and_then(|held| held.acquire())
            .map(degenbot_substrate::held_tick_maps::HeldTickMaps::new)
    }

    /// The snapshot SLOT itself — the handle source a consumer that runs its own
    /// loop asks per use (the crawl's tick-map arm).
    ///
    /// `db_handle()` answers one clone for one call; this answers the slot, so
    /// the consumer never holds a handle between uses: the close's sole-holder
    /// canary stays quiet, and every ask after `close_snapshot_tx()` empties the
    /// slot answers `None` (the no-DB arm).
    #[must_use]
    pub(crate) fn db_slot(
        &self,
    ) -> Arc<parking_lot::Mutex<Option<Arc<degenbot_db::HeldRead<degenbot_db::Observe>>>>> {
        Arc::clone(&self.db)
    }

    /// Run one pool build under the single flight, whose table is the core's:
    /// `precheck` answers from the `BotState` registry of record, `lead` runs
    /// the full build choreography (fetch → register) exactly once under the
    /// flight key's claim, and concurrent peers park GIL-free on the claim and
    /// wake with the published result (id, or the leader's exact exception).
    ///
    /// Publication is strictly after the leader's `BotState` insertion, so a
    /// `Built` wake never precedes the registry. A caller whose claim window
    /// closed before it subscribed loops back through `precheck`; a caller that
    /// keeps losing the election answers the typed claim-exhaustion error,
    /// because a build outside a claim is exactly what the flight prevents.
    fn run_flight<T>(
        &self,
        py: Python<'_>,
        key: FlightKey,
        precheck: impl FnMut() -> PyResult<Option<T>>,
        lead: impl FnOnce() -> PyResult<(u64, T)>,
    ) -> PyResult<T> {
        build_flights::run(py, &self.flights, key, precheck, lead)
    }

    /// The address-keyed registry-of-record payload for a V2 build: identity
    /// straight off the registered entry (parity with the builder's return
    /// surface — token0/token1/address/variant — read from the SAME source).
    /// The shaping is core-owned ([`Bot::registered_v2_payload`]); this
    /// wrapper only releases the GIL across the read.
    fn registered_v2_payload(
        &self,
        py: Python<'_>,
        addr: &Address,
    ) -> Option<(u64, String, String, String, String)> {
        // GIL hygiene: the read guard is acquired inside the core method,
        // which runs under this py.detach (inversion class).
        py.detach(|| self.bot.registered_v2_payload(addr))
    }

    /// The V3 twin of [`Self::registered_v2_payload`] — family string
    /// resolved from the registered `factory` exactly as the builder's
    /// return surface does.
    fn registered_v3_payload(
        &self,
        py: Python<'_>,
        addr: &Address,
        chain_id: u64,
    ) -> Option<(u64, String, String, String, String)> {
        // GIL hygiene: the read guard is acquired inside the core method,
        // which runs under this py.detach (inversion class).
        py.detach(|| self.bot.registered_v3_payload(addr, chain_id))
    }

    /// The family-guarded registry-of-record identity for the multi-token
    /// families: `(pool_id, tokens)`.
    fn registered_family_identity(
        &self,
        py: Python<'_>,
        addr: &Address,
        want: RegisteredPoolFamily,
    ) -> Option<(u64, Vec<Address>)> {
        // GIL hygiene: the read guard is acquired inside the core method,
        // which runs under this py.detach (inversion class).
        py.detach(|| self.bot.registered_family_identity(addr, want))
    }

    /// The `managed_v4` translation arm: `(pool_manager, pool_id)`-keyed, the
    /// id validated at construction. The identity overrides fill the DB
    /// two-step's gaps (all optional; the resolver prefers the DB row).
    fn translate_v4_request<'a>(
        request: &PyPoolConstructionRequest,
        addr: Address,
        db: Option<&'a dyn degenbot_db::snapshot::TickMapDb>,
    ) -> PyResult<PoolConstruction<'a>> {
        let pool_id_hex = request.pool_id.as_deref().ok_or_else(|| {
            pyo3::exceptions::PyValueError::new_err(
                "construct_pool: the managed_v4 family requires `pool_id`",
            )
        })?;
        let pool_id = hex_string_to_pool_id(pool_id_hex)?;
        let parse_opt = |s: Option<&String>, name: &str| -> PyResult<Option<Address>> {
            s.map(|s| {
                parse_address(s).map_err(|e| {
                    pyo3::exceptions::PyValueError::new_err(format!(
                        "construct_pool: malformed {name} {s:?}: {e}"
                    ))
                })
            })
            .transpose()
        };
        let tokens = request.tokens.as_deref();
        let overrides = degenbot_bot::bot_core::V4PoolBuildOverrides {
            currency0: parse_opt(tokens.and_then(|t| t.first()), "currency0")?,
            currency1: parse_opt(tokens.and_then(|t| t.get(1)), "currency1")?,
            fee: request.fee,
            tick_spacing: request.tick_spacing,
            hook_address: parse_opt(request.hook_address.as_ref(), "hook_address")?,
            state_view: parse_opt(request.state_view_address.as_ref(), "state_view_address")?,
        };
        Ok(PoolConstruction::V4 {
            pool_manager: addr,
            pool_id,
            overrides,
            db,
        })
    }

    /// Shape the ONE construction echo from the door's verdict: the fresh
    /// build's minted identity (the pair-keyed families echo their pair;
    /// EVERY family answers its full token set), else the registry-GET race
    /// answer (the same shaping the flight pre-check reads).
    #[expect(clippy::too_many_arguments)]
    fn shape_outcome_echo(
        &self,
        py: Python<'_>,
        pool_id: u64,
        built: Option<&BuiltIdentity>,
        standing: Option<IdentityStanding>,
        pair_echo: bool,
        family: RequestFamily,
        variant: Option<&str>,
        addr: &Address,
    ) -> PyResult<ConstructionEcho> {
        match built {
            Some(built) => {
                let (token0, token1) = if pair_echo {
                    let (t0, t1) = built.pair().unwrap_or_default();
                    (t0.to_checksum(None), t1.to_checksum(None))
                } else {
                    (String::new(), String::new())
                };
                Ok(ConstructionEcho {
                    pool_id,
                    token0,
                    token1,
                    tokens: built.tokens.iter().map(|t| t.to_checksum(None)).collect(),
                    variant: built.variant.clone(),
                    standing,
                })
            }
            None => self
                .registered_echo(py, family, variant, addr)?
                .ok_or_else(|| {
                    pyo3::exceptions::PyRuntimeError::new_err(format!(
                        "construct_pool: registration answered pool id {pool_id} with no identity"
                    ))
                }),
        }
    }

    /// The ONE translation: the family-tagged construction request -> the core
    /// door's request. `pair_echo` is the seam's echo convention — the pair-keyed
    /// families echo their identity pair, the multi-token ones echo empty token
    /// strings (their list rides the handle).
    fn translate_construction_request<'a>(
        request: &PyPoolConstructionRequest,
        family: RequestFamily,
        addr: Address,
        db: Option<&'a dyn degenbot_db::snapshot::TickMapDb>,
    ) -> PyResult<(PoolConstruction<'a>, bool)> {
        let variant = request.variant.as_deref();
        let vault = request.vault.as_deref();
        // The resolved identity's factory: the route and the build consume it
        // instead of issuing a second `factory()` read.
        let factory = request.factory.as_deref().map(parse_address).transpose()?;
        // An empty hint list is "the caller supplied none": the per-family arms
        // read `Option` (absent = use the family's own default route).
        let registries = (!request.registries.is_empty()).then(|| request.registries.clone());
        match family {
            RequestFamily::ConstantProduct if variant == Some(VARIANT_AERODROME) => Ok((
                PoolConstruction::AerodromeV2 {
                    address: addr,
                    factory,
                },
                false,
            )),
            // The generic constant-product arm is variant-agnostic: a known DEX
            // spelling refines the registered identity core-side, and an
            // unlisted one is the third-party `<variant>_v2` fork the kind
            // grammar admits (ADR-085) — the open set the driver's
            // `request_for` documents on its own arm.
            RequestFamily::ConstantProduct => Ok((
                PoolConstruction::V2 {
                    address: addr,
                    factory,
                },
                true,
            )),
            // The fork storage layout is resolved CORE-side from the deployment
            // table, so the driver never names a fork.
            RequestFamily::ConcentratedLiquidity => Ok((
                PoolConstruction::V3 {
                    address: addr,
                    factory,
                    db,
                    fetcher: None,
                    slot_layout: None,
                },
                true,
            )),
            RequestFamily::Weighted => {
                let vault = vault.ok_or_else(|| {
                    pyo3::exceptions::PyValueError::new_err(
                        "construct_pool: the weighted family requires `vault`",
                    )
                })?;
                Ok((
                    PoolConstruction::BalancerWeighted {
                        vault: parse_address(vault)?,
                        address: addr,
                    },
                    false,
                ))
            }
            RequestFamily::Stableswap if variant == Some(VARIANT_BALANCER_STABLE) => {
                let vault = vault.ok_or_else(|| {
                    pyo3::exceptions::PyValueError::new_err(
                        "construct_pool: the stableswap family requires `vault`",
                    )
                })?;
                Ok((
                    PoolConstruction::BalancerStable {
                        vault: parse_address(vault)?,
                        address: addr,
                        invariant_version: request.invariant_version,
                    },
                    false,
                ))
            }
            RequestFamily::ManagedV4 => Ok((Self::translate_v4_request(request, addr, db)?, true)),
            // The stableswap family's default arm is ONE protocol's math, so a
            // spelling this seam cannot classify must refuse rather than
            // masquerade as generic Curve — the same refusal the driver's
            // `_refuse_variant` states at the request vocabulary.
            RequestFamily::Stableswap if variant.is_some() => {
                Err(pyo3::exceptions::PyValueError::new_err(format!(
                    "construct_pool: the stableswap family cannot classify variant {:?}; \
                     refusing the Curve construction arm",
                    variant.unwrap_or_default()
                )))
            }
            // Curve — the discovery-only stableswap family with no `factory()`.
            // The driver supplies the registry/factory addresses the LP-token +
            // metapool lookups consult (driver values, like the V3 route's factory
            // rungs).
            RequestFamily::Stableswap => {
                let registries = registries.ok_or_else(|| {
                    pyo3::exceptions::PyValueError::new_err(
                        "construct_pool: the Curve family requires `registries`",
                    )
                })?;
                let registry = registries
                    .iter()
                    .map(|s| parse_address(s))
                    .collect::<PyResult<Vec<Address>>>()?;
                Ok((
                    PoolConstruction::Curve {
                        address: addr,
                        registries: registry,
                    },
                    false,
                ))
            }
            // The payload refuses the unmodeled family before this translate
            // call, so no arm reaches here with it.
            RequestFamily::Unmodeled => unreachable!("unmodeled refused at the boundary"),
        }
    }

    /// The registry-of-record identity echo for an already-registered
    /// address-keyed pool — the flight pre-check AND the door's registry-GET
    /// race answer read the SAME shaping. The pair-keyed families echo their
    /// registered pair (parity with the builder's return surface); every
    /// family answers its FULL token set (`tokens`, ADR-085 D5).
    ///
    /// The V4 family is `(pool_manager, pool_id)`-keyed and answers nothing
    /// here: its registered result is the core door's — the same typed result
    /// the fresh build answers, identity included.
    fn registered_echo(
        &self,
        py: Python<'_>,
        family: RequestFamily,
        variant: Option<&str>,
        addr: &Address,
    ) -> PyResult<Option<ConstructionEcho>> {
        let Some(mut echo) = self.registered_echo_identity(py, family, variant, addr) else {
            return Ok(None);
        };
        // The registered declaration answers the standing its own guard
        // recomputes, through the same core read the construction door's
        // registry-GET half uses.
        echo.standing = self.registered_standing_of(py, echo.pool_id)?;
        Ok(Some(echo))
    }

    /// The standing the registry of record holds for `pool_id`, or `None` for a
    /// family whose identity is not address-derived. A registered declaration
    /// that no longer reproduces its own address raises the identity-mismatch
    /// refusal the construction door raises for the same fact.
    // The `Err` payload is the core's `IdentityDivergence`, whose size is that
    // crate's decision; this door only translates it into a `PyErr`.
    #[expect(clippy::result_large_err)]
    fn registered_standing_of(
        &self,
        py: Python<'_>,
        pool_id: u64,
    ) -> PyResult<Option<IdentityStanding>> {
        let bot = Arc::clone(&self.bot);
        py.detach(move || {
            registered_standing(
                bot.state_arc().as_ref(),
                bot.chain_id(),
                pool_id,
                LockSite::Python,
            )
        })
        .map_err(|divergence| {
            map_build_refusal(
                "construct_pool",
                RefusalKind::from_identity_divergence(None, &divergence),
            )
        })
    }

    /// The registry-of-record identity echo MINUS the standing, for a pool that
    /// is already registered.
    fn registered_echo_identity(
        &self,
        py: Python<'_>,
        family: RequestFamily,
        variant: Option<&str>,
        addr: &Address,
    ) -> Option<ConstructionEcho> {
        let keyed =
            |pool_id: u64, token0: String, token1: String, tokens: Vec<String>, variant: &str| {
                ConstructionEcho {
                    pool_id,
                    token0,
                    token1,
                    tokens,
                    variant: variant.to_string(),
                    standing: None,
                }
            };
        match family {
            // Two families answer no address-keyed echo: the V4 build's
            // registered result is the core door's (the same typed result the
            // fresh build answers, identity included), and the unmodeled family
            // is refused at the boundary before any echo is shaped.
            RequestFamily::ManagedV4 | RequestFamily::Unmodeled => None,
            RequestFamily::ConstantProduct if variant == Some(VARIANT_AERODROME) => self
                .registered_family_identity(py, addr, RegisteredPoolFamily::AerodromeV2)
                .map(|(pool_id, tokens)| {
                    keyed(
                        pool_id,
                        String::new(),
                        String::new(),
                        tokens.iter().map(|t| t.to_checksum(None)).collect(),
                        VARIANT_AERODROME,
                    )
                }),
            RequestFamily::ConstantProduct => {
                self.registered_v2_payload(py, addr)
                    .map(|(pool_id, t0, t1, _address, v)| {
                        keyed(pool_id, t0.clone(), t1.clone(), vec![t0, t1], &v)
                    })
            }
            RequestFamily::ConcentratedLiquidity => self
                .registered_v3_payload(py, addr, self.bot.chain_id())
                .map(|(pool_id, t0, t1, _address, v)| {
                    keyed(pool_id, t0.clone(), t1.clone(), vec![t0, t1], &v)
                }),
            RequestFamily::Weighted => self
                .registered_family_identity(py, addr, RegisteredPoolFamily::BalancerWeighted)
                .map(|(pool_id, tokens)| {
                    keyed(
                        pool_id,
                        String::new(),
                        String::new(),
                        tokens.iter().map(|t| t.to_checksum(None)).collect(),
                        "balancer_weighted",
                    )
                }),
            RequestFamily::Stableswap if variant == Some(VARIANT_BALANCER_STABLE) => self
                .registered_family_identity(py, addr, RegisteredPoolFamily::BalancerStable)
                .map(|(pool_id, tokens)| {
                    keyed(
                        pool_id,
                        String::new(),
                        String::new(),
                        tokens.iter().map(|t| t.to_checksum(None)).collect(),
                        VARIANT_BALANCER_STABLE,
                    )
                }),
            RequestFamily::Stableswap => self
                .registered_family_identity(py, addr, RegisteredPoolFamily::Curve)
                .map(|(pool_id, tokens)| {
                    keyed(
                        pool_id,
                        String::new(),
                        String::new(),
                        tokens.iter().map(|t| t.to_checksum(None)).collect(),
                        "stableswap",
                    )
                }),
        }
    }

    pub(crate) fn attach_pump_state(&self, driver: Arc<degenbot_bot::arb_engine::EngineDriver>) {
        *self.pump.lock() = Some(driver);
    }

    /// Borrow the attached `EngineDriver`,
    /// error if no engine was constructed against this bot.
    pub(crate) fn pump_state(&self) -> PyResult<Arc<degenbot_bot::arb_engine::EngineDriver>> {
        self.pump.lock().clone().ok_or_else(|| {
            pyo3::exceptions::PyRuntimeError::new_err(
                "No engine attached to this Bot. Construct an engine against it (py_bot=...) \
                 before calling pump lifecycle methods on Bot.",
            )
        })
    }
}

/// A Python `(gamma_numer, fee_denom)` RETAINED pair as a validated
/// [`FeeRatio`].
///
/// The registration verbs take raw u64s, so the boundary is where an unusable
/// tuple becomes an exception: a zero or above-denominator gamma (a 100% fee)
/// or a zero denominator raises instead of registering a pool that could never
/// price a swap.
fn fee_ratio_param(gamma_numer: u64, fee_denom: u64) -> PyResult<FeeRatio> {
    FeeRatio::new(gamma_numer, fee_denom).map_err(|refusal| {
        pyo3::exceptions::PyValueError::new_err(format!(
            "unusable retained fee ({gamma_numer}, {fee_denom}): {refusal}"
        ))
    })
}

/// A guarded register verb's answer: the pool id and the name of the identity
/// standing the family's address guard minted (`"verified"` / `"assumed"`).
///
/// The three guarded families (`register_v2_pool`, `register_v3_pool`,
/// `register_aerodrome_pool`) always mint one; the `RuntimeError` is the seam
/// refusing to fabricate a name if the core ever answered a family with no
/// address derivation behind a guarded verb.
///
/// # Errors
/// `RuntimeError` when the core's answer carries no standing.
fn guarded_registration(registered: RegisteredPool) -> PyResult<(u64, &'static str)> {
    registered.standing().map_or_else(
        || {
            Err(pyo3::exceptions::PyRuntimeError::new_err(format!(
                "pool {} registered with no address identity standing: the register verb \
                 dispatched a family whose identity is not address-derived",
                registered.pool_id()
            )))
        },
        |standing| Ok((registered.pool_id(), standing.as_str())),
    )
}

/// A Python `(fee_numer, fee_denom)` CHARGED fraction as a validated [`V2Fee`].
///
/// The Aerodrome door's direction is the opposite of the V2 retained pair; the
/// same boundary rule applies — an out-of-range answer raises.
fn fee_fraction_param(fee_numer: u64, fee_denom: u64) -> PyResult<V2Fee> {
    V2Fee::new(fee_numer, fee_denom).map_err(|refusal| {
        pyo3::exceptions::PyValueError::new_err(format!(
            "unusable fee fraction ({fee_numer}, {fee_denom}): {refusal}"
        ))
    })
}

#[pymethods]
impl PyBot {
    #[new]
    #[pyo3(signature = (chain_id = 0))]
    #[must_use]
    pub fn new(chain_id: u64) -> Self {
        // The Python ``Bot`` facade is single-chain,
        // so it passes its ``config.default_chain_id`` here. The ``chain_id = 0``
        // default keeps the bare ``PyBot()`` lower-level test fixtures (which
        // only exercise the Rust core) working without a chain invariant.
        // `Arc<Bot>` so the engine wrapper clones the same orchestrator
        // (ADR-006 D4).
        Self {
            bot: Arc::new(Bot::new(chain_id)),
            pump: parking_lot::Mutex::new(None),
            db: Arc::new(parking_lot::Mutex::new(None)),
            flights: build_flights::table(),
        }
    }

    /// Load the snapshot seed block `S` from the DB into the core `BotState`.
    ///
    /// Called at Python `Bot.__init__` time when a DB path is configured
    /// (eager construction-time load). Opens the core's held read over
    /// `db_path` and reads `S = min(proven V3 family anchor, proven V4 family
    /// anchor)` inside that one frozen cut. Each anchor is derived from ready
    /// per-pool cursor coverage; an absent family contributes nothing, while a
    /// non-empty unproven family vetoes the seed (`S = None`) and the held cut
    /// bypasses all per-pool DB maps so the resume is a genuine chain cold
    /// start. Legacy exchange markers are never consulted. No tick rows are
    /// copied here: pool construction resolves them per pool from a tracked
    /// holder of the same cut (the tick-map assembly's Db arm), answering
    /// `Tracked` coverage on a hit only when the snapshot is fully proven.
    ///
    /// `None` (no pools or an unproven snapshot) is NOT an error — the pump
    /// anchors on `first_observed_block` at resume. Call exactly once, at
    /// construction: the held read transaction and the snapshot seed block are
    /// armed here.
    ///
    /// # Errors
    /// `PyRuntimeError` on a DB open/read failure or a liquidity value
    /// out of range.
    #[pyo3(signature = (db_path, chain_id))]
    fn load_snapshot_from_db(&self, py: Python<'_>, db_path: &str, chain_id: u64) -> PyResult<()> {
        use degenbot_bot::bot_core::SnapshotOpenError;
        // The core opens the held read — one read-only connection, a held
        // deferred read transaction, and the database's shared maintenance
        // participation — and seeds `S` from inside that cut, so the seed and
        // every per-pool read across `build_paths` share one frozen DB view.
        // The STILL-OPEN cut comes back for the shell to retain;
        // `PyBot.close_snapshot_tx()` releases it at end of `build_paths`.
        // GIL hygiene: the DB open + seed read run under this py.detach.
        let held = py
            .detach(|| self.bot.load_snapshot_from_db_path(db_path, chain_id))
            .map_err(|e| match e {
                SnapshotOpenError::Open(e) => crate::db::db_err_to_py(&e),
                SnapshotOpenError::Load(kind) => {
                    pyo3::exceptions::PyRuntimeError::new_err(format!(
                        "load_snapshot_from_db failed: {}",
                        kind.detail().unwrap_or_default()
                    ))
                }
            })?;
        // Store the cut AFTER the snapshot load succeeded, so a failure leaves
        // `db` as `None` (cold-start). The registration-path PyO3 functions
        // (`assemble_v3_tick_map` etc.) ask the slot for a tracked holder.
        *self.db.lock() = Some(Arc::new(held));
        Ok(())
    }

    /// Release the held snapshot cut: refuse new holders, drain the ones still
    /// reading, and commit the read transaction.
    /// Call after `build_paths` finishes so the WAL snapshot is released + the
    /// updater's checkpoint can reclaim `-wal` space. After this, `db_handle()`
    /// returns `None` (the `assemble_*` Db arm goes through the held cut — once
    /// it's closed, there's no Db arm for late registrations; they'd need a
    /// fresh open). Idempotent on a not-loaded bot (no-op).
    ///
    /// The commit is the held read's own teardown: it refuses new holders
    /// before it drains, so a teardown that races a live assembler either waits
    /// that assembler out or refuses loudly — it never commits under a live
    /// reader.
    ///
    /// # Errors
    /// `PyRuntimeError` if the holder drain expires with an assembler still
    /// reading, or if the `COMMIT` fails.
    fn close_snapshot_tx(&self, py: Python<'_>) -> PyResult<()> {
        use degenbot_db::HeldReadCloseError;
        // GIL hygiene: the teardown (including the drain wait) runs under this
        // py.detach.
        let held = self.db.lock().take();
        py.detach(|| match held {
            Some(held) => held.close(),
            None => Ok(()),
        })
        .map_err(|e| match e {
            HeldReadCloseError::Db(e) => crate::db::db_err_to_py(&e),
            HeldReadCloseError::HoldersHeld { .. } => pyo3::exceptions::PyRuntimeError::new_err(
                "close_snapshot_tx: tick-map assemblies still hold the held read \
                         after the holder drain — the read tx was not committed",
            ),
        })
    }

    /// Attach a construction-I/O handle built from a Python provider + an
    /// optional `database_path`.
    ///
    /// The Python `Bot.__init__` calls this after constructing `PyBot` so the
    /// 7 generic RPC + 12 DB atomic methods on `PyBotIo` delegate through the
    /// core trait objects. Those trait objects are alloy-backed, so a provider
    /// with no native alloy handle has nothing to delegate to and is refused
    /// here: one construction path, never a silent second one whose reads
    /// answer empty.
    ///
    /// `database_path = None` → the DB half is `NoDb` (every read returns
    /// `None`/empty, the no-DB path). `Some(path)` → a held read-only
    /// `DegenbotDb` plus the boot's `MetadataWriter` are opened from it (WAL
    /// permits the concurrent connections) and wrapped in
    /// `DegenbotDbConstruction`; construction DB reads route through the held
    /// connection (no per-call `DegenbotDb::open`) and the one token-metadata
    /// write-back through the metadata capability, which is the bot's whole
    /// write authority. A path with no file yet is the cold start: the open
    /// creates it with the embedded schema, so the session reads an EMPTY
    /// database rather than skipping a missing one. A path the database refuses
    /// raises `ValueError` naming the path — the boot refuses rather than
    /// degrading to the no-DB shape.
    ///
    /// # Errors
    ///
    /// `RuntimeError` for a provider the seam cannot back, naming what a
    /// production driver must supply; `ValueError` naming the path for a
    /// database the open refuses.
    #[pyo3(signature = (provider, database_path=None))]
    #[expect(clippy::needless_pass_by_value)]
    fn attach_construction_io(
        &self,
        py: Python<'_>,
        provider: Bound<'_, PyAny>,
        database_path: Option<&str>,
    ) -> PyResult<()> {
        use crate::bot::py_bot_io::{extract_native_alloy, non_alloy_provider_err};
        use degenbot_bot::bot_core::{AlloyRpcConstruction, ConstructionIo};

        let Some(alloy) = extract_native_alloy(&provider) else {
            return Err(non_alloy_provider_err("attach_construction_io", &provider));
        };
        let rpc = std::sync::Arc::new(AlloyRpcConstruction::new((*alloy).clone()));

        // The DB half — a read-only held handle plus the metadata capability
        // the construction write-back routes through — is shell-owned
        // ([`open_construction_db`], run under this py.detach). A refused open
        // aborts the boot HERE: `NoDb` is what a session that declared no
        // database gets, never what a failed open is retried as.
        let db = py.detach(|| open_construction_db(database_path))?;

        // Bind the session's position reader HERE, and only here: this is the
        // one point in a bot boot where the session and the database handle its
        // reads are sourced from are both in hand. The reader is a lending
        // integration's, the session registry is the engine's, and neither may
        // take the other's edge, so the boot that already owns both composes
        // them. Which rows answer and which faults refuse stay the observer's
        // own (`degenbot_aave::positions`); the POLICY is decided here by the
        // composition chosen: the session's reader is the decision-facing one
        // (ADR-112 D7) — every settlement/backrun position read is a
        // `RequireCurrent` read against a fresh chain observation, so it is
        // refused while no healthy continuous updater serves the market.
        // Exploratory position show and offline analysis never cross this door:
        // they read their own `Observe` handles.
        #[cfg(feature = "aave-updater")]
        if let Some(db) = &db {
            // The prices a reading values its market against come from the
            // oracle the market's own record names, read through the endpoint
            // handle the observation uses. A boot that installed the observer
            // without a source would install a reader that can only ever refuse
            // a position carrying value, and a hand-installed test source would
            // look exactly like that reader.
            let observer: std::sync::Arc<
                dyn degenbot_substrate::session_registry::PositionObserver,
            > = std::sync::Arc::new(
                degenbot_aave::AaveCurrentPositionObserver::with_price_source(
                    std::sync::Arc::clone(&db.reads),
                    degenbot_rpc::observation::AlloyObservationProvider::new((*alloy).clone()),
                    std::sync::Arc::new(degenbot_aave::OraclePriceSource::new(
                        std::sync::Arc::clone(&alloy),
                    )),
                ),
            );
            // A refused second install is the registry's to report: it already
            // logs at ERROR and hands the observer back, precisely because it
            // cannot be the site that installs one.
            let _ = self
                .bot
                .session_registry()
                .install_position_observer(observer);
        }

        let io = ConstructionIo::new(construction_db_half(db), rpc);
        // Attach to the shared `Bot` (interior-mutable `construction_io` field);
        // `Bot` is held as `Arc` by `PyBot`, so we mutate through the `RwLock`
        // rather than adopting the `Arc` out.
        self.bot.set_construction_io(io);
        Ok(())
    }

    /// The snapshot seed block `S` (or `None` when no DB snapshot was loaded —
    /// the cold-start path). Python reads this in `engine_registry.start()`
    /// to stash `_verify_snapshot_block` for the per-pool two-step verify.
    #[getter]
    fn snapshot_seed_block(&self, py: Python<'_>) -> Option<u64> {
        // GIL hygiene: the read guard is acquired inside the core method,
        // which runs under this py.detach (inversion class).
        py.detach(|| self.bot.snapshot_seed_block())
    }

    /// Subscribe to the WS `newHeads` + logs streams (ADR-006 D4).
    ///
    /// The Bot-owned pump entry point — delegates to the attached
    /// `EngineDriver` (armed when an engine wrapper was constructed against
    /// this bot). Blocks (sync, via the shared tokio runtime) until the first
    /// block is observed, then returns the first WS block number (the
    /// backfill target).
    ///
    /// # Errors
    /// `PyRuntimeError` if no engine is attached, the pump is already
    /// started/subscribed, or the WS subscribe fails.
    #[pyo3(signature = (rpc_url))]
    fn connect(&self, py: Python<'_>, rpc_url: &str) -> PyResult<u64> {
        let driver = self.pump_state()?;
        // GIL-release across the WS handshake block_on (the block_on lives in
        // the core `Bot::connect`): the handshake future (WS subscribe +
        // header polling) does NOT need the GIL to complete.
        py.detach(|| Bot::connect(&driver, rpc_url))
            .map(|connected| connected.link_block)
            .map_err(map_connect_err)
    }

    /// Refuse to run from the bot.
    ///
    /// The run move consumes the session's one consumer claim, and the engine
    /// wrapper holds it (it owns the stream). Running from `Bot` would produce
    /// batches for a consumer that is not this wrapper, so the refusal is loud
    /// and names the door to use.
    ///
    /// # Errors
    /// `PyRuntimeError` always — when no engine is attached, or as the
    /// refusal naming the engine wrapper's `run()`.
    fn run(&self, _py: Python<'_>) -> PyResult<()> {
        let _driver = self.pump_state()?;
        Err(pyo3::exceptions::PyRuntimeError::new_err(
            "Cannot run from Bot: this session's event stream is claimed by the \n             engine wrapper. Call the engine wrapper's run() instead.",
        ))
    }

    /// Stop the pump and tear the session down (ADR-006 D4).
    ///
    /// The teardown half of the `connect` → run lifecycle: the driver's
    /// total, idempotent close requests termination via the shutdown flag,
    /// joins the pump and crawl loops under one grace window, and aborts a
    /// loop that outlives the grace — so a Ctrl-C exits promptly instead of
    /// parking on a silent WS stream. Safe to call from both the `__aexit__`
    /// path and a signal handler.
    fn close(&self, py: Python<'_>) -> PyResult<()> {
        let driver = self.pump_state()?;
        let _report = py.detach(|| Bot::close(&driver));
        Ok(())
    }

    /// Set the HTTP RPC URL used for verification (ADR-006 D4).
    ///
    /// Builds the verify home's ONE provider and installs it through the
    /// home's own `config()`/`configure()` door (the body blocks at this
    /// adapter boundary with the GIL detached).
    ///
    /// # Errors
    /// `RuntimeError` when no engine is attached to this bot, or when the
    /// provider cannot be built — the verify home's configuration is then
    /// left unchanged.
    #[pyo3(signature = (rpc_url))]
    fn set_verify_rpc_url(&self, py: Python<'_>, rpc_url: &str) -> PyResult<()> {
        // Missing engine raises at once (no swallowed `pump_state` error).
        let driver = self.pump_state()?;
        crate::bot::pump::install_verify_provider(py, &driver, rpc_url)
    }

    /// Set the `StateView` contract address for V4 verification (ADR-006 D4).
    ///
    /// # Errors
    /// `RuntimeError` when no engine is attached to this bot; `ValueError` on
    /// a malformed address — the configuration is then left unchanged, and an
    /// invalid `StateView` never becomes the zero address.
    #[pyo3(signature = (state_view_address))]
    fn set_verify_state_view(&self, state_view_address: &str) -> PyResult<()> {
        let driver = self.pump_state()?;
        let state_view = crate::bot::pump::parse_state_view(state_view_address)?;
        crate::bot::pump::install_verify_state_view(&driver, state_view);
        Ok(())
    }

    /// Register a V2 pool by contract address.
    ///
    /// Returns the auto-assigned pool ID.
    #[expect(clippy::too_many_arguments)]
    #[pyo3(signature = (address, token0, token1, reserve0, reserve1, gamma_numer0, fee_denom0, gamma_numer1, fee_denom1, factory, update_block=0, variant="uniswap-v2", stable_swap=false))]
    fn register_v2_pool(
        &self,
        py: Python<'_>,
        address: &str,
        token0: &str,
        token1: &str,
        reserve0: &Bound<'_, PyAny>,
        reserve1: &Bound<'_, PyAny>,
        gamma_numer0: u64,
        fee_denom0: u64,
        gamma_numer1: u64,
        fee_denom1: u64,
        factory: &str,
        update_block: u64,
        variant: &str,
        stable_swap: bool,
    ) -> PyResult<(u64, &'static str)> {
        let addr = parse_address(address)?;
        let t0 = parse_address(token0)?;
        let t1 = parse_address(token1)?;
        let fac = parse_address(factory)?;
        let r0 = narrow_reserve(
            crate::conversion::alloy::extract_python_u256(reserve0)?,
            "reserve0",
        )?;
        let r1 = narrow_reserve(
            crate::conversion::alloy::extract_python_u256(reserve1)?,
            "reserve1",
        )?;
        let variant_enum = DexVariant::try_from(variant)
            .map_err(|err| pyo3::exceptions::PyValueError::new_err(err.to_string()))?;
        // The retained pair is validated HERE: a tuple no pool could price (a
        // 100% fee, a zero denominator, a gamma above its denominator) raises
        // instead of registering.
        let fee_token0 = fee_ratio_param(gamma_numer0, fee_denom0)?;
        let fee_token1 = fee_ratio_param(gamma_numer1, fee_denom1)?;

        // ADR-078 D3 step 3: the kwargs translate into the ONE door request
        // and dispatch through the engine verb ([`Bot::register`]); the
        // get-or-register guard, the CREATE2 verify, and the derived
        // deployer/init-hash completion are core-owned behind it. The write
        // guard is acquired inside the core method; the GIL is released
        // across this py.detach — never hold the GIL while parked on the
        // BotState write.
        let (pool_id, standing) = guarded_registration(
            py.detach(|| {
                self.bot
                    .register(PoolRegistration::V2(Box::new(RegisterV2PoolParams {
                        address: addr,
                        token0: t0,
                        token1: t1,
                        reserve0: r0,
                        reserve1: r1,
                        fee_token0,
                        fee_token1,
                        factory: fac,
                        // Derived identity (deployer/init-hash) is completed
                        // core-side, inside the request interior.
                        deployer: Address::default(),
                        init_hash: alloy::primitives::B256::default(),
                        update_block,
                        variant: variant_enum,
                        stable_swap,
                    })))
            })
            .map_err(map_refusal)?,
        )?;
        // Telemetry: one Jaeger node per V2 registration (the fresh-build
        // twin lives at the construction door).
        let _reg = tracing::info_span!(
            "degenbot.pool.register",
            pool.version = "v2",
            pool.address = %addr,
            token0 = %t0,
            token1 = %t1,
            pool.id = pool_id,
        )
        .entered();
        Ok((pool_id, standing))
    }
}

/// The KNOWN pool-variant spellings — the ONE owner of the variant vocabulary
/// this engine models.
///
/// The driver's `degenbot.types.pool_type.PoolVariant` reads this list through
/// `pool_variant_spellings` and refuses to import unless its members are
/// exactly this table plus its local `UNRECOGNIZED` sentinel, so the enum and
/// the seam's membership guard cannot drift apart. The set is intentionally
/// open (third-party DEXes register their own spellings), so an unlisted
/// spelling classifies as unknown and SKIPS the guard: a
/// canonical/unrecognized spelling is the registry census's business, never a
/// seam mismatch to raise on.
/// The variant vocabulary's entries, named once: the construction and echo arms
/// below select on a name, and the exported table is assembled from the same
/// names, so no arm re-spells a variant.
///
/// The first entry is the canonical identity's own spelling: the vocabulary's
/// sentinel for the no-variant identity, naming the kind `derive_kind` renders
/// from `None`. It is NOT a DEX override — listing it changes no kind — and its
/// place in the table is what makes a case drift or a one-edit miss of it a
/// REFUSED typo instead of an open-set spelling that mints a kind of its own.
const VARIANT_UNISWAP: &str = "uniswap";
const VARIANT_BALANCER_STABLE: &str = "balancer_stable";
const VARIANT_BALANCER_WEIGHTED: &str = "balancer_weighted";
const VARIANT_BALANCER_UNMODELED: &str = "balancer_unmodeled";
const VARIANT_AERODROME: &str = "aerodrome";
const VARIANT_CAMELOT: &str = "camelot";
const VARIANT_PANCAKESWAP: &str = "pancakeswap";
const VARIANT_SUSHISWAP: &str = "sushiswap";
const VARIANT_SWAPBASED: &str = "swapbased";

const KNOWN_POOL_VARIANTS: [&str; 9] = [
    VARIANT_UNISWAP,
    VARIANT_BALANCER_STABLE,
    VARIANT_BALANCER_WEIGHTED,
    VARIANT_BALANCER_UNMODELED,
    VARIANT_AERODROME,
    VARIANT_CAMELOT,
    VARIANT_PANCAKESWAP,
    VARIANT_SUSHISWAP,
    VARIANT_SWAPBASED,
];

/// Classify one raw variant string into the known vocabulary (`None` = not a
/// spelling this seam knows).
fn classify_known_variant(raw: &str) -> Option<&'static str> {
    KNOWN_POOL_VARIANTS
        .iter()
        .copied()
        .find(|known| *known == raw)
}

/// The KNOWN pool-variant spellings, in the vocabulary's own order.
///
/// One owner: `KNOWN_POOL_VARIANTS`. The driver's `PoolVariant` and its
/// `classify_pool_variant` conversion point derive from this export instead of
/// re-declaring the nine spellings beside it.
#[must_use]
#[pyfunction]
#[pyo3(name = "pool_variant_spellings")]
pub fn pool_variant_spellings() -> Vec<&'static str> {
    KNOWN_POOL_VARIANTS.to_vec()
}

/// The construction request's family vocabulary, parsed ONCE at the seam
/// boundary (ADR-082's family-in-the-value rule one tier out): every dispatch
/// below consumes the enum as data — no site re-matches the string. An
/// unrecognized spelling is a typed refusal at the boundary, never a
/// fall-through to a default arm.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
enum RequestFamily {
    ConstantProduct,
    ConcentratedLiquidity,
    Weighted,
    Stableswap,
    ManagedV4,
    Unmodeled,
}

impl RequestFamily {
    fn parse(raw: &str) -> PyResult<Self> {
        match raw {
            "constant_product" => Ok(Self::ConstantProduct),
            "concentrated_liquidity" => Ok(Self::ConcentratedLiquidity),
            "weighted" => Ok(Self::Weighted),
            "stableswap" => Ok(Self::Stableswap),
            "managed_v4" => Ok(Self::ManagedV4),
            "unmodeled" => Ok(Self::Unmodeled),
            other => Err(pyo3::exceptions::PyValueError::new_err(format!(
                "construct_pool: unsupported family {other:?}"
            ))),
        }
    }
}

/// Map a registry family onto the request vocabulary's family spelling — the
/// inverse of the request constructors' mapping, so the construction verdict
/// answers what the registry recorded (ADR-085 D2).
///
/// Exhaustive over [`RegisteredPoolFamily`]: a family added to the registry is
/// a compile error here, never a silent unmapped arm that the parity guard
/// would skip without anyone noticing.
const fn request_spelling(family: RegisteredPoolFamily) -> &'static str {
    match family {
        RegisteredPoolFamily::V2 | RegisteredPoolFamily::AerodromeV2 => "constant_product",
        RegisteredPoolFamily::V3 => "concentrated_liquidity",
        RegisteredPoolFamily::V4 => "managed_v4",
        RegisteredPoolFamily::BalancerWeighted => "weighted",
        RegisteredPoolFamily::BalancerStable | RegisteredPoolFamily::Curve => "stableswap",
    }
}

/// Map a registered family TAG to the request vocabulary's family spelling.
///
/// `None` only for a tag outside the registry's vocabulary — the family-parity
/// guard skips that (known-vs-known, like the variant half). Every tag the
/// registry can emit resolves, because the spelling itself is exhaustive over
/// the enum.
fn python_family_spelling(tag: &str) -> Option<&'static str> {
    RegisteredPoolFamily::from_tag(tag).map(request_spelling)
}

/// The construction echo — the identity the seam registered, ONE shape
/// shared by the flight pre-check, the GET-race arm, and the fresh build
/// (ADR-085 D5). `token0`/`token1` stay the pair-keyed families' pair echo
/// (the seam's identity guard reads them); `tokens` is the FULL token set
/// every family answers — the companion loop iterates it.
#[derive(Clone)]
struct ConstructionEcho {
    pool_id: u64,
    token0: String,
    token1: String,
    tokens: Vec<String>,
    variant: String,
    /// The standing the family's address guard established, or `None` for a
    /// family whose identity is not address-derived.
    standing: Option<IdentityStanding>,
}

/// The one construction answer (ADR-085 D3).
///
/// The registered handle plus the identity the seam registered, so a caller never
/// re-reads the registry for the handle nor re-derives the echo the core already
/// answered. Minted by [`PyBot::construct_pool`].
#[pyclass(name = "ConstructionOutcome", module = "degenbot._ffi")]
pub struct PyConstructionOutcome {
    /// The registered pool handle (the registry's own object).
    pool: Py<PyLiquidityPool>,
    /// The auto-assigned pool id.
    pool_id: u64,
    /// The requested family tag.
    family: String,
    /// The normalized variant echo the core registered.
    variant: String,
    /// Token0 (empty for the multi-token families).
    token0: String,
    /// Token1 (empty for the multi-token families).
    token1: String,
    /// The FULL registered token set, canonical order — the companion
    /// loop's iteration source (ADR-085 D5).
    tokens: Vec<String>,
    /// The identity standing the construction established ("verified" /
    /// "assumed"), or `None` for a family whose identity is not
    /// address-derived.
    standing: Option<&'static str>,
}

#[pymethods]
impl PyConstructionOutcome {
    /// The registered pool handle.
    #[getter]
    fn pool(&self, py: Python<'_>) -> Py<PyLiquidityPool> {
        self.pool.clone_ref(py)
    }

    /// The auto-assigned pool id.
    #[getter]
    const fn pool_id(&self) -> u64 {
        self.pool_id
    }

    /// The requested family tag.
    #[getter]
    fn family(&self) -> String {
        self.family.clone()
    }

    /// The normalized variant echo the core registered.
    #[getter]
    fn variant(&self) -> String {
        self.variant.clone()
    }

    /// Token0 (empty for the multi-token families).
    #[getter]
    fn token0(&self) -> String {
        self.token0.clone()
    }

    /// Token1 (empty for the multi-token families).
    #[getter]
    fn token1(&self) -> String {
        self.token1.clone()
    }

    /// The FULL registered token set, canonical order.
    #[getter]
    fn tokens(&self) -> Vec<String> {
        self.tokens.clone()
    }

    /// The identity standing this construction established.
    ///
    /// "verified" when a shipped deployment row's measured derivation
    /// reproduced the registration, "assumed" when the documented mainnet
    /// default was admitted in its place, and `None` only for a family whose
    /// identity is not address-derived (V4's pool key, Curve's coin set,
    /// Balancer's Vault pool) — no guard ran there, so there is no standing to
    /// report.
    #[getter]
    fn standing(&self) -> Option<&'static str> {
        self.standing
    }
}

/// The one construction request (ADR-085 D2).
///
/// The identity a caller resolved plus the per-family hints, carried as ONE value
/// instead of a positional/string-kwarg protocol: the family is a field the core
/// dispatches on, not the verb's name or its argument order.
#[pyclass(name = "PoolConstructionRequest", module = "degenbot._ffi")]
pub struct PyPoolConstructionRequest {
    /// The pool address the request builds.
    address: String,
    /// The family tag the core dispatches on.
    family: String,
    /// The variant the resolver identified (within the family).
    variant: Option<String>,
    /// The resolved identity's factory: consumed by the construction route
    /// and the build instead of a second `factory()` read (`None` = the
    /// route reads it once).
    factory: Option<String>,
    /// The snapshot block (`None` = chain head, resolved core-side).
    block: Option<u64>,
    /// Whether the DB tick-map arm may seed the construction.
    db: bool,
    /// V3 factory rungs for the address→identity derivation.
    factories: Vec<String>,
    /// Curve registry addresses for the LP-token/metapool lookups.
    registries: Vec<String>,
    /// Balancer V2 Vault address (the `weighted`/`balancer_stable` families).
    vault: Option<String>,
    /// The requested invariant version (family-specific).
    invariant_version: Option<u8>,
    /// The V4 on-chain pool id (normalized lowercase `0x`-prefixed 64-hex;
    /// the `managed_v4` family, validated at construction).
    pool_id: Option<String>,
    /// V4 identity overrides (the DB two-step's fallback): the currency pair.
    tokens: Option<Vec<String>>,
    /// V4 identity overrides: the pool-key fee.
    fee: Option<u32>,
    /// V4 identity overrides: the tick spacing.
    tick_spacing: Option<i32>,
    /// V4 identity overrides: the hook contract address.
    hook_address: Option<String>,
    /// V4 identity overrides: the `StateView` contract address.
    state_view_address: Option<String>,
}

impl PyPoolConstructionRequest {
    /// Assemble a request (the per-family constructors are this type's only
    /// Python entry points, so a family's required hints are checked where the
    /// family is chosen rather than where the request is consumed).
    #[expect(clippy::too_many_arguments)] // the assembler every constructor funnels through
    fn make(
        address: &str,
        family: &str,
        variant: Option<&str>,
        block: Option<u64>,
        db: bool,
        factories: Option<Vec<String>>,
        registries: Option<Vec<String>>,
        vault: Option<String>,
        invariant_version: Option<u8>,
    ) -> Self {
        Self {
            address: String::from(address),
            family: String::from(family),
            variant: variant.map(str::to_string),
            factory: None,
            block,
            db,
            factories: factories.unwrap_or_default(),
            registries: registries.unwrap_or_default(),
            vault,
            invariant_version,
            pool_id: None,
            tokens: None,
            fee: None,
            tick_spacing: None,
            hook_address: None,
            state_view_address: None,
        }
    }
}

#[pymethods]
impl PyPoolConstructionRequest {
    /// A Uniswap-style V2 constant-product pool (`factory` = the resolved
    /// identity's factory, consumed instead of re-read; `variant` = the
    /// identity's RAW spelling, carried so the seam names the identity it built
    /// instead of a null the driver could not fill).
    #[staticmethod]
    #[pyo3(signature = (address, *, factory=None, block=None, db=true, variant=None))]
    fn v2(
        address: &str,
        factory: Option<String>,
        block: Option<u64>,
        db: bool,
        variant: Option<&str>,
    ) -> Self {
        let mut request = Self::make(
            address,
            "constant_product",
            variant,
            block,
            db,
            None,
            None,
            None,
            None,
        );
        request.factory = factory;
        request
    }

    /// An Aerodrome V2 (volatile/stable) pool (`factory` = the resolved
    /// identity's factory, consumed instead of re-read).
    #[staticmethod]
    #[pyo3(signature = (address, *, factory=None, block=None, db=true))]
    fn aerodrome_v2(address: &str, factory: Option<String>, block: Option<u64>, db: bool) -> Self {
        let mut request = Self::make(
            address,
            "constant_product",
            Some(VARIANT_AERODROME),
            block,
            db,
            None,
            None,
            None,
            None,
        );
        request.factory = factory;
        request
    }

    /// A positively identified pool whose shape no construction arm models —
    /// a Balancer Vault pool that is neither weighted nor stable (a linear
    /// pool, a boosted pool's linear constituent, a gyro/quant-amm shape).
    /// The request exists so the refusal reaches the seam under THIS
    /// identity's own name, never another family's builder failure.
    #[staticmethod]
    #[pyo3(signature = (address, *, block=None, db=true))]
    fn unmodeled(address: &str, block: Option<u64>, db: bool) -> Self {
        Self::make(
            address,
            "unmodeled",
            None,
            block,
            db,
            None,
            None,
            None,
            None,
        )
    }

    /// A Balancer V2 weighted pool — `vault` is required, so it cannot be
    /// omitted at construction.
    #[staticmethod]
    #[pyo3(signature = (address, vault, *, block=None, db=true))]
    fn weighted(address: &str, vault: &str, block: Option<u64>, db: bool) -> Self {
        Self::make(
            address,
            "weighted",
            Some("balancer_weighted"),
            block,
            db,
            None,
            None,
            Some(vault.to_string()),
            None,
        )
    }

    /// A Balancer V2 stable pool — `vault` is required.
    #[staticmethod]
    #[pyo3(signature = (address, vault, *, block=None, db=true))]
    fn balancer_stable(address: &str, vault: &str, block: Option<u64>, db: bool) -> Self {
        Self::make(
            address,
            "stableswap",
            Some(VARIANT_BALANCER_STABLE),
            block,
            db,
            None,
            None,
            Some(vault.to_string()),
            None,
        )
    }

    /// A Curve `StableSwap` pool — `registries` is required (the LP-token and
    /// metapool lookups have no default).
    #[staticmethod]
    #[pyo3(signature = (address, registries, *, block=None, db=true))]
    fn curve(address: &str, registries: Vec<String>, block: Option<u64>, db: bool) -> Self {
        Self::make(
            address,
            "stableswap",
            None,
            block,
            db,
            None,
            Some(registries),
            None,
            None,
        )
    }

    /// A Uniswap V3 concentrated-liquidity pool (`factory` = the resolved
    /// identity's factory, consumed by the route's rung decision and the
    /// build instead of a second `factory()` read).
    #[staticmethod]
    #[pyo3(signature = (address, *, factories=None, invariant_version=None, factory=None, block=None, db=true))]
    fn concentrated_liquidity(
        address: &str,
        factories: Option<Vec<String>>,
        invariant_version: Option<u8>,
        factory: Option<String>,
        block: Option<u64>,
        db: bool,
    ) -> Self {
        let mut request = Self::make(
            address,
            "concentrated_liquidity",
            None,
            block,
            db,
            factories,
            None,
            None,
            invariant_version,
        );
        request.factory = factory;
        request
    }

    /// A V4 managed pool keyed by its `PoolManager` + on-chain pool id —
    /// `pool_id` is required and validated HERE (ADR-085 D3: a family's
    /// required hint is an argument, not a runtime check at the verb). The
    /// identity overrides fill the DB two-step's gaps for a pool not in the
    /// database.
    #[staticmethod]
    #[pyo3(signature = (pool_manager, pool_id, *, tokens=None, fee=None, tick_spacing=None, hook_address=None, state_view_address=None, block=None, db=true))]
    #[expect(clippy::too_many_arguments)]
    fn managed_v4(
        pool_manager: &str,
        pool_id: &str,
        tokens: Option<Vec<String>>,
        fee: Option<u32>,
        tick_spacing: Option<i32>,
        hook_address: Option<String>,
        state_view_address: Option<String>,
        block: Option<u64>,
        db: bool,
    ) -> PyResult<Self> {
        // Fail fast on a malformed id, and normalize so the single-flight
        // key and the core's parse see ONE spelling.
        let pid = hex_string_to_pool_id(pool_id)?;
        let mut request = Self::make(
            pool_manager,
            "managed_v4",
            None,
            block,
            db,
            None,
            None,
            None,
            None,
        );
        request.pool_id = Some(format!("0x{}", alloy::hex::encode(pid)));
        request.tokens = tokens;
        request.fee = fee;
        request.tick_spacing = tick_spacing;
        request.hook_address = hook_address;
        request.state_view_address = state_view_address;
        Ok(request)
    }

    /// The pool address the request builds.
    #[getter]
    fn address(&self) -> String {
        self.address.clone()
    }

    /// The family tag the core dispatches on.
    #[getter]
    fn family(&self) -> String {
        self.family.clone()
    }

    /// The variant the resolver identified.
    #[getter]
    fn variant(&self) -> Option<String> {
        self.variant.clone()
    }

    /// The resolved identity's factory — consumed by the route and the build
    /// instead of a second `factory()` read (`None` = the route reads once).
    #[getter]
    fn factory(&self) -> Option<String> {
        self.factory.clone()
    }

    /// The snapshot block (`None` = chain head, resolved core-side).
    #[getter]
    const fn block(&self) -> Option<u64> {
        self.block
    }

    /// Whether the DB tick-map arm may seed the construction.
    #[getter]
    const fn db(&self) -> bool {
        self.db
    }

    /// V3 factory rungs for the address→identity derivation.
    #[getter]
    fn factories(&self) -> Vec<String> {
        self.factories.clone()
    }

    /// Curve registry addresses for the LP-token/metapool lookups.
    #[getter]
    fn registries(&self) -> Vec<String> {
        self.registries.clone()
    }

    /// Balancer V2 Vault address (the `weighted`/`balancer_stable` families).
    #[getter]
    fn vault(&self) -> Option<String> {
        self.vault.clone()
    }

    /// The requested invariant version (family-specific).
    #[getter]
    const fn invariant_version(&self) -> Option<u8> {
        self.invariant_version
    }

    /// The V4 on-chain pool id (`None` off the `managed_v4` family).
    #[getter]
    fn pool_id(&self) -> Option<String> {
        self.pool_id.clone()
    }

    /// V4 identity overrides: the currency pair.
    #[getter]
    fn tokens(&self) -> Option<Vec<String>> {
        self.tokens.clone()
    }

    /// V4 identity overrides: the pool-key fee.
    #[getter]
    const fn fee(&self) -> Option<u32> {
        self.fee
    }

    /// V4 identity overrides: the tick spacing.
    #[getter]
    const fn tick_spacing(&self) -> Option<i32> {
        self.tick_spacing
    }

    /// V4 identity overrides: the hook contract address.
    #[getter]
    fn hook_address(&self) -> Option<String> {
        self.hook_address.clone()
    }

    /// V4 identity overrides: the `StateView` contract address.
    #[getter]
    fn state_view_address(&self) -> Option<String> {
        self.state_view_address.clone()
    }
}

#[pymethods]
impl PyBot {
    /// Construct + register a pool of ANY family through ONE entry — the
    /// construction switchboard's FFI face (ADR-059 D6: dispatch at the tier
    /// boundary, then monomorphic). The Python driver resolves the pool's
    /// `(family, variant)` identity (DB descriptor or on-chain probe) and
    /// hands it here; this adapter dispatches to the already-shipped
    /// per-family core builders so a NEW family is a new arm here — never a
    /// new branch in the Python driver.
    ///
    /// Returns the one construction answer ([`PyConstructionOutcome`]): the
    /// registered handle, its pool id, the registered family, and the identity
    /// echo — so a caller never re-reads the registry for the handle nor
    /// re-derives what the core already registered. `tokens` is the FULL
    /// registered token set (the companion loop iterates it, ADR-085 D5);
    /// `token0`/`token1` stay the pair-keyed families' pair echo.
    ///
    /// # Errors
    ///
    /// As the dispatched per-family builder; `ValueError` on an unknown family
    /// or a missing required argument (Balancer's `vault`). `RuntimeError` when
    /// the registered handle contradicts the identity echo the core answered —
    /// the divergence assertion belongs to the seam, not the driver (ADR-085 D4).
    fn construct_pool(
        &self,
        py: Python<'_>,
        request: &PyPoolConstructionRequest,
    ) -> PyResult<PyConstructionOutcome> {
        let echo = self.construct_pool_payload(py, request)?;
        let pool = self.get_pool(py, echo.pool_id).ok_or_else(|| {
            pyo3::exceptions::PyRuntimeError::new_err(format!(
                "construct_pool: registration answered pool id {} with no handle",
                echo.pool_id
            ))
        })?;
        // The driver never re-reads the handle to cross-check the echo
        // (ADR-085 D4): a divergence is this seam's bug, loud here.
        Self::assert_identity_parity(py, request, &echo, &pool)?;
        // The family the registry recorded, in the request vocabulary
        // (ADR-085 D2): the verdict answers what was registered — an
        // unmapped tag keeps the request spelling (the family half above
        // skips it the same way).
        let family = python_family_spelling(pool.family_of(py)?)
            .map_or_else(|| request.family.clone(), str::to_owned);
        Ok(PyConstructionOutcome {
            pool: Py::new(py, pool)?,
            pool_id: echo.pool_id,
            family,
            variant: echo.variant,
            token0: echo.token0,
            token1: echo.token1,
            tokens: echo.tokens,
            standing: echo.standing.map(IdentityStanding::as_str),
        })
    }
}

impl PyBot {
    /// The seam's identity-divergence guard: the identity echo the core
    /// answered and the registered HANDLE must agree, because the driver
    /// never re-reads the handle to check (ADR-085 D4). A divergence is the
    /// seam's own bug and raises loudly.
    ///
    /// The variant half compares only two KNOWN variants — a spelling either
    /// side does not classify is the registry census's business, not this
    /// guard's.
    fn assert_identity_parity(
        py: Python<'_>,
        request: &PyPoolConstructionRequest,
        echo: &ConstructionEcho,
        pool: &PyLiquidityPool,
    ) -> PyResult<()> {
        // Pair half: only the pair-keyed families echo a token pair; the
        // multi-token ones answer none (their set rides `echo.tokens` and the
        // handle), so there is no echoed pair to cross-check.
        if !echo.token0.is_empty() && !echo.token1.is_empty() {
            let (handle_token0, handle_token1) = pool.token_addresses(py)?;
            // Address hex is ASCII, so the ASCII fold is the driver's
            // `.casefold()` comparison — a checksum difference is not a
            // divergence.
            if !handle_token0.eq_ignore_ascii_case(&echo.token0)
                || !handle_token1.eq_ignore_ascii_case(&echo.token1)
            {
                return Err(pyo3::exceptions::PyRuntimeError::new_err(format!(
                    "construct_pool: core identity diverged from handle for {}: \
                     core token0={} token1={}, handle token0={handle_token0} token1={handle_token1}",
                    request.address, echo.token0, echo.token1
                )));
            }
        }

        // Family half: the request's family against the registered family's
        // tag, mapped onto the request vocabulary (ADR-085 D2 — the verdict
        // answers what was registered, never a parrot of the request). The
        // mapping is closed over the registry's 7-arm tag vocabulary; an
        // unmapped tag skips (known-vs-known, like the variant half). This
        // half runs BEFORE the variant half, whose unclassified spellings
        // early-return.
        let registered_tag = pool.family_of(py)?;
        if let Some(registered_family) = python_family_spelling(registered_tag) {
            if registered_family != request.family {
                return Err(pyo3::exceptions::PyRuntimeError::new_err(format!(
                    "construct_pool: registered family diverged from the request for {}: \
                     request family {:?} vs registered {:?} (tag {:?})",
                    request.address, request.family, registered_family, registered_tag
                )));
            }
        }

        let Some(echoed) = classify_known_variant(&echo.variant) else {
            return Ok(());
        };
        let Some(resolved) = request.variant.as_deref().and_then(classify_known_variant) else {
            return Ok(());
        };
        if echoed != resolved {
            return Err(pyo3::exceptions::PyRuntimeError::new_err(format!(
                "construct_pool: core identity diverged from the resolver for {}: \
                 resolver variant {:?} vs core echo {:?}",
                request.address,
                request.variant.as_deref().unwrap_or_default(),
                echo.variant
            )));
        }
        Ok(())
    }

    /// The construction switchboard's payload arm: the flat per-family dispatch
    /// ([`Self::construct_pool`] wraps it into the one answer). Not a pymethod:
    /// the seam presents one construction verb.
    fn construct_pool_payload(
        &self,
        py: Python<'_>,
        request: &PyPoolConstructionRequest,
    ) -> PyResult<ConstructionEcho> {
        let address = request.address.as_str();
        let family = RequestFamily::parse(&request.family)?;
        let variant = request.variant.as_deref();
        let block = request.block;
        let db = request.db;
        // An empty hint list is "the caller supplied none": the route plan
        // reads `Option` (absent = the generic-only route).
        let factories = (!request.factories.is_empty()).then(|| request.factories.clone());
        // An identity the engine does not model: a positively probed Balancer
        // Vault pool (`getPoolId()` answered) whose family probe did not, so
        // neither weighted nor stable — a linear pool, a boosted pool's linear
        // constituent, a gyro/quant-amm shape. There is no shape to build, so
        // the refusal rides the ledger's spec taxonomy under the identity's
        // own name. Routing it through any other family's builder instead
        // reports that builder's failure for a pool the family never owned
        // (the measured mislabel was the Curve arm's "curve required read
        // reverted").
        if matches!(family, RequestFamily::Unmodeled) {
            return Err(map_refusal(RefusalKind::unbuilt_spec_refusal(
                SpecRefusal::BalancerUnmodeledFamily,
            )));
        }
        let addr = parse_address(address)?;
        // The DB tick-map holder (the V3 `Tracked` arm) lives as long as the
        // request that borrows it, and the close waits for it.
        let db_handle: Option<degenbot_substrate::held_tick_maps::HeldTickMaps> =
            if matches!(family, RequestFamily::ConcentratedLiquidity) && db {
                self.db_handle()
            } else {
                None
            };
        let db_ref: Option<&dyn degenbot_db::snapshot::TickMapDb> = db_handle
            .as_ref()
            .map(|d| d as &dyn degenbot_db::snapshot::TickMapDb);
        let (construction, pair_echo) =
            Self::translate_construction_request(request, family, addr, db_ref)?;
        let family_tag = construction.family();
        // The flight identity is the construction's own: the address it
        // registers under, or a V4 `(PoolManager, pool_id)` pair (one manager
        // hosts many pools, so the pair — never the manager alone — is the
        // identity).
        let key = build_flights::flight_key(&construction, self.bot.chain_id());
        self.run_flight(
            py,
            key,
            // The registry-of-record pre-check for the address-keyed
            // families. A registered V4 pool is answered by the core door's
            // get half (the same typed result as the fresh build, and its
            // admission-gate consult), so the pre-check answers nothing
            // for that family.
            || self.registered_echo(py, family, variant, &addr),
            || {
                // The io fetch is core-owned; the failure maps to the
                // method-prefixed `RuntimeError`.
                let io = py
                    .detach(|| self.bot.require_construction_io())
                    .map_err(|_| map_no_construction_io("construct_pool"))?;
                // The construction route: the cockpit's resolved route (the
                // ordered factory rungs) rides the call; an absent list is
                // the generic-only route.
                let plan = degenbot_bot::bot_core::ConstructionRoute {
                    factories: factories
                        .clone()
                        .unwrap_or_default()
                        .iter()
                        .filter_map(|f| parse_address(f).ok())
                        .collect(),
                    generic: true,
                };
                // The get-or-register + route order + build + register
                // choreography is core-owned ([`Bot::construct_pool`]); the
                // GIL is released across the whole scope.
                let constructed = py
                    .detach(|| {
                        degenbot_core::runtime::get_runtime().block_on(self.bot.construct_pool(
                            &plan,
                            construction,
                            &io,
                            block,
                        ))
                    })
                    .into_result()
                    .map_err(|refusal| {
                        map_build_refusal(
                            "construct_pool",
                            RefusalKind::from_construction_refusal(&refusal, Some(family_tag)),
                        )
                    })?;
                let pool_id = constructed.pool_id;
                let echo = self.shape_outcome_echo(
                    py,
                    pool_id,
                    constructed.built.as_ref(),
                    constructed.standing,
                    pair_echo,
                    family,
                    variant,
                    &addr,
                )?;
                Ok((pool_id, echo))
            },
        )
    }
}

#[pymethods]
impl PyBot {
    /// Update a V2 pool's reserves from a Sync event.
    ///
    /// Returns the `pool_id` the Sync moved, or `None` when the address names no
    /// registered reserve pair: the core verb's refusal reaches the Python
    /// caller instead of being dropped one layer down.
    #[pyo3(signature = (address, reserve0, reserve1, block_number))]
    fn update_v2_pool(
        &self,
        py: Python<'_>,
        address: &str,
        reserve0: &Bound<'_, PyAny>,
        reserve1: &Bound<'_, PyAny>,
        block_number: u64,
    ) -> PyResult<Option<u64>> {
        let addr = parse_address(address)?;
        let r0 = narrow_reserve(
            crate::conversion::alloy::extract_python_u256(reserve0)?,
            "reserve0",
        )?;
        let r1 = narrow_reserve(
            crate::conversion::alloy::extract_python_u256(reserve1)?,
            "reserve1",
        )?;

        // The write guard is core-owned ([`Bot::update_v2_pool`],
        // LockSite::Core) under this py.detach (inversion class). A refused
        // apply is the verb's `None`, and it is the caller's answer: dropping it
        // here is the discard this seam exists to close.
        Ok(py.detach(|| self.bot.update_v2_pool(addr, r0, r1, block_number)))
    }

    /// Calculate the output token amount for a given input amount.
    ///
    /// Raises `ValueError` when the request cannot be priced — the swap-math
    /// overflow / not-computable on-chain-revert class, an unregistered pool,
    /// an unsupported family, or a sparse-map miss whose word recovery failed or
    /// was exhausted. Only a successfully computed zero returns `0`; a failing
    /// pool cannot masquerade as a zero quote. Callers wanting the missing word
    /// fetched and the read retried use `calculate_tokens_out_with_fetch` on the
    /// pool handle.
    #[pyo3(signature = (pool_id, zero_for_one, amount_in))]
    fn calculate_tokens_out(
        &self,
        py: Python<'_>,
        pool_id: u64,
        zero_for_one: bool,
        amount_in: &Bound<'_, PyAny>,
    ) -> PyResult<Py<PyAny>> {
        let amount = crate::conversion::alloy::extract_python_u256(amount_in)?;
        // The request assembly (sign convention), the write guard (the
        // sparse-miss recovery fills words), and the SwapRead→result
        // classification (every non-computed read a typed refusal) are
        // core-owned ([`Bot::calculate_tokens_out`]); the GIL is released across
        // it (inversion class).
        let out = py
            .detach(|| self.bot.calculate_tokens_out(pool_id, zero_for_one, amount))
            .map_err(|e| map_calc_tokens_out_err("calculate_tokens_out", &e))?;
        let bound = crate::conversion::alloy::u256_to_py(py, &out)?;
        Ok(bound.unbind())
    }

    /// Calculate the raw stableswap `get_dy` for a Curve pool (Rust-owned).
    /// Backs the companion `CurveStableswapPool
    /// .get_dy` so no Python provider / cache / calculator is on the path.
    ///
    /// Args:
    ///     `pool_id`: The pool ID returned by `register_curve_pool`.
    ///     `i`/`j`: Coin indices.
    ///     `dx`: Input amount (Python int).
    ///     `block_number`: Block to resolve against.
    ///     `override_balances`: Optional `list[int]` to use as the balance
    ///         source instead of the pool's current balances.
    ///
    /// Returns:
    ///     The raw `dy` output amount as a Python int.
    #[expect(clippy::too_many_arguments)]
    #[pyo3(signature = (pool_id, i, j, dx, block_number, override_balances=None))]
    fn curve_get_dy(
        &self,
        py: Python<'_>,
        pool_id: u64,
        i: usize,
        j: usize,
        dx: &Bound<'_, PyAny>,
        block_number: u64,
        override_balances: Option<&Bound<'_, PyAny>>,
    ) -> PyResult<Py<PyAny>> {
        let amount = crate::conversion::alloy::extract_python_u256(dx)?;
        let overrides = match override_balances {
            Some(list) => {
                let cast = list.cast::<PyList>().map_err(|_| {
                    pyo3::exceptions::PyTypeError::new_err("override_balances must be a list[int]")
                })?;
                Some(extract_u256_list(cast)?)
            }
            None => None,
        };
        // The read guard is core-owned ([`Bot::curve_get_dy`],
        // LockSite::Core); the typed error passes through so the shell's
        // `Debug`-format `ValueError` surface is unchanged.
        let out = py
            .detach(|| {
                self.bot
                    .curve_get_dy(pool_id, i, j, amount, block_number, overrides.as_deref())
            })
            .map_err(|e| pyo3::exceptions::PyValueError::new_err(format!("{e:?}")))?;
        let bound = crate::conversion::alloy::u256_to_py(py, &out)?;
        Ok(bound.unbind())
    }

    /// Calculate the required input token amount for a given output amount.
    ///
    /// Args:
    ///     `pool_id`: The pool ID returned by `register_v2_pool`.
    ///     `zero_for_one`: True for token0→token1, False for token1→token0.
    ///     `amount_out`: Desired output token amount (Python int).
    ///
    /// Returns:
    ///     The required input token amount as a Python int.
    #[pyo3(signature = (pool_id, zero_for_one, amount_out))]
    fn calculate_tokens_in(
        &self,
        py: Python<'_>,
        pool_id: u64,
        zero_for_one: bool,
        amount_out: &Bound<'_, PyAny>,
    ) -> PyResult<Py<PyAny>> {
        let amount = crate::conversion::alloy::extract_python_u256(amount_out)?;
        // ADR-037: the exact-output request assembly (positive
        // user-perspective; the required input rides back as the consumed
        // magnitude), the write guard, and the SwapRead→result classification
        // (every non-computed read a typed refusal) are core-owned
        // ([`Bot::calculate_tokens_in`]); the GIL is released across it
        // (inversion class).
        let result = py
            .detach(|| self.bot.calculate_tokens_in(pool_id, zero_for_one, amount))
            .map_err(|e| map_calc_tokens_in_err("calculate_tokens_in", &e))?;
        let bound = crate::conversion::alloy::u256_to_py(py, &result)?;
        Ok(bound.unbind())
    }

    /// Number of registered pools.
    fn pool_count(&self, py: Python<'_>) -> usize {
        // GIL hygiene: the read guard is acquired inside the core method,
        // which runs under this py.detach (inversion class).
        py.detach(|| self.bot.pool_count())
    }

    /// The chain this `PyBot` orchestrates (ADR-006 D4). Wired from the
    /// single-chain Python `Bot` facade's ``config.default_chain_id``; `0` on
    /// the bare-test-fixture path (see `PyBot::new`).
    #[getter]
    fn chain_id(&self) -> u64 {
        self.bot.chain_id()
    }

    /// Drive a raw REORGED (`removed: true`) WS log through the reorg path.
    ///
    /// The WS twin of [`PyBot::dispatch_log`] and the Python-facing mirror of
    /// the `BlockPump`'s removed-log branch: the log is decoded (the same
    /// `LogDispatcher` decode half, `Bot::try_decode_log`) to resolve its
    /// `pool_id` WITHOUT applying it forward, then the production
    /// `ReorgCoordinator` restores that pool's state to just before the log's
    /// block from its reorg journal and records the pool into the epoch
    /// `EpochDelta` ledger.
    ///
    /// A separate door rather than a `removed=` flag on `dispatch_log` because
    /// the two production call sites differ in more than the flag: forward
    /// dispatch has no verdict, while a reorg restore returns an action AND
    /// can fail hard (a too-deep reorg). The shell keeps that split.
    ///
    /// Args:
    ///     `address`: Emitter contract address (hex string, `0x` optional).
    ///     `topics`: Log topics (hex strings, `0x` optional).
    ///     `data`: ABI-encoded log data (hex string, `0x` optional).
    ///     `block_number`: Block number the reorged log belonged to; the
    ///         journal restores to its pre-block state.
    ///
    /// Returns:
    ///     `"restored"` when journal deltas were popped and the live state
    ///     changed, `"noop"` otherwise (an idempotent replay whose newest
    ///     delta is already before the target, or a log the registry does not
    ///     decode / a pool it does not know — the forward-dispatch no-op).
    ///
    /// Raises:
    ///     `ValueError`: If the log fields do not parse, or the target is at
    ///         or below the journal's earliest delta (a too-deep reorg —
    ///         production shuts the pump down on it; a driver gets the raise).
    #[pyo3(signature = (address, topics, data, block_number=0))]
    fn dispatch_reorg_log(
        &self,
        address: &str,
        topics: Vec<String>,
        data: &str,
        block_number: u64,
    ) -> PyResult<&'static str> {
        let mut log = degenbot_bot::bot_core::build_rpc_log(address, topics, data, block_number)
            .map_err(pyo3::exceptions::PyValueError::new_err)?;
        // `removed` is the ONE field a reorg log differs by: the decoders read
        // topics/data/block, and the coordinator consumes only the block +
        // pool identity.
        log.removed = true;
        let coordinator =
            degenbot_bot::bot_core::ReorgCoordinator::new(std::sync::Arc::clone(&self.bot));
        match coordinator.dispatch_reorg_log(&log, None) {
            Ok(degenbot_bot::bot_core::ReorgOutcome::Restored) => Ok("restored"),
            Ok(degenbot_bot::bot_core::ReorgOutcome::IdempotentNoop) => Ok("noop"),
            Err(e) => Err(pyo3::exceptions::PyValueError::new_err(format!(
                "dispatch_reorg_log: {e:?}"
            ))),
        }
    }

    /// Drive a raw WS log through the event bus (ADR-006 D4).
    ///
    /// This is the Python-facing mirror of the `BlockPump`'s per-log call to
    /// `Bot::dispatch_log`: decode via the registered `LogDecoder`s, apply the
    /// decoded event to the shared `BotState` under a write guard, release it,
    /// then record the touched pool into the `EpochDelta` ledger so
    /// the next solve reads fresh keys.
    ///
    /// Reconstructs an `alloy::rpc::types::Log` from the WS-log shape Python
    /// passes — `(address, topics, data, block_number)` — so an offline test
    /// can drive the full pump→dispatch→solve loop without a live node.
    /// No-op if no decoder recognizes the log or the pool isn't registered.
    ///
    /// Args:
    ///     `address`: Emitter contract address (hex string, `0x` optional).
    ///     `topics`: Log topics (hex strings, `0x` optional). `topics[0]` is
    ///         the event signature hash the decoders match against.
    ///     `data`: ABI-encoded log data (hex string, `0x` optional).
    ///     `block_number`: Block number the synthetic log belongs to.
    #[pyo3(signature = (address, topics, data, block_number=0))]
    fn dispatch_log(
        &self,
        address: &str,
        topics: Vec<String>,
        data: &str,
        block_number: u64,
    ) -> PyResult<()> {
        let log = degenbot_bot::bot_core::build_rpc_log(address, topics, data, block_number)
            .map_err(pyo3::exceptions::PyValueError::new_err)?;
        self.bot.dispatch_log(&log);
        Ok(())
    }

    /// Get a thin `PyLiquidityPool` handle for the given pool ID.
    ///
    /// Args:
    ///     `pool_id`: The pool ID returned by `register_v2_pool`.
    ///
    /// Returns:
    ///     A `PyLiquidityPool` handle, or `None` if the pool ID is not registered.
    fn get_pool(&self, py: Python<'_>, pool_id: u64) -> Option<PyLiquidityPool> {
        // GIL hygiene: the has_pool read runs under this py.detach via the core.
        if py.detach(|| self.bot.has_pool(pool_id)) {
            Some(PyLiquidityPool::new(
                self.bot.state_arc(),
                pool_id,
                self.bot.chain_id(),
            ))
        } else {
            None
        }
    }

    /// Unregister a V2/V3 pool by its contract address.
    ///
    /// ADR-007 U3. Drops the `PoolEntry`, its reorg journal, its index entry,
    /// and any buffered V3 liquidity events for the address so a re-register
    /// does not replay stale Mint/Burn onto the fresh pool. `next_pool_id` is
    /// not reused — removed ids are retired to prevent stale `PyLiquidityPool`
    /// handles aliasing to a different pool on recreate.
    ///
    /// V2/V3 path only — `PyBot` exposes `register_v2/v3_pool` (no V4;
    /// V4 registration lives on the engine wrapper, and its symmetric
    /// unregister belongs there too — see ADR-007 Consequences).
    ///
    /// Returns `True` if a pool was found and removed; `False` if the address
    /// was never registered (silent no-op, mirroring Python `PoolRegistry.remove`).
    /// Register stays refusal-on-panic for duplicates (ADR-007 U2) — the
    /// asymmetry reflects the asymmetry in the operations' invariants.
    ///
    /// Args:
    ///     `address`: The V2/V3 pool contract address (checksum or 0x-hex).
    ///     `pool_id`: Reserved — must be `None` on `PyBot`. (V4 tuple-key
    ///         unregister is engine-side; kept in the signature for parity
    ///         with `BotState::unregister_pool`.)
    ///
    /// Raises:
    ///     `ValueError`: If `address` cannot be parsed.
    #[pyo3(signature = (address, pool_id=None))]
    #[expect(clippy::needless_pass_by_value)] // PyO3 binding idiom for optional bytes
    fn unregister_pool(
        &self,
        py: Python<'_>,
        address: &str,
        pool_id: Option<Vec<u8>>,
    ) -> PyResult<bool> {
        let addr = parse_address(address)?;
        // V4 on PyBot is intentionally not exposed: registration for V4 lives
        // on the engine wrapper (bot::engine), so the symmetric V4 unregister
        // belongs there too (ADR-007 Consequences / Deferred). A `Some` here
        // would be a caller bug — surface it rather than silently no-op.
        if pool_id.is_some() {
            return Err(pyo3::exceptions::PyValueError::new_err(
                "Bot.unregister_pool does not handle V4 (pool_id set); \
                 V4 unregister is engine-side — use the engine’s unregister path.",
            ));
        }
        // The write guard is acquired inside the core method under this
        // py.detach — the GIL is released while parked on the BotState
        // write.
        Ok(py.detach(|| self.bot.unregister_pool(PoolLookup::from_address(addr))))
    }

    /// Assemble a V3 pool's tick map with `Db → Chain` precedence (Decision 6
    /// (B)). Returns `(tick_data, coverage)` on a hit, `None` on a miss (the
    /// caller falls back to the sparse RPC arm and registers inline). Raises
    /// `RuntimeError` on a Db read failure — Decision 8 (A): loud error over
    /// silent degrade.
    ///
    /// `tick_data` has the same `{tick: (liquidity_gross, liquidity_net, block)}`
    /// shape as `register_v3_pool`'s `tick_data` arg, so the builder can pass
    /// the returned dict straight back into `register_v3_pool`. Coverage is
    /// `"tracked"` on a Db hit, `"sparse"` on a Chain-arm hit.
    ///
    /// **Lock protocol**: the Db slot mutex is held only to clone the handle;
    /// the core helper runs with NO `BotState` guard held (the live pump's
    /// `state.write()` is not blocked), and the GIL is released across it.
    ///
    /// Args:
    ///   address: the V3 pool's contract address (checksummed or lowercase hex).
    ///   tick: the pool's current tick (drives the Chain arm's word computation).
    ///   `tick_spacing`: the pool's tick spacing (drives active-tick computation).
    ///   block: the snapshot block for the Chain arm's RPC reads.
    ///   io: optional `PyBotIo` whose native alloy provider backs the Chain arm.
    ///     `None` (or a non-alloy provider) → no Chain arm (Store + Db only).
    #[pyo3(signature = (address, tick=0, tick_spacing=0, block=0, io=None))]
    #[expect(
        clippy::needless_pass_by_value,
        reason = "PyO3 passes the pyclass Bound by value; borrow is internal"
    )]
    fn assemble_v3_tick_map<'py>(
        &self,
        py: Python<'py>,
        address: &str,
        tick: i64,
        tick_spacing: i64,
        block: u64,
        io: Option<pyo3::Bound<'_, crate::bot::py_bot_io::PyBotIo>>,
    ) -> PyResult<Option<(Bound<'py, PyDict>, String)>> {
        let addr = parse_address(address)?;
        let tick_i32 = i32::try_from(tick)
            .map_err(|_| pyo3::exceptions::PyValueError::new_err("tick out of int24 range"))?;
        let spacing_i32 = i32::try_from(tick_spacing)
            .map_err(|_| pyo3::exceptions::PyValueError::new_err("tick_spacing out of range"))?;
        let db = self.db_handle();
        // extract the native alloy provider from `io` + construct an
        // `AlloyTickWordSource` (Option B — pure-Rust choreography, no GIL
        // re-entry per RPC). `None` when `io=None` or the provider isn't
        // alloy-backed → Chain arm short-circuits (current behavior).
        let chain: Option<std::sync::Arc<dyn degenbot_pools::TickWordSource>> =
            io.as_ref().and_then(|io_bound| {
                io_bound
                    .try_borrow()
                    .ok()
                    .and_then(|borrowed| crate::bot::pool::make_tick_bootstrap_rpc(&borrowed))
            });
        let result = py.detach(|| {
            Bot::assemble_v3_tick_map(
                db.as_ref()
                    .map(|d| d as &dyn degenbot_db::snapshot::TickMapDb),
                addr,
                tick_i32,
                spacing_i32,
                block,
                chain.as_deref(),
            )
        });
        let Some((rows, coverage)) = result.map_err(|e| crate::db::assembly_err_to_py(&e))? else {
            return Ok(None);
        };
        let dict = build_tick_rows_py(py, &rows)?;
        let cov_str = match coverage {
            degenbot_pools::PoolTickCoverage::Tracked => "tracked",
            degenbot_pools::PoolTickCoverage::Sparse => "sparse",
        };
        Ok(Some((dict, cov_str.to_string())))
    }

    /// Assemble a V4 pool's tick map from the stored DB snapshot — V4 twin of
    /// [`Self::assemble_v3_tick_map`]. Same precedence, miss, and error
    /// semantics; returns `(tick_data, coverage)` on a hit, `None` on miss,
    /// `RuntimeError` on Db error.
    ///
    /// Args:
    ///   `pool_manager`: the V4 `PoolManager` contract address (Db key).
    ///   `pool_id`: the V4 pool id as a 32-byte hex `str` (`0x...`) or `bytes`.
    ///   `state_view`: the V4 `StateView` contract address (Chain-arm RPC target).
    ///   `tick`/`tick_spacing`/`block`/`io`: see [`Self::assemble_v3_tick_map`].
    #[pyo3(signature = (pool_manager, pool_id, state_view, tick=0, tick_spacing=0, block=0, io=None))]
    #[expect(
        clippy::too_many_arguments,
        clippy::needless_pass_by_value,
        reason = "PyO3 wrapper over the precedence helper; signature mirrors Python surface"
    )]
    fn assemble_v4_tick_map<'py>(
        &self,
        py: Python<'py>,
        pool_manager: &str,
        pool_id: &Bound<'_, PyAny>,
        state_view: &str,
        tick: i64,
        tick_spacing: i64,
        block: u64,
        io: Option<pyo3::Bound<'_, crate::bot::py_bot_io::PyBotIo>>,
    ) -> PyResult<Option<(Bound<'py, PyDict>, String)>> {
        let mgr = parse_address(pool_manager)?;
        let state_view_addr = parse_address(state_view)?;
        let tick_i32 = i32::try_from(tick)
            .map_err(|_| pyo3::exceptions::PyValueError::new_err("tick out of int24 range"))?;
        let spacing_i32 = i32::try_from(tick_spacing)
            .map_err(|_| pyo3::exceptions::PyValueError::new_err("tick_spacing out of range"))?;
        // V4 pool id is `B256` ([u8; 32]); accept either a 0x-hex str or 32
        // bytes (mirror `db/snapshot.rs::get_pool_snapshot_v4`'s arg accept).
        let pool_id_hash = if let Ok(s) = pool_id.extract::<String>() {
            <alloy::primitives::B256 as std::str::FromStr>::from_str(&s)
                .map_err(|e| pyo3::exceptions::PyValueError::new_err(format!("bad pool_id: {e}")))?
        } else if let Ok(bytes) = pool_id.extract::<&[u8]>() {
            if bytes.len() != 32 {
                return Err(pyo3::exceptions::PyValueError::new_err(format!(
                    "V4 pool_id bytes must be exactly 32 long, got {}",
                    bytes.len()
                )));
            }
            let mut arr = [0u8; 32];
            arr.copy_from_slice(bytes);
            alloy::primitives::B256::from(arr)
        } else {
            return Err(pyo3::exceptions::PyTypeError::new_err(
                "pool_id must be a 0x-hex str or 32-byte bytes",
            ));
        };
        let db = self.db_handle();
        let pool_id_inner: degenbot_decoders::v4_swap_decoder::V4PoolId = pool_id_hash.0; // B256 = FixedBytes<32>; .0 is [u8; 32]
        let chain: Option<std::sync::Arc<dyn degenbot_pools::TickWordSource>> =
            io.as_ref().and_then(|io_bound| {
                io_bound
                    .try_borrow()
                    .ok()
                    .and_then(|borrowed| crate::bot::pool::make_tick_bootstrap_rpc(&borrowed))
            });
        let result = py.detach(|| {
            Bot::assemble_v4_tick_map(
                db.as_ref()
                    .map(|d| d as &dyn degenbot_db::snapshot::TickMapDb),
                mgr,
                state_view_addr,
                pool_id_inner,
                tick_i32,
                spacing_i32,
                block,
                chain.as_deref(),
            )
        });
        let Some((rows, coverage)) = result.map_err(|e| crate::db::assembly_err_to_py(&e))? else {
            return Ok(None);
        };
        let dict = build_tick_rows_py(py, &rows)?;
        let cov_str = match coverage {
            degenbot_pools::PoolTickCoverage::Tracked => "tracked",
            degenbot_pools::PoolTickCoverage::Sparse => "sparse",
        };
        Ok(Some((dict, cov_str.to_string())))
    }

    /// Register a V3 pool by contract address, optionally seeding `tick_data`
    /// inline.
    ///
    /// Returns the auto-assigned pool ID.
    #[expect(clippy::too_many_arguments)]
    ///
    /// ADR-006: the seed rides the one `BotState` write because `resume()`
    /// runs before `build_paths`. Registering with an empty `tick_data` and
    /// seeding through a separate pool write loses updates — a pump Mint/Burn
    /// landing between register and seed is applied to the empty `tick_data`
    /// and then clobbered by the seed overwrite (a lost update the on-chain
    /// `verify_liquidity_maps` reproduces). With the seed folded into
    /// `register_v3_pool`, the pool is never visible to the pump unseeded, so
    /// pump events always land on top of the seed and are never overwritten.
    ///
    /// `tick_data` is ``{tick: (liquidity_gross, liquidity_net, block)}``
    /// (symmetric with ``PyLiquidityPool.tick_data_snapshot``).
    /// `coverage` is ``"tracked"`` (complete DB snapshot) or ``"sparse"``
    /// (RPC-fetched active word only / no snapshot).
    ///
    /// `known_bitmap_words` are the tick-bitmap WORD positions the caller
    /// looked up on-chain and found EMPTY. They are seeded INLINE (same write
    /// lock as the `tick_data` seed), so a checked word is never re-fetched —
    /// no post-register seed call is needed. It takes any iterable of word ints
    /// (a `list`/`set`/`tuple`, a `range`, a `frozenset`, a one-shot generator,
    /// or a `dict` whose keys are the words) EXCEPT `str` and `bytes`: both are
    /// iterable — `bytes` is mathematically an `Iterable[int]` — but they are a
    /// byte string and text rather than a declaration of words, so they are
    /// refused by name with `TypeError`. The public type is
    /// `Iterable[SupportsIndex] | None`.
    /// Sparse pools record them; Tracked pools ignore them (a complete bitmap
    /// has no miss to prevent).
    #[pyo3(signature = (address, token0, token1, fee, tick_spacing, factory, sqrt_price_x96, liquidity, tick, tick_data=None, update_block=0, coverage="sparse", tick_data_fetcher=None, tick_data_block=None, slot_layout=None, known_bitmap_words=None))]
    fn register_v3_pool(
        &self,
        py: Python<'_>,
        address: &str,
        token0: &str,
        token1: &str,
        fee: u32,
        tick_spacing: i32,
        factory: &str,
        sqrt_price_x96: &Bound<'_, PyAny>,
        liquidity: &Bound<'_, PyAny>,
        tick: i32,
        tick_data: Option<Bound<'_, PyDict>>,
        update_block: u64,
        coverage: &str,
        tick_data_fetcher: Option<Bound<'_, PyAny>>,
        tick_data_block: Option<u64>,
        slot_layout: Option<&str>,
        known_bitmap_words: Option<&Bound<'_, PyAny>>,
    ) -> PyResult<(u64, &'static str)> {
        let addr = parse_address(address)?;
        let t0 = parse_address(token0)?;
        let t1 = parse_address(token1)?;
        let fac = parse_address(factory)?;
        let spx = crate::conversion::alloy::extract_python_u256(sqrt_price_x96)?;
        // liquidity is uint128 — extracted as U256 then narrowed.
        let liq = crate::conversion::alloy::extract_python_u256(liquidity)?.to::<u128>();

        // The seed boundary owns the wire shape; `None` means no seed.
        let rust_tick_data = TickData::from_py_optional(tick_data)?;
        let cov = match coverage {
            "tracked" => PoolTickCoverage::Tracked,
            "sparse" => PoolTickCoverage::Sparse,
            other => {
                return Err(pyo3::exceptions::PyValueError::new_err(format!(
                    "register_v3_pool: coverage must be 'tracked' or 'sparse', got {other:?}",
                )));
            }
        };

        // concentrated liquidity slot layout : an explicit "pancakeswap" override forces the
        // PancakeV3 layout (the Python driver knows the pool class for
        // non-JSON deployments); "uniswap"/None defer to the deployment
        // table, resolved inside the core method. Validated BEFORE any
        // RPC-adjacent work (cheap string check first — no malformed
        // argument behind a CREATE2 verify).
        let slot_override = match slot_layout {
            Some("pancakeswap") => Some(degenbot_pools::ConcentratedLiquiditySlotLayout::PancakeV3),
            Some("uniswap") | None => None,
            Some(other) => {
                return Err(pyo3::exceptions::PyValueError::new_err(format!(
                    "register_v3_pool: slot_layout must be 'uniswap' or 'pancakeswap', got {other:?}"
                )));
            }
        };

        // The CREATE2 verify, deployer/init-hash resolution, and the
        // write-lock acquisition live inside the door's V3 request interior.
        // The seed fetcher is wrapped here (GIL held) — a Python callback
        // cannot cross into the core closure — and the remaining params are
        // all `Send`; the error is mapped to a `PyErr` OUTSIDE the detach
        // (GIL-held) since `PyErr` construction needs the interpreter.
        let fetcher = tick_data_fetcher
            .filter(|f| !f.is_none())
            .map(|f| crate::bot::pool::make_tick_fetcher(f.clone().unbind()));
        let checked_words = extract_checked_bitmap_words(known_bitmap_words, "register_v3_pool")?;
        let registered = py.detach(|| {
            let slot_layout = self.bot.v3_slot_layout_for(fac, slot_override);
            self.bot
                .register(PoolRegistration::V3(Box::new(RegisterV3PoolParams {
                    address: addr,
                    token0: t0,
                    token1: t1,
                    fee,
                    tick_spacing,
                    factory: fac,
                    sqrt_price_x96: spx,
                    liquidity: liq,
                    tick,
                    tick_data: rust_tick_data,
                    update_block,
                    tick_data_block,
                    coverage: cov,
                    fetcher,
                    slot_layout,
                    known_bitmap_words: checked_words,
                    ..Default::default()
                })))
                .map_err(map_refusal)
        })?;
        guarded_registration(registered)
    }

    /// Register a V4 pool by `(pool_manager, pool_id)`.
    ///
    /// Returns the auto-assigned pool ID. The admission rules live in
    /// `BotState::register_v4_pool`: pools with a STATIC fee exceeding the
    /// executor's 2-byte encoding limit (`fee > 65535`) are rejected here,
    /// surfacing as the typed `HighFeePoolRejectedError` so Python classifies by
    /// type, not string matching. Amount-modifying hooked pools are ADMITTED
    /// (ADR-037): the registered hook address drives the simulation caveat
    /// and the finalist re-quote. F1 pools keyed at the dynamic-fee sentinel
    /// (`fee == 0x0080_0000`) are ADMITTED too — their search-time fee is the
    /// last measured hook charge per direction. The FULL `hook_address` rides
    /// into the registered pool key so the identity round-trips
    /// `keccak(abi.encode(pool_key))`.
    ///
    /// ADR-006: the snapshot `tick_data` is seeded INLINE in
    /// `register_v4_pool` (one `BotState` write lock) so the pool is never
    /// visible to the live pump (resumed before `build_paths`) in an unseeded
    /// state. Registering with empty `tick_data` and seeding through a
    /// separate pool write loses updates — a pump `ModifyLiquidity` landing
    /// in that window is applied and then clobbered by the seed overwrite
    /// (V4 tick-map desync → `verify_liquidity_maps` mismatch), the same
    /// invariant the V3 registration upholds.
    ///
    /// `known_bitmap_words` is the V4 twin of the V3 argument — the checked
    /// (on-chain-empty) tick-bitmap WORD positions, seeded INLINE in the
    /// registration (Sparse pools only; Tracked pools ignore them). Its
    /// accepted shapes are the V3 argument's, `str` and `bytes` excluded: both
    /// are iterable (`bytes` is mathematically an `Iterable[int]`), yet they are
    /// a byte string and text, never a declaration of words, so they are
    /// refused by name with `TypeError`. The public type is
    /// `Iterable[SupportsIndex] | None`.
    ///
    /// Raises:
    ///     `HighFeePoolRejectedError`: If `fee > 65535` (executor can't encode;
    ///         the `0x800000` dynamic-fee sentinel is exempt — it is not a
    ///         static fee).
    ///     `ValueError`: If `addresses/pool_id` are malformed or already
    ///         registered.
    #[expect(clippy::too_many_arguments)]
    #[pyo3(signature = (pool_manager, pool_id_hex, currency0, currency1, fee, tick_spacing, hook_address, sqrt_price_x96, liquidity, tick, block, tick_data=None, coverage="sparse", tick_data_fetcher=None, protocol_fee=0, tick_data_block=None, known_bitmap_words=None, state_view=None))]
    fn register_v4_pool(
        &self,
        py: Python<'_>,
        pool_manager: &str,
        pool_id_hex: &str,
        currency0: &str,
        currency1: &str,
        fee: u32,
        tick_spacing: i32,
        // The REAL hook contract address (None/empty = no hook). Registered
        // in the pool key in full so the identity round-trips
        // keccak(abi.encode(pool_key)) (pool-ID mismatch regression); the
        // permission mask is derived from that address, never carried.
        hook_address: Option<&str>,
        sqrt_price_x96: &Bound<'_, PyAny>,
        liquidity: u128,
        tick: i32,
        block: u64,
        tick_data: Option<Bound<'_, pyo3::types::PyDict>>,
        coverage: &str,
        tick_data_fetcher: Option<Bound<'_, PyAny>>,
        protocol_fee: u32,
        tick_data_block: Option<u64>,
        known_bitmap_words: Option<&Bound<'_, PyAny>>,
        // The V4 `StateView` contract for the pool's tick-word reads (NOT
        // the `PoolManager`). `None` when the registering path does not know
        // one — such pools never build a chain read key (their stored source
        // ignores the key).
        state_view: Option<&str>,
    ) -> PyResult<u64> {
        let state_view_addr = state_view
            .filter(|s| !s.is_empty())
            .map(|s| {
                s.parse::<Address>().map_err(|e| {
                    pyo3::exceptions::PyValueError::new_err(format!(
                        "Invalid state_view address: {e}"
                    ))
                })
            })
            .transpose()?
            .unwrap_or_default();
        let pm = pool_manager.parse::<Address>().map_err(|e| {
            pyo3::exceptions::PyValueError::new_err(format!("Invalid pool_manager address: {e}"))
        })?;
        let pool_id = hex_string_to_pool_id(pool_id_hex)?;
        let c0 = currency0.parse::<Address>().map_err(|e| {
            pyo3::exceptions::PyValueError::new_err(format!("Invalid currency0 address: {e}"))
        })?;
        let c1 = currency1.parse::<Address>().map_err(|e| {
            pyo3::exceptions::PyValueError::new_err(format!("Invalid currency1 address: {e}"))
        })?;
        let sp = crate::conversion::alloy::extract_python_u256(sqrt_price_x96)?;
        // Seed inline so the pool is never visible to the live pump unseeded
        // (ADR-006).
        let rust_tick_data = TickData::from_py_optional(tick_data)?;
        let cov = match coverage {
            "tracked" => PoolTickCoverage::Tracked,
            "sparse" => PoolTickCoverage::Sparse,
            other => {
                return Err(pyo3::exceptions::PyValueError::new_err(format!(
                    "register_v4_pool: coverage must be 'tracked' or 'sparse', got {other:?}",
                )));
            }
        };
        let hook_addr = hook_address
            .filter(|s| !s.is_empty())
            .map(|s| {
                s.parse::<Address>().map_err(|e| {
                    pyo3::exceptions::PyValueError::new_err(format!("Invalid hook_address: {e}"))
                })
            })
            .transpose()?
            .unwrap_or_default();
        let checked_words = extract_checked_bitmap_words(known_bitmap_words, "register_v4_pool")?;
        let params = RegisterV4PoolParams {
            pool_manager: pm,
            pool_id,
            pool_key: V4PoolKey {
                currency0: c0,
                currency1: c1,
                fee,
                tick_spacing,
                // The REAL hook address — the identity must round-trip
                // keccak(abi.encode(pool_key)) (pool-ID mismatch).
                hooks: hook_addr,
            },
            state_view: state_view_addr,
            protocol_fee,
            sqrt_price_x96: sp,
            liquidity,
            tick,
            tick_data: rust_tick_data,
            update_block: block,
            tick_data_block,
            coverage: cov,
            fetcher: tick_data_fetcher
                .filter(|f| !f.is_none())
                .map(|f| crate::bot::pool::make_tick_fetcher(f.clone().unbind())),
            known_bitmap_words: checked_words,
        };
        // ADR-078 D3 step 3: the params ride the ONE door request and
        // dispatch through the engine verb ([`Bot::register`]); the
        // get-or-register key guard and the admission floor (which records
        // the keyed admission verdicts) are core-owned behind it. The GIL is
        // released across the verb (see `register_token`);
        // `RegisterV4PoolParams` is `Send`, and the refusal is mapped to a
        // `PyErr` OUTSIDE the closure via the one refusal mapper
        // (`map_refusal`).
        py.detach(|| self.bot.register(PoolRegistration::V4(Box::new(params))))
            .map_err(map_refusal)
            .map(RegisteredPool::pool_id)
    }

    /// Register a Curve `StableSwap` pool by contract address.
    ///
    /// Returns the auto-assigned pool ID. The `tokens` / `rate_multipliers` /
    /// `balances` lists must all have the same length `N` (the coin count).
    ///
    /// Raises:
    ///     `ValueError`: If the pool address is malformed or already
    ///         registered, the list lengths mismatch, or a strategy
    ///         discriminant names no axis (the seven `PoolStrategies` bytes are
    ///         decoded here, the one boundary that receives them, so the core
    ///         stores typed axes and never a guessed default).
    #[expect(clippy::too_many_arguments)]
    // `y_variant` / `yd_variant` carry the public Python kwargs' names, which
    // in turn mirror the `resolve_y_variant` / `resolve_yd_variant`
    // discriminants the core assigns (`degenbot_pools::sim::curve_strategies`);
    // they are intentional domain terms, not a naming slip, so the
    // `similar_names` nudge does not apply here.
    #[expect(clippy::similar_names)]
    #[pyo3(signature = (
        address,
        tokens,
        a_coefficient,
        a_precision,
        fee,
        admin_fee,
        rate_multipliers,
        balances,
        update_block,
        swap_style=1,
        lending_rate_style=1,
        d_variant=1,
        y_variant=1,
        yd_variant=1,
        base_pool=None,
        initial_a_coefficient=None,
        future_a_coefficient=None,
        initial_a_coefficient_time=None,
        future_a_coefficient_time=None,
        create_timestamp=None,
        fee_gamma=None,
        mid_fee=None,
        offpeg_fee_multiplier=None,
        out_fee=None,
        gamma=None,
        lp_token=None,
        use_lending=None,
        precision_multipliers=None,
        tokens_underlying=None,
        metapool_rate_style=1,
        metapool_underlying_style=1,
        data_provider=None
    ))]
    fn register_curve_pool(
        &self,
        py: Python<'_>,
        address: &str,
        tokens: &Bound<'_, PyList>,
        a_coefficient: u128,
        a_precision: u128,
        fee: u64,
        admin_fee: u64,
        rate_multipliers: &Bound<'_, PyList>,
        balances: &Bound<'_, PyList>,
        update_block: u64,
        swap_style: u8,
        lending_rate_style: u8,
        d_variant: u8,
        y_variant: u8,
        yd_variant: u8,
        base_pool: Option<&str>,
        initial_a_coefficient: Option<u128>,
        future_a_coefficient: Option<u128>,
        initial_a_coefficient_time: Option<u64>,
        future_a_coefficient_time: Option<u64>,
        create_timestamp: Option<u64>,
        fee_gamma: Option<u64>,
        mid_fee: Option<u64>,
        offpeg_fee_multiplier: Option<u64>,
        out_fee: Option<u64>,
        gamma: Option<u64>,
        lp_token: Option<&str>,
        use_lending: Option<&Bound<'_, PyList>>,
        precision_multipliers: Option<&Bound<'_, PyList>>,
        tokens_underlying: Option<&Bound<'_, PyList>>,
        metapool_rate_style: u8,
        metapool_underlying_style: u8,
        data_provider: Option<Bound<'_, PyAny>>,
    ) -> PyResult<u64> {
        let addr = parse_address(address)?;
        let token_addrs = parse_address_list(tokens)?;
        let rate_mults = extract_u256_list(rate_multipliers)?;
        let bal_vals = extract_u256_list(balances)?;
        let base = match base_pool {
            Some(s) => Some(parse_address(s)?),
            None => None,
        };
        let lp = match lp_token {
            Some(s) => Some(parse_address(s)?),
            None => None,
        };
        let use_lend: Vec<bool> = match use_lending {
            Some(l) => l.extract()?,
            None => Vec::new(),
        };
        let prec_mults: Vec<alloy::primitives::U256> = match precision_multipliers {
            Some(l) => extract_u256_list(l)?,
            None => Vec::new(),
        };
        let tokens_under = match tokens_underlying {
            Some(l) => Some(parse_address_list(l)?),
            None => None,
        };
        let p = RegisterCurvePoolParams {
            address: addr,
            tokens: token_addrs,
            a_coefficient,
            a_precision,
            fee,
            admin_fee,
            rate_multipliers: rate_mults,
            balances: bal_vals,
            update_block,
            swap_style: curve_axis(swap_style, "swap_style", SwapStyle::try_from_u8)?,
            lending_rate_style: curve_axis(
                lending_rate_style,
                "lending_rate_style",
                LendingRateStyle::try_from_u8,
            )?,
            d_variant: curve_axis(d_variant, "d_variant", DVariant::try_from_u8)?,
            y_variant: curve_axis(y_variant, "y_variant", YVariant::try_from_u8)?,
            yd_variant: curve_axis(yd_variant, "yd_variant", YDVariant::try_from_u8)?,
            base_pool: base,
            initial_a_coefficient,
            future_a_coefficient,
            initial_a_coefficient_time,
            future_a_coefficient_time,
            create_timestamp,
            fee_gamma,
            mid_fee,
            offpeg_fee_multiplier,
            out_fee,
            gamma,
            lp_token: lp,
            use_lending: use_lend,
            precision_multipliers: prec_mults,
            tokens_underlying: tokens_under,
            metapool_rate_style: curve_axis(
                metapool_rate_style,
                "metapool_rate_style",
                MetapoolRateStyle::try_from_u8,
            )?,
            metapool_underlying_style: curve_axis(
                metapool_underlying_style,
                "metapool_underlying_style",
                MetapoolUnderlyingStyle::try_from_u8,
            )?,
            data_provider: data_provider
                .map(|b| crate::bot::pool::make_curve_data_provider(b.unbind())),
        };
        // ADR-078 D3 step 3: the params ride the ONE door request and
        // dispatch through the engine verb ([`Bot::register`]) — the
        // get-or-register reuse guard and the door's typed duplicate
        // refusal are core-owned behind it. The GIL is released while parked
        // on the BotState write.
        py.detach(|| self.bot.register(PoolRegistration::Curve(Box::new(p))))
            .map_err(map_refusal)
            .map(RegisteredPool::pool_id)
    }

    /// Build + register a Curve `StableSwap` pool through the Rust `PoolBuilder`
    /// — the Curve twin of [`Self::build_v2_pool`].
    /// The core `builder::build_curve_pool` runs the full detection
    /// choreography (coins + balances, `A`/`fee`/`admin_fee`, A-ramping,
    /// lending, crypto params, `lp_token`, metapool base + underlying coins,
    /// ERC20 decimals) and constructs a Rust `RpcCurveDataProvider` —
    /// so the pool is registered with a **Rust-native** on-chain data
    /// provider, not a Python `CurveDataProviderImpl`. Returns the `pool_id`
    /// (`get_pool(id)` after this). `registry_addresses` is the list of
    /// Curve registry/factory contract addresses consulted for the `lp_token`
    /// / metapool lookups.
    ///
    /// `block` defaults to the current chain head.
    ///
    /// Raises:
    ///     `RuntimeError`: No `ConstructionIo` attached (requires an alloy
    ///         provider).
    ///     `PoolBuildRpcError`: A builder read failed — the pool's state was
    ///         never read, so the refusal is retryable.
    ///     `PoolBuildDecodeError`: A builder read answered a value no pool can
    ///         hold (permanent for the observed state).
    #[pyo3(signature = (address, registry_addresses, block=None))]
    fn build_curve_pool(
        &self,
        py: Python<'_>,
        address: &str,
        registry_addresses: &Bound<'_, PyList>,
        block: Option<u64>,
    ) -> PyResult<u64> {
        let addr = parse_address(address)?;
        let registry = parse_address_list(registry_addresses)?;
        // The fetch/detect/register choreography is core-owned
        // ([`Bot::build_and_register_curve_pool`]); the GIL is released
        // across the whole scope.
        py.detach(|| {
            self.bot
                .build_and_register_curve_pool(addr, &registry, block)
        })
        .map_err(|kind| map_build_refusal("build_curve_pool", kind))
    }

    /// Register a Balancer V2 weighted pool.
    ///
    /// Stores immutable pool config (`pool_id`, vault, tokens, weights,
    /// `scaling_factors`, `swap_fee`, `pow_version`) + registration balances + a
    /// genesis reorg journal delta. The Python `BalancerV2Pool` companion is
    /// constructed over the returned `PyLiquidityPool` handle (call
    /// `get_pool(id)` after this).
    ///
    /// Returns the auto-assigned numeric pool ID. `tokens` / `weights` /
    /// `scaling_factors` / `balances` lists MUST all have length `N`.
    ///
    /// Raises:
    ///     `ValueError`: If an address is malformed, the pool is already
    ///         registered, the list lengths mismatch, or `pool_id_hex` is not
    ///         a 32-byte hex string.
    #[expect(clippy::too_many_arguments)]
    #[pyo3(signature = (
        address,
        vault,
        pool_id_hex,
        tokens,
        weights,
        scaling_factors,
        swap_fee,
        pow_version,
        balances,
        update_block
    ))]
    fn register_balancer_weighted_pool(
        &self,
        py: Python<'_>,
        address: &str,
        vault: &str,
        pool_id_hex: &str,
        tokens: &Bound<'_, PyList>,
        weights: &Bound<'_, PyList>,
        scaling_factors: &Bound<'_, PyList>,
        swap_fee: u128,
        pow_version: u8,
        balances: &Bound<'_, PyList>,
        update_block: u64,
    ) -> PyResult<u64> {
        let addr = parse_address(address)?;
        let vault_addr = parse_address(vault)?;
        let pool_id_bytes = hex_string_to_pool_id(pool_id_hex)?;
        let token_addrs = parse_address_list(tokens)?;
        let weight_vals = extract_u256_list(weights)?;
        let scaling_vals = extract_u256_list(scaling_factors)?;
        let bal_vals = extract_u256_list(balances)?;
        let p = RegisterBalancerWeightedPoolParams {
            address: addr,
            vault: vault_addr,
            pool_id: pool_id_bytes,
            tokens: token_addrs,
            weights: weight_vals,
            scaling_factors: scaling_vals,
            swap_fee,
            pow_version,
            balances: bal_vals,
            update_block,
        };
        // ADR-078 D3 step 3: the params ride the ONE door request and
        // dispatch through the engine verb ([`Bot::register`]) — see
        // `register_curve_pool`. The GIL is released across this py.detach —
        // never hold the GIL while parked on the BotState write.
        py.detach(|| {
            self.bot
                .register(PoolRegistration::BalancerWeighted(Box::new(p)))
        })
        .map_err(map_refusal)
        .map(RegisteredPool::pool_id)
    }

    /// Register a Balancer V2 stable pool.
    ///
    /// Stores immutable pool config (`pool_id`, vault, tokens, amp,
    /// `scaling_factors`, `swap_fee`, `bpt_idx`, `invariant_version`) +
    /// registration balances + a genesis reorg journal delta. The Python
    /// `BalancerV2StablePool` companion is constructed over the returned
    /// `PyLiquidityPool` handle (call `get_pool(id)` after this).
    ///
    /// Returns the auto-assigned numeric pool ID. `tokens` / `scaling_factors`
    /// / `balances` lists MUST all have length `N`. `bpt_idx` is `None` for
    /// `MetaStablePools` and `Some(i)` (`i < N`) for `ComposableStablePools`.
    ///
    /// Raises:
    ///     `ValueError`: If an address is malformed, the pool is already
    ///         registered, the list lengths mismatch, `bpt_idx` is
    ///         out-of-range, or `pool_id_hex` is not a 32-byte hex string.
    #[expect(clippy::too_many_arguments)]
    #[pyo3(signature = (
        address,
        vault,
        pool_id_hex,
        tokens,
        amp,
        scaling_factors,
        swap_fee,
        bpt_idx,
        invariant_version,
        balances,
        update_block,
        rate_provider=None
    ))]
    fn register_balancer_stable_pool(
        &self,
        py: Python<'_>,
        address: &str,
        vault: &str,
        pool_id_hex: &str,
        tokens: &Bound<'_, PyList>,
        amp: u128,
        scaling_factors: &Bound<'_, PyList>,
        swap_fee: u128,
        bpt_idx: Option<usize>,
        invariant_version: u8,
        balances: &Bound<'_, PyList>,
        update_block: u64,
        rate_provider: Option<Bound<'_, PyAny>>,
    ) -> PyResult<u64> {
        let addr = parse_address(address)?;
        let vault_addr = parse_address(vault)?;
        let pool_id_bytes = hex_string_to_pool_id(pool_id_hex)?;
        let token_addrs = parse_address_list(tokens)?;
        let scaling_vals = extract_u256_list(scaling_factors)?;
        let bal_vals = extract_u256_list(balances)?;
        let provider =
            rate_provider.map(|b| crate::bot::pool::make_balancer_rate_provider(b.unbind()));
        let params = RegisterBalancerStablePoolParams {
            address: addr,
            vault: vault_addr,
            pool_id: pool_id_bytes,
            tokens: token_addrs,
            amp,
            scaling_factors: scaling_vals,
            swap_fee,
            bpt_idx,
            invariant_version,
            balances: bal_vals,
            update_block,
            rate_provider: provider,
        };
        // ADR-078 D3 step 3: the params ride the ONE door request and
        // dispatch through the engine verb ([`Bot::register`]) — see
        // `register_curve_pool`. No GIL while parked on the BotState write
        // (see `unregister_pool`).
        py.detach(|| {
            self.bot
                .register(PoolRegistration::BalancerStable(Box::new(params)))
        })
        .map_err(map_refusal)
        .map(RegisteredPool::pool_id)
    }

    /// Register an Aerodrome V2 pool by contract address (ADR-005 Aerodrome
    /// state port).
    ///
    /// Stores immutable identity (address, tokens, factory, variant, stable
    /// flag, unidirectional fee) + the registration reserves + a genesis
    /// reorg-journal anchor (mirror of V2's discipline). Returns the
    /// auto-assigned pool ID. Call `get_pool(id)` after this to obtain the
    /// `PyLiquidityPool` handle.
    ///
    /// Raises:
    ///     `PoolAlreadyRegisteredError`: If a pool at this address is
    ///         already registered (a `PoolRegistrationError`/`ValueError`
    ///         subclass — the typed twin of the V2/V3 duplicate rejection).
    ///     `ValueError`: If an address is malformed or `variant` is not a
    ///         recognized Aerodrome variant.
    #[expect(clippy::too_many_arguments)]
    #[pyo3(signature = (address, token0, token1, factory, variant, stable, fee_numer, fee_denom, token0_decimals, token1_decimals, reserve0, reserve1, update_block=0))]
    fn register_aerodrome_pool(
        &self,
        py: Python<'_>,
        address: &str,
        token0: &str,
        token1: &str,
        factory: &str,
        variant: &str,
        stable: bool,
        fee_numer: u64,
        fee_denom: u64,
        token0_decimals: u8,
        token1_decimals: u8,
        reserve0: &Bound<'_, PyAny>,
        reserve1: &Bound<'_, PyAny>,
        update_block: u64,
    ) -> PyResult<(u64, &'static str)> {
        let addr = parse_address(address)?;
        let t0 = parse_address(token0)?;
        let t1 = parse_address(token1)?;
        let fac = parse_address(factory)?;
        let r0 = narrow_reserve(
            crate::conversion::alloy::extract_python_u256(reserve0)?,
            "reserve0",
        )?;
        let r1 = narrow_reserve(
            crate::conversion::alloy::extract_python_u256(reserve1)?,
            "reserve1",
        )?;
        let variant_enum = DexVariant::try_from(variant)
            .map_err(|err| pyo3::exceptions::PyValueError::new_err(err.to_string()))?;

        // The Aerodrome fee is a CHARGED fraction — the opposite direction
        // from the V2 retained pair — and it is validated here: an out-of-range
        // answer raises instead of registering a pool it could not price.
        let fee = fee_fraction_param(fee_numer, fee_denom)?;

        // ADR-078 D3 step 3: the params ride the ONE door request and
        // dispatch through the engine verb ([`Bot::register`]); the EIP-1167
        // verify (skipped for non-JSON (chain, factory) rows) is core-owned
        // behind it. The GIL is released across this py.detach — never hold
        // the GIL while parked on the BotState write.
        let registered = py
            .detach(|| {
                self.bot.register(PoolRegistration::AerodromeV2(Box::new(
                    RegisterAerodromeV2PoolParams {
                        address: addr,
                        token0: t0,
                        token1: t1,
                        factory: fac,
                        variant: variant_enum,
                        stable,
                        fee,
                        token0_decimals,
                        token1_decimals,
                        reserve0: r0,
                        reserve1: r1,
                        update_block,
                    },
                )))
            })
            .map_err(map_refusal)?;
        guarded_registration(registered)
    }

    /// Update a V3 pool's state from a Swap event.
    ///
    /// No-op if the pool is not registered.
    #[pyo3(signature = (address, sqrt_price_x96, liquidity, tick, block_number))]
    fn update_v3_pool(
        &self,
        py: Python<'_>,
        address: &str,
        sqrt_price_x96: &Bound<'_, PyAny>,
        liquidity: &Bound<'_, PyAny>,
        tick: i32,
        block_number: u64,
    ) -> PyResult<()> {
        let addr = parse_address(address)?;
        let spx = crate::conversion::alloy::extract_python_u256(sqrt_price_x96)?;
        let liq = crate::conversion::alloy::extract_python_u256(liquidity)?.to::<u128>();

        // The write guard is core-owned ([`Bot::update_v3_pool`],
        // LockSite::Core) under this py.detach (inversion class).
        py.detach(|| self.bot.update_pool(addr, spx, liq, tick, block_number));
        Ok(())
    }

    /// Get the number of deltas in the reorg journal for a V3 pool.
    ///
    /// `None` when this verb does not serve the id (unregistered, or not a
    /// V3/V4 pool) and `0` for a registered pool whose journal is EMPTY. The
    /// core read ([`Bot::v3_journal_len`]) is `Option<usize>` for exactly
    /// that reason, so the boundary carries the distinction to Python instead
    /// of collapsing both into one total count.
    fn v3_journal_len(&self, py: Python<'_>, pool_id: u64) -> Option<usize> {
        // GIL hygiene: the read guard is acquired inside the core method,
        // which runs under this py.detach (inversion class).
        py.detach(|| self.bot.v3_journal_len(pool_id))
    }

    /// Register a token.
    ///
    /// Args:
    ///     `address`: Token contract address (hex string).
    ///     `name`: Token name.
    ///     `symbol`: Token symbol.
    ///     `decimals`: Token decimals.
    ///     `chain_id`: Chain ID.
    #[pyo3(signature = (address, name, symbol, decimals, chain_id))]
    fn register_token(
        &self,
        py: Python<'_>,
        address: &str,
        name: &str,
        symbol: &str,
        decimals: u8,
        chain_id: u64,
    ) -> PyResult<PyErc20Token> {
        let addr = parse_erc20_token_address(address)?;
        let name = name.to_string();
        let symbol = symbol.to_string();
        // release the GIL across the BotState write-lock acquisition +
        // insert so the live pump (tokio) + the asyncio loop keep making GIL
        // progress while the main thread awaits `core.write()`. A registration
        // seam that does NOT release the GIL carries it into a parked
        // `core.write()` / `engine.lock()` — the startup stall: the asyncio
        // loop freezes for the whole park and the pump's GIL-requiring
        // notify/log path cannot progress. The lock + insertion live
        // inside the core method ([`Bot::register_token`]) under this
        // py.detach; the `PyErc20Token` handle is built afterward from the
        // parsed `addr`.
        py.detach(|| {
            self.bot
                .register_token(addr, name, symbol, decimals, chain_id);
        });
        Ok(PyErc20Token::new(self.bot.state_arc(), addr))
    }

    /// Get a thin `PyErc20Token` handle for the given address.
    ///
    /// Args:
    ///     `address`: Token contract address (hex string).
    ///
    /// Returns:
    ///     A `PyErc20Token` handle, or `None` if the address is not registered.
    fn get_token(&self, py: Python<'_>, address: &str) -> PyResult<Option<PyErc20Token>> {
        let addr = parse_erc20_token_address(address)?;
        // GIL hygiene: the has_token read runs under this py.detach via the core.
        if py.detach(|| self.bot.has_token(&addr)) {
            Ok(Some(PyErc20Token::new(self.bot.state_arc(), addr)))
        } else {
            Ok(None)
        }
    }

    /// Build + register an ERC-20 token, resolving metadata DB-first, then
    /// on-chain (the core twin of `Erc20Builder.build`).
    ///
    /// `builder::build_erc20_metadata` resolves `name`/`symbol`/`decimals`
    /// (DB row → on-chain batched read → alternate-prototype fallback, with a
    /// DB write-back), then this adapter registers the token into
    /// `BotState.tokens` (ADR-006) exactly like [`Self::register_token`], and
    /// returns a thin [`PyErc20Token`] handle. A token whose `decimals` read
    /// answered nothing is refused: a registered decimals is consumed as a
    /// measurement, so it has no display stand-in.
    ///
    /// Args:
    ///     `address`: token contract address (hex string).
    ///     `chain_id`: chain ID.
    ///     `block`: optional block to read on-chain at (None = head).
    #[pyo3(signature = (address, chain_id, block=None))]
    fn build_erc20_token(
        &self,
        py: Python<'_>,
        address: &str,
        chain_id: u64,
        block: Option<u64>,
    ) -> PyResult<PyErc20Token> {
        let addr = parse_erc20_token_address(address)?;
        // The metadata resolution and token registration are core-owned
        // ([`Bot::build_and_register_erc20_token`]); the GIL is released
        // across the whole scope.
        let _registered = py
            .detach(|| {
                self.bot
                    .build_and_register_erc20_token(chain_id, addr, block)
            })
            .map_err(|kind| map_build_refusal("build_erc20_token", kind))?;
        Ok(PyErc20Token::new(self.bot.state_arc(), addr))
    }

    /// The session chain's conceptual native token (ADR-097): one per chain,
    /// no protocol address of its own, metadata from the core chain-facts
    /// manifest (never a contract read and never operator config).
    ///
    /// Args:
    ///     `chain_id`: chain whose native asset to name.
    ///
    /// Returns:
    ///     A `NativeToken` handle for that chain.
    #[staticmethod]
    fn native_token(chain_id: u64) -> PyResult<PyNativeToken> {
        degenbot_core::chain_facts::native_facts(chain_id)
            .map_err(|refusal| pyo3::exceptions::PyValueError::new_err(refusal.to_string()))?;
        Ok(PyNativeToken::new(chain_id))
    }

    /// Fetch the balance of `owner` in `token` — an ERC-20 `balanceOf`, or
    /// the account's native balance for the conceptual `NativeToken`.
    ///
    /// The session account-cache read-through over the core's one
    /// choreography: resolve the typed block selector (a number pins; the
    /// canonical tags resolve at the seam that owns the RPC clock), answer
    /// from `BotState::accounts` when the stream holds the resolved block,
    /// otherwise run the stateless read and cache-fill.
    ///
    /// Args:
    ///     `token`: a `Erc20Token` or `NativeToken` handle.
    ///     `owner`: account address (hex string).
    ///     `block`: optional block number or canonical tag.
    ///
    /// Returns:
    ///     The balance as a Python int.
    #[pyo3(signature = (token, owner, block=None))]
    fn fetch_token_balance(
        &self,
        py: Python<'_>,
        token: &Bound<'_, PyAny>,
        owner: &str,
        block: Option<&Bound<'_, PyAny>>,
    ) -> PyResult<Py<PyAny>> {
        let identity = token_identity_of(token)?;
        let owner = parse_address(owner)?;
        let selector = crate::bot::py_bot_io::extract_block_selector(block)?;
        let value = py
            .detach(|| self.bot.token_balance(&identity, owner, selector))
            .map_err(|error| account_query_error(py, &identity, error))?;
        crate::conversion::alloy::u256_to_py(py, &value).map(pyo3::Bound::unbind)
    }

    /// Fetch the allowance of `owner` to `spender` in `token` (ERC-20 only:
    /// the native asset has no allowances). Same read-through as
    /// [`Self::fetch_token_balance`].
    ///
    /// Args:
    ///     `token`: a `Erc20Token` handle.
    ///     `owner`: owner account address (hex string).
    ///     `spender`: spender account address (hex string).
    ///     `block`: optional block number or canonical tag.
    ///
    /// Returns:
    ///     The allowance as a Python int.
    #[pyo3(signature = (token, owner, spender, block=None))]
    fn fetch_token_allowance(
        &self,
        py: Python<'_>,
        token: &Bound<'_, PyAny>,
        owner: &str,
        spender: &str,
        block: Option<&Bound<'_, PyAny>>,
    ) -> PyResult<Py<PyAny>> {
        let identity = token_identity_of(token)?;
        let owner = parse_address(owner)?;
        let spender = parse_address(spender)?;
        let selector = crate::bot::py_bot_io::extract_block_selector(block)?;
        let value = py
            .detach(|| {
                self.bot
                    .token_allowance(&identity, owner, spender, selector)
            })
            .map_err(|error| account_query_error(py, &identity, error))?;
        crate::conversion::alloy::u256_to_py(py, &value).map(pyo3::Bound::unbind)
    }

    /// Fetch `token`'s total supply (ERC-20 only). Same read-through as
    /// [`Self::fetch_token_balance`].
    ///
    /// Args:
    ///     `token`: a `Erc20Token` handle.
    ///     `block`: optional block number or canonical tag.
    ///
    /// Returns:
    ///     The total supply as a Python int.
    #[pyo3(signature = (token, block=None))]
    fn fetch_token_total_supply(
        &self,
        py: Python<'_>,
        token: &Bound<'_, PyAny>,
        block: Option<&Bound<'_, PyAny>>,
    ) -> PyResult<Py<PyAny>> {
        let identity = token_identity_of(token)?;
        let selector = crate::bot::py_bot_io::extract_block_selector(block)?;
        let value = py
            .detach(|| self.bot.token_total_supply(&identity, selector))
            .map_err(|error| account_query_error(py, &identity, error))?;
        crate::conversion::alloy::u256_to_py(py, &value).map(pyo3::Bound::unbind)
    }

    /// Build + register MANY ERC-20 tokens: the batch call shape over the
    /// core's one per-token construction
    /// ([`Bot::build_and_register_erc20_tokens`]).
    ///
    /// Args:
    ///     `addresses`: token contract addresses (hex strings), in order.
    ///     `chain_id`: chain ID.
    ///     `block`: optional block to read on-chain at (None = head).
    ///
    /// Returns:
    ///     One `(handle, error)` pair per input address, in input order:
    ///     `handle` is a `Erc20Token` for a built-and-registered token and
    ///     `None` for a refused one, `error` is that refusal's message. A
    ///     refused token does not abort the batch — the successfully built
    ///     tokens stay registered.
    #[pyo3(signature = (addresses, chain_id, block=None))]
    fn build_erc20_tokens(
        &self,
        py: Python<'_>,
        addresses: Vec<String>,
        chain_id: u64,
        block: Option<u64>,
    ) -> PyResult<Py<PyList>> {
        let parsed = addresses
            .into_iter()
            .map(|raw| parse_erc20_token_address(&raw))
            .collect::<PyResult<Vec<Address>>>()?;
        let results = py.detach(|| {
            self.bot
                .build_and_register_erc20_tokens(chain_id, &parsed, block)
        });
        let list = PyList::empty(py);
        for (address, result) in parsed.iter().zip(results) {
            match result {
                Ok(_) => {
                    let handle = PyErc20Token::new(self.bot.state_arc(), *address);
                    list.append((handle, py.None()))?;
                }
                Err(kind) => {
                    let message = build_refusal_text(py, kind);
                    list.append((py.None(), message))?;
                }
            }
        }
        Ok(list.unbind())
    }

    /// Encode a V2 swap call, returning `(to_address_hex, calldata_hex, value)`.
    ///
    /// Args:
    ///     `pool_id`: The pool ID returned by `register_v2_pool`.
    ///     `zero_for_one`: True for token0→token1, False for token1→token0.
    ///     `amount_out`: Output token amount (Python int).
    ///     `recipient`: Address to receive output tokens (hex string).
    ///
    /// Returns:
    ///     A tuple `(to_hex, calldata_hex, value)` or `None` if pool not found.
    #[pyo3(signature = (pool_id, zero_for_one, amount_out, recipient))]
    fn encode_swap(
        &self,
        py: Python<'_>,
        pool_id: u64,
        zero_for_one: bool,
        amount_out: &Bound<'_, PyAny>,
        recipient: &str,
    ) -> PyResult<Option<(String, String, u64)>> {
        let amount = crate::conversion::alloy::extract_python_u256(amount_out)?;
        let recip = parse_address(recipient)?;

        // GIL hygiene: the read guard is acquired inside the core method,
        // which runs under this py.detach (inversion class).
        py.detach(|| self.bot.encode_swap(pool_id, zero_for_one, amount, recip))
            .map_err(|e| pyo3::exceptions::PyValueError::new_err(format!("encode_swap: {e}")))
    }

    /// Get the number of deltas in the reorg journal for a V2 pool.
    ///
    /// `None` when this verb does not serve the id (unregistered, or not a V2
    /// pool) and `0` for a registered pool whose journal is EMPTY.
    fn v2_journal_len(&self, py: Python<'_>, pool_id: u64) -> Option<usize> {
        // GIL hygiene: the read guard is acquired inside the core method,
        // which runs under this py.detach (inversion class).
        py.detach(|| self.bot.v2_journal_len(pool_id))
    }
}

/// Extract checked tick-bitmap WORD positions from a Python iterable of word
/// ints — the `list`/`set`/`tuple` the call sites spell, a `range`, a
/// `frozenset`, a one-shot generator or other iterator, and a `dict` whose keys
/// are the words (`iter(dict)` yields the keys). That is the shape
/// `register_v3_pool`'s `known_bitmap_words` argument documents.
/// `None` (or `None` passed as the value) means "no words checked at
/// registration", which a missing declaration and an empty collection both
/// state.
///
/// The iterable is entered exactly ONCE and consumed to exhaustion: a one-shot
/// iterator restates nothing on a second pass, so a declaration read twice
/// would report the caller's checked words as never looked up.
///
/// A `str` and `bytes` ARE iterable and are EXCLUDED deliberately — `bytes` is
/// mathematically an `Iterable[int]`. Both are text and a byte string, never a
/// declaration of the words the caller looked up: iterating non-empty `bytes`
/// yields the bytes' integer VALUES, so reading it would seed the caller's
/// encoding as its checked words, and a `str` iterates to characters that are
/// refused one per entry. The exclusion is the argument's contract, so both are
/// refused by name, before any iteration.
fn extract_checked_bitmap_words(
    words: Option<&Bound<'_, PyAny>>,
    door: &str,
) -> PyResult<Vec<i32>> {
    let Some(words) = words.filter(|w| !w.is_none()) else {
        return Ok(Vec::new());
    };
    let type_name = |value: &Bound<'_, PyAny>| {
        value
            .get_type()
            .name()
            .map_or_else(|_| String::from("<unknown>"), |name| name.to_string())
    };
    let refused_words = |shape: &str| {
        pyo3::exceptions::PyTypeError::new_err(format!(
            "{door}: known_bitmap_words must be an iterable of word ints, got {shape}"
        ))
    };
    if words.is_instance_of::<pyo3::types::PyString>()
        || words.is_instance_of::<pyo3::types::PyBytes>()
    {
        // Refused by name, before iteration: a non-empty `bytes` would iterate
        // to its integer values and seed them as the caller's checked words.
        return Err(refused_words(&format!(
            "a {} (a str/bytes is text or a byte string, never a declaration of word ints)",
            type_name(words)
        )));
    }
    let iterable = words
        .try_iter()
        .map_err(|_| refused_words(&type_name(words)))?;
    iterable
        .map(|item| {
            let item = item?;
            item.extract::<i32>().map_err(|_| {
                pyo3::exceptions::PyTypeError::new_err(format!(
                    "{door}: known_bitmap_words entries must be ints, got {}",
                    type_name(&item)
                ))
            })
        })
        .collect()
}

/// Decode one stored Curve strategy byte into its typed axis.
///
/// The byte is the Python enum's `auto()` discriminant — a value the caller
/// received from the same declaration, never a guess. An unmapped byte names no
/// axis, so it is refused here, at the one boundary that receives bytes, rather
/// than carried into the core where a silent `Standard` fallback would price a
/// pool with axes it never declared.
fn curve_axis<T>(byte: u8, axis: &'static str, decode: fn(u8) -> Option<T>) -> PyResult<T> {
    decode(byte).ok_or_else(|| {
        pyo3::exceptions::PyValueError::new_err(format!("unknown Curve {axis} discriminant {byte}"))
    })
}

/// Whether `address` is one of the raw protocol spellings of native value.
fn is_native_sentinel(address: Address) -> bool {
    address.is_zero() || address == degenbot_pools::NATIVE_SENTINEL_ALL_ES
}

/// Parse one token-contract address for a GENERIC token entry point. A raw
/// native sentinel is refused loudly rather than resolved to the session's
/// native token: the sentinel is one protocol's wire spelling, and silently
/// accepting it is exactly the identity drift ADR-097 removes.
fn parse_erc20_token_address(s: &str) -> PyResult<Address> {
    let address = parse_address(s)?;
    if is_native_sentinel(address) {
        return Err(pyo3::exceptions::PyValueError::new_err(format!(
            "{s} is a protocol native-asset sentinel, not a token contract address; \
             name the native asset through NativeToken (Bot.get_native_token)"
        )));
    }
    Ok(address)
}

/// One batch-construction refusal's message text (the same rendering
/// [`map_build_refusal`] raises with, kept as text so one broken token is one
/// item in the batch result instead of an exception).
fn build_refusal_text(py: Python<'_>, kind: RefusalKind) -> String {
    let error = map_build_refusal("build_erc20_tokens", kind);
    error
        .value(py)
        .str()
        .ok()
        .and_then(|text| text.extract::<String>().ok())
        .unwrap_or_default()
}

/// A Python token companion handle (`Erc20Token` or `NativeToken`) -> the
/// session token identity: the union at the FFI boundary. The handles are the
/// public spelling — a raw sentinel address is never accepted here (ADR-097
/// D1).
fn token_identity_of(
    token: &Bound<'_, PyAny>,
) -> PyResult<degenbot_substrate::session_registry::TokenIdentity> {
    use degenbot_substrate::session_registry::TokenIdentity;
    if let Ok(handle) = token.extract::<PyRef<'_, PyErc20Token>>() {
        return Ok(handle.token_identity());
    }
    if token.extract::<PyRef<'_, PyNativeToken>>().is_ok() {
        return Ok(TokenIdentity::native());
    }
    Err(pyo3::exceptions::PyTypeError::new_err(
        "token must be an Erc20Token or NativeToken handle",
    ))
}

/// Map one typed account-query failure to Python: the transport's revert arm
/// keeps its per-token classification, the no-io and native-query refusals are
/// their own loud errors, and everything else surfaces verbatim.
fn account_query_error(
    py: Python<'_>,
    identity: &degenbot_substrate::session_registry::TokenIdentity,
    error: degenbot_bot::bot_core::AccountQueryError,
) -> PyErr {
    use degenbot_bot::bot_core::AccountQueryError;
    match error {
        AccountQueryError::MissingConstructionIo => pyo3::exceptions::PyRuntimeError::new_err(
            format!("account query on {identity}: no construction io is attached to this session"),
        ),
        AccountQueryError::Read(read) => {
            crate::bot::py_bot_io::account_read_error(py, &identity.to_string(), read)
        }
        AccountQueryError::NoNativeQuery { query } => pyo3::exceptions::PyValueError::new_err(
            format!("the native asset has no {query} query ({identity})"),
        ),
    }
}

/// Parse one address string, raising the historical `ValueError`. The
/// `Invalid address '<input>': <source>` vocabulary is core-owned
/// ([`degenbot_bot::bot_core::parse_address_str`]); this adapter only
/// crosses the error into Python.
fn parse_address(s: &str) -> PyResult<Address> {
    degenbot_bot::bot_core::parse_address_str(s).map_err(|kind| {
        pyo3::exceptions::PyValueError::new_err(kind.detail().unwrap_or_default().to_string())
    })
}

/// Serialize the core-normalized rows
/// ([`degenbot_bot::bot_core::tick_rows`] owns the `TickInfo`
/// narrowing half) to the tick-data wire shape via [`TickData::to_py`], so the
/// builder can pass the returned dict straight back into
/// `register_*_pool(tick_data=..., ...)` without reshaping.
fn build_tick_rows_py<'py>(
    py: Python<'py>,
    rows: &[(i32, u128, i128, u64)],
) -> PyResult<Bound<'py, PyDict>> {
    TickData::to_py(py, rows.iter().copied())
}

/// Parse a Python list of address strings into `Vec<Address>`. The per-item
/// extract error (and its precedence over parse errors) stays here; the
/// string→address parse with the historical `Invalid address` message
/// vocabulary is core-owned
/// ([`degenbot_bot::bot_core::parse_address_str`]).
fn parse_address_list(list: &Bound<'_, PyList>) -> PyResult<Vec<Address>> {
    list.iter()
        .map(|item| {
            let s: String = item.extract().map_err(|e| {
                pyo3::exceptions::PyValueError::new_err(format!("token address must be a str: {e}"))
            })?;
            degenbot_bot::bot_core::parse_address_str(&s).map_err(|kind| {
                pyo3::exceptions::PyValueError::new_err(
                    kind.detail().unwrap_or_default().to_string(),
                )
            })
        })
        .collect()
}

/// Extract a Python list of ints (or int-like) into `Vec<U256>`.
pub(crate) fn extract_u256_list(
    list: &Bound<'_, PyList>,
) -> PyResult<Vec<alloy::primitives::U256>> {
    list.iter()
        .map(|item| crate::conversion::alloy::extract_python_u256(&item))
        .collect()
}

#[cfg(test)]
mod tests {
    #![expect(clippy::unwrap_used, clippy::expect_used, clippy::print_stderr)]
    use super::*;

    /// The registry's family vocabulary binds onto the request vocabulary
    /// utterly: every `RegisteredPoolFamily` names its request spelling at
    /// compile time (an added family is a compile error, never a silent
    /// `None`), so the family-parity guard's `None` means only "not a
    /// registry family" — the documented known-vs-known skip (ADR-085 D2/D4).
    #[test]
    fn every_registry_family_states_its_request_spelling() {
        let bound = RegisteredPoolFamily::ALL.map(|family| (family, request_spelling(family)));
        assert_eq!(
            bound,
            [
                (RegisteredPoolFamily::V2, "constant_product"),
                (RegisteredPoolFamily::V3, "concentrated_liquidity"),
                (RegisteredPoolFamily::V4, "managed_v4"),
                (RegisteredPoolFamily::AerodromeV2, "constant_product"),
                (RegisteredPoolFamily::BalancerWeighted, "weighted"),
                (RegisteredPoolFamily::BalancerStable, "stableswap"),
                (RegisteredPoolFamily::Curve, "stableswap"),
            ],
        );

        // The tag side is the same binding: every registry tag resolves, and a
        // string outside the tag vocabulary stays unclassified.
        for family in RegisteredPoolFamily::ALL {
            assert_eq!(
                python_family_spelling(family.tag()),
                Some(request_spelling(family)),
                "tag {:?}",
                family.tag()
            );
        }
        for raw in ["", "V2", "aerodrome_v2", "uniswap-v3"] {
            assert_eq!(python_family_spelling(raw), None, "{raw:?}");
        }
    }

    /// Registry-of-record contract: `construct_pool` answers an
    /// address that is already registered in `BotState` (the registry of
    /// record) WITHOUT replaying the RPC choreography — proven by giving it
    /// NO `ConstructionIo` at all. The registry-of-record pre-check answers
    /// identity straight off the registered entry before the io fetch would
    /// refuse with "no `ConstructionIo` attached".
    #[test]
    fn construct_pool_answers_registered_address_from_the_registry_of_record() {
        pyo3::Python::attach(|py| {
            let bot = PyBot::new(1);
            let addr = "0xaAaAaAaaAaAaAaaAaAAAAAAAAaaaAaAaAaaAaaAa";
            let t0 = "0x1111111111111111111111111111111111111111";
            let t1 = "0x2222222222222222222222222222222222222222";
            let factory = "0x3333333333333333333333333333333333333333";
            let r0 = pyo3::types::PyInt::new(py, 1000i64);
            let r1 = pyo3::types::PyInt::new(py, 2000i64);
            let (pool_id, standing) = bot
                .register_v2_pool(
                    py,
                    addr,
                    t0,
                    t1,
                    r0.as_any(),
                    r1.as_any(),
                    997,
                    1000,
                    997,
                    1000,
                    factory,
                    5,
                    "uniswap-v2",
                    false,
                )
                .expect("test setup: V2 registration");
            assert_eq!(
                standing, "assumed",
                "an ad-hoc factory has no shipped row, so mainnet ADMITS the \
                 declaration as an assumed identity"
            );

            // No ConstructionIo attached — the registry-of-record pre-check
            // must answer before the io fetch.
            let outcome = bot
                .construct_pool(
                    py,
                    &PyPoolConstructionRequest::v2(addr, None, Some(5), true, None),
                )
                .expect("registered address answers from the registry of record");
            assert_eq!(outcome.pool_id, pool_id);
            assert_eq!(outcome.token0.to_lowercase(), t0);
            assert_eq!(outcome.token1.to_lowercase(), t1);
            assert_eq!(outcome.variant, "uniswap-v2");
            assert_eq!(
                outcome.standing,
                Some("assumed"),
                "the registry-GET half answers the standing the registration established"
            );

            // And the single-flight twin: the peer path (claim window
            // closed) re-answers through the same pre-check.
            let outcome2 = bot
                .construct_pool(
                    py,
                    &PyPoolConstructionRequest::v2(addr, None, None, true, None),
                )
                .expect("second build answers from the registry of record");
            assert_eq!(
                outcome2.pool_id, pool_id,
                "same registered pool id — no duplicate build"
            );
        });
    }

    /// An UNREGISTERED address without an attached `ConstructionIo`
    /// still raises `RuntimeError` (the pre-check only answers
    /// registry hits; a fresh build still requires the choreography io).
    #[test]
    fn construct_pool_unregistered_address_requires_construction_io() {
        pyo3::Python::attach(|py| {
            let bot = PyBot::new(1);
            let err = bot
                .construct_pool(
                    py,
                    &PyPoolConstructionRequest::v2(
                        "0xbBbBbBbbBbbbBbbBbbBBbbbBbBbbBBBbbBBBbbbb",
                        None,
                        None,
                        true,
                        None,
                    ),
                )
                .err()
                .expect("no ConstructionIo attached");
            assert!(
                err.to_string().contains("no ConstructionIo attached"),
                "legacy io requirement preserved for fresh builds: {err}"
            );
        });
    }

    /// The identity-parity fixture: a registered V2 pool plus its handle, the
    /// pair the echo is cross-checked against.
    fn registered_v2_handle(py: pyo3::Python<'_>) -> (PyBot, PyLiquidityPool) {
        let bot = PyBot::new(1);
        let (pool_id, standing) = bot
            .register_v2_pool(
                py,
                V2_ADDRESS,
                V2_TOKEN0,
                V2_TOKEN1,
                pyo3::types::PyInt::new(py, 1000i64).as_any(),
                pyo3::types::PyInt::new(py, 2000i64).as_any(),
                997,
                1000,
                997,
                1000,
                V2_SHIPPED_FACTORY,
                5,
                "uniswap-v2",
                false,
            )
            .expect("test setup: V2 registration");
        assert_eq!(
            standing, "verified",
            "the shipped mainnet factory reproduced the measured pair"
        );
        let pool = bot.get_pool(py, pool_id).expect("registered handle");
        (bot, pool)
    }

    /// The real Uniswap V2 mainnet factory: a shipped deployment row, so the
    /// identity guard can recompute the pool address from a measured pair
    /// instead of refusing an unverifiable identity.
    const V2_SHIPPED_FACTORY: &str = "0x5C69bEe701ef814a2B6a3EDD4B1652CB9cc5aA6f";
    /// The CREATE2 address of (`V2_TOKEN0`, `V2_TOKEN1`) under the shipped mainnet
    /// factory, so the identity guard recomputes it instead of refusing an
    /// unverifiable pair. cast create2: salt = keccak(token0 ++ token1).
    const V2_ADDRESS: &str = "0x312608AC68CBf0b34F26ED9f3B24f9a2EbE0a7aD";
    const V2_TOKEN0: &str = "0x1111111111111111111111111111111111111111";
    const V2_TOKEN1: &str = "0x2222222222222222222222222222222222222222";

    /// A minimal in-spec Curve registration: a family whose identity is NOT an
    /// address derivation, so no guard runs and the core answers no standing.
    fn curve_registration(address: Address) -> PoolRegistration {
        PoolRegistration::Curve(Box::new(RegisterCurvePoolParams {
            address,
            tokens: vec![Address::from([0x01u8; 20]), Address::from([0x02u8; 20])],
            a_coefficient: 200,
            a_precision: 100,
            fee: 4_000_000,
            admin_fee: 0,
            rate_multipliers: vec![alloy::primitives::U256::from(1u8); 2],
            balances: vec![alloy::primitives::U256::from(1_000u64); 2],
            update_block: 5,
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
            use_lending: Vec::new(),
            precision_multipliers: Vec::new(),
            tokens_underlying: None,
            metapool_rate_style: MetapoolRateStyle::Standard,
            metapool_underlying_style: MetapoolUnderlyingStyle::Standard,
            data_provider: None,
        }))
    }

    /// `guarded_registration` never FABRICATES a standing: a guarded verb is
    /// bound to the three address-derived families, so a core answer carrying
    /// none is wire drift and raises instead of pairing a pool id with a
    /// standing nobody established.
    #[test]
    fn guarded_registration_raises_when_the_core_answers_no_standing() {
        let bot = Bot::new(1);
        let registered = bot
            .register(curve_registration(Address::from([0x71u8; 20])))
            .expect("a Curve registration runs no address guard, so nothing refuses it");
        assert_eq!(
            registered.standing(),
            None,
            "a family whose identity is not address-derived answers no standing"
        );
        let pool_id = registered.pool_id();
        let err = guarded_registration(registered)
            .expect_err("a guarded verb cannot name a standing the core did not mint");
        // A caller classifies this wire drift by exception CLASS (the doc
        // comment's contract), so the message alone would let another class
        // satisfy the pin.
        pyo3::Python::attach(|py| {
            assert!(
                err.is_instance_of::<pyo3::exceptions::PyRuntimeError>(py),
                "the refusal must be the documented RuntimeError: {err}"
            );
        });
        let rendered = err.to_string();
        assert!(
            rendered.contains(&pool_id.to_string()),
            "the refusal names the pool: {rendered}"
        );
        assert!(
            rendered.contains("no address identity standing"),
            "the refusal names what is missing: {rendered}"
        );
    }

    /// The pool handle answers the standing its registration established - the
    /// operator-facing read for a pool that was BUILT, not registered by hand.
    #[test]
    fn the_pool_handle_answers_the_standing_its_registration_established() {
        pyo3::Python::attach(|py| {
            let (_bot, pool) = registered_v2_handle(py);
            assert_eq!(
                pool.standing(py)
                    .expect("a registered pool answers its standing"),
                Some("verified"),
                "the shipped mainnet row reproduced the registered declaration"
            );
        });
    }

    /// The stableswap family's default arm is ONE protocol's math, so a variant
    /// spelling this seam cannot classify refuses at the boundary instead of
    /// silently building the Curve request — the same rule the driver's
    /// `_refuse_variant` states at the request vocabulary.
    #[test]
    fn stableswap_translate_refuses_an_unclassified_variant() {
        let addr = Address::from([0xaa; 20]);
        for spelling in ["mycustom", VARIANT_BALANCER_WEIGHTED] {
            let request = PyPoolConstructionRequest::make(
                V2_ADDRESS,
                "stableswap",
                Some(spelling),
                None,
                true,
                None,
                None,
                None,
                None,
            );
            let err = PyBot::translate_construction_request(
                &request,
                RequestFamily::Stableswap,
                addr,
                None,
            )
            .expect_err("an unclassified stableswap variant must refuse the Curve arm");
            let msg = err.to_string();
            assert!(msg.contains("stableswap"), "family named: {msg}");
            assert!(msg.contains(spelling), "spelling named: {msg}");
        }
    }

    /// An echo shaped by hand, so a case can contradict the handle the seam
    /// would otherwise answer.
    fn parity_echo(token0: &str, token1: &str, variant: &str) -> ConstructionEcho {
        ConstructionEcho {
            pool_id: 0,
            token0: String::from(token0),
            token1: String::from(token1),
            tokens: Vec::new(),
            variant: String::from(variant),
            standing: None,
        }
    }

    /// ADR-085 D4: an echo that agrees with the handle answers nothing. The
    /// echo's lowercase spelling against the handle's checksummed one is the
    /// case-fold comparison the driver used — a casing difference is not a
    /// divergence.
    #[test]
    fn identity_parity_accepts_a_matching_handle() {
        pyo3::Python::attach(|py| {
            let (_bot, pool) = registered_v2_handle(py);
            let echo = parity_echo(V2_TOKEN0, V2_TOKEN1, "uniswap-v2");
            let request = PyPoolConstructionRequest::v2(V2_ADDRESS, None, None, true, None);
            PyBot::assert_identity_parity(py, &request, &echo, &pool)
                .expect("matching identity is not a divergence");
        });
    }

    /// A token pair the handle contradicts is the seam's own bug: loud, naming
    /// the address and both sides.
    #[test]
    fn identity_parity_raises_on_a_token_divergence() {
        pyo3::Python::attach(|py| {
            let (_bot, pool) = registered_v2_handle(py);
            let echo = parity_echo(
                "0x4444444444444444444444444444444444444444",
                V2_TOKEN1,
                "uniswap-v2",
            );
            let request = PyPoolConstructionRequest::v2(V2_ADDRESS, None, None, true, None);
            let err = PyBot::assert_identity_parity(py, &request, &echo, &pool)
                .expect_err("echoed token0 contradicts the handle");
            let msg = err.to_string();
            assert!(
                msg.contains("core identity diverged from handle"),
                "divergence is named: {msg}"
            );
            assert!(msg.contains(V2_ADDRESS), "address named: {msg}");
            assert!(
                msg.contains("0x4444444444444444444444444444444444444444"),
                "echo side named: {msg}"
            );
            assert!(msg.contains(V2_TOKEN0), "handle side named: {msg}");
        });
    }

    /// Two KNOWN variants contradicting each other mean the resolver's identity
    /// and the core's registration disagree.
    #[test]
    fn identity_parity_raises_on_a_known_variant_divergence() {
        pyo3::Python::attach(|py| {
            let (_bot, pool) = registered_v2_handle(py);
            let echo = parity_echo("", "", VARIANT_BALANCER_STABLE);
            let request = PyPoolConstructionRequest::make(
                V2_ADDRESS,
                "constant_product",
                Some(VARIANT_BALANCER_WEIGHTED),
                None,
                true,
                None,
                None,
                None,
                None,
            );
            let err = PyBot::assert_identity_parity(py, &request, &echo, &pool)
                .expect_err("two known variants cannot disagree");
            let msg = err.to_string();
            assert!(
                msg.contains("core identity diverged from the resolver"),
                "divergence is named: {msg}"
            );
            assert!(msg.contains("balancer_weighted"), "resolver side: {msg}");
            assert!(msg.contains("balancer_stable"), "echo side: {msg}");
        });
    }

    /// The verdict's family answers what the registry recorded (ADR-085 D2): a
    /// request naming a different family is the seam's own bug — loud, naming
    /// both spellings. Here a concentrated-liquidity request lands on a
    /// V2-registered handle.
    #[test]
    fn identity_parity_raises_on_a_family_divergence() {
        pyo3::Python::attach(|py| {
            let (_bot, pool) = registered_v2_handle(py);
            let echo = parity_echo(V2_TOKEN0, V2_TOKEN1, "uniswap-v2");
            let request = PyPoolConstructionRequest::make(
                V2_ADDRESS,
                "concentrated_liquidity",
                None,
                None,
                true,
                None,
                None,
                None,
                None,
            );
            let err = PyBot::assert_identity_parity(py, &request, &echo, &pool)
                .expect_err("the request family contradicts the registered family");
            let msg = err.to_string();
            assert!(
                msg.contains("registered family diverged"),
                "divergence is named: {msg}"
            );
            assert!(
                msg.contains("concentrated_liquidity"),
                "request side: {msg}"
            );
            assert!(msg.contains("constant_product"), "registered side: {msg}");
        });
    }

    /// The multi-token families echo no pair, so the handle's own pair — present
    /// on this fixture — is never cross-checked.
    #[test]
    fn identity_parity_skips_the_token_guard_without_a_pair_echo() {
        pyo3::Python::attach(|py| {
            let (_bot, pool) = registered_v2_handle(py);
            let echo = parity_echo("", "", "uniswap-v2");
            let request = PyPoolConstructionRequest::v2(V2_ADDRESS, None, None, true, None);
            PyBot::assert_identity_parity(py, &request, &echo, &pool)
                .expect("no echoed pair means no token cross-check");
        });
    }

    /// A spelling outside the known vocabulary is the registry census's
    /// business: the guard never contradicts it (the echo here is the
    /// deployment table's `uniswap-v2`, which the Python taxonomy does not
    /// classify).
    #[test]
    fn identity_parity_skips_unclassified_variant_spellings() {
        pyo3::Python::attach(|py| {
            let (_bot, pool) = registered_v2_handle(py);
            let echo = parity_echo("", "", "uniswap-v2");
            let request = PyPoolConstructionRequest::v2(V2_ADDRESS, None, None, true, None);
            PyBot::assert_identity_parity(py, &request, &echo, &pool)
                .expect("an unclassified echo skips the variant guard");
        });
    }

    /// Lowercase hex encode (no `0x` prefix) — for `OfflineProvider` call keys.
    fn hex_encode(bytes: &[u8]) -> String {
        const HEX_CHARS: &[u8; 16] = b"0123456789abcdef";
        let mut s = String::with_capacity(bytes.len() * 2);
        for &b in bytes {
            s.push(HEX_CHARS[(b >> 4) as usize] as char);
            s.push(HEX_CHARS[(b & 0x0f) as usize] as char);
        }
        s
    }

    /// 32-byte big-endian `uint256` word (hex, no `0x`).
    fn word_u256(v: &alloy::primitives::U256) -> String {
        let mut buf = [0u8; 32];
        v.to_be_bytes::<32>()
            .iter()
            .enumerate()
            .for_each(|(i, &b)| {
                buf[i] = b;
            });
        hex_encode(&buf)
    }

    /// 32-byte right-aligned `uint128` word (hex).
    fn word_u128(v: u128) -> String {
        let mut buf = [0u8; 32];
        buf[16..].copy_from_slice(&v.to_be_bytes());
        hex_encode(&buf)
    }

    /// 32-byte sign-extended `int128` word (hex).
    fn word_i128(v: i128) -> String {
        let mut buf = [0u8; 32];
        let be = v.to_be_bytes();
        if v < 0 {
            buf[..16].fill(0xff);
        }
        buf[16..].copy_from_slice(&be);
        hex_encode(&buf)
    }

    /// Build an `io`-bound offline V3 chain transport: `tickBitmap(0)` answers
    /// `bitmap`, and each set bit's `ticks(tick)` call answers the matching
    /// `rows` entry. Lets a shell test drive the chain-truth intake gate.
    fn offline_v3_tick_word_io<'py>(
        py: pyo3::Python<'py>,
        pool: alloy::primitives::Address,
        bitmap: alloy::primitives::U256,
        rows: &[(i32, u128, i128)],
    ) -> pyo3::Bound<'py, crate::bot::py_bot_io::PyBotIo> {
        use alloy::sol_types::SolCall;
        use degenbot_rpc::offline::OfflineProvider;
        use serde_json::json;
        use std::sync::Arc;

        let addr_lower = pool.to_checksum(None).to_lowercase();
        let mut calls: std::collections::HashMap<String, Option<String>> =
            std::collections::HashMap::new();
        let bitmap_calldata =
            degenbot_rpc::abi::IUniswapV3Pool::tickBitmapCall { wordPosition: 0 }.abi_encode();
        calls.insert(
            format!("{}:0x{}", addr_lower, hex_encode(&bitmap_calldata)),
            Some(word_u256(&bitmap)),
        );
        for &(tick, gross, net) in rows {
            let td_calldata = degenbot_rpc::abi::IUniswapV3Pool::ticksCall {
                tick: tick.try_into().expect("fixture tick within int24"),
            }
            .abi_encode();
            let mut response = String::new();
            response.push_str(&word_u128(gross));
            response.push_str(&word_i128(net));
            calls.insert(
                format!("{}:0x{}", addr_lower, hex_encode(&td_calldata)),
                Some(response),
            );
        }

        // The recorded block must be the block the intake gate calls at
        // (`assemble_*`'s `block` arg = 0 in these tests).
        let json_str = json!({
            "chain_id": 1u64,
            "block_number": 0u64,
            "timestamp": 0u64,
            "calls": calls,
            "code": {},
        })
        .to_string();
        let alloy = OfflineProvider::from_json_str(&json_str)
            .expect("valid offline JSON")
            .as_alloy_provider();
        let pyalloy = pyo3::Bound::new(
            py,
            crate::rpc::provider::PyAlloyProvider {
                provider: Arc::new(alloy),
                max_blocks_per_request: 5000,
            },
        )
        .expect("PyAlloyProvider construction");
        let provider_any: pyo3::Py<pyo3::PyAny> = pyalloy.into_any().unbind();
        let io_struct = crate::bot::py_bot_io::PyBotIo::new(py, provider_any, None)
            .expect("an offline provider backs the construction seam");
        pyo3::Bound::new(py, io_struct).expect("wrap PyBotIo as Bound")
    }

    /// The parity fixture DB (shared with `degenbot-bot`'s
    /// `load_snapshot_from_db_populates_store_and_seed_block` test).
    fn parity_fixture() -> Option<std::path::PathBuf> {
        let source = std::path::PathBuf::from(env!("CARGO_MANIFEST_DIR"))
            .join("../../foundation/degenbot-db/tests/fixtures/parity.db");
        if !source.exists() {
            return None;
        }
        // A held read takes the database's shared maintenance participation,
        // which creates a lock file beside the file, so the frozen fixture is
        // copied rather than opened.
        let copy = std::env::temp_dir().join(format!(
            "degenbot-python-held-read-seed-{}.db",
            std::process::id()
        ));
        std::fs::copy(&source, &copy).expect("copy the parity fixture");
        Some(copy)
    }

    /// A fresh `PyBot` has `db_handle() == None` (cold-start path — no
    /// `load_snapshot_from_db` call yet).
    #[test]
    fn cold_start_pybot_has_no_db_handle() {
        let py_bot = PyBot::new(1);
        assert!(
            py_bot.db_handle().is_none(),
            "a fresh PyBot must not hold a DegenbotDb handle (cold-start)"
        );
    }

    /// `assemble_v3_tick_map` on a fresh `PyBot` (cold-start, no DB loaded, empty
    /// store) returns `Ok(None)` — the miss path.
    #[test]
    fn assemble_v3_tick_map_cold_start_returns_none() {
        pyo3::Python::attach(|py| {
            let py_bot = PyBot::new(1);
            let result = py_bot
                .assemble_v3_tick_map(
                    py,
                    "0xaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa",
                    0,
                    10,
                    0,
                    None,
                )
                .expect("cold-start assemble should not error");
            assert!(result.is_none(), "cold-start (no store, no Db) → miss");
        });
    }

    /// `assemble_v4_tick_map` cold-start miss — V4 twin of the V3 cold-start test.
    #[test]
    fn assemble_v4_tick_map_cold_start_returns_none() {
        pyo3::Python::attach(|py| {
            let py_bot = PyBot::new(1);
            // 32-byte V4 pool id as 0x-hex (64 hex chars + 0x prefix).
            let pool_id_py = ("0x".to_string() + &"cc".repeat(32))
                .into_pyobject(py)
                .expect("str into pyobject")
                .into_any();
            let result = py_bot
                .assemble_v4_tick_map(
                    py,
                    "0xbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbb",
                    &pool_id_py,
                    "0x7fffffffffffffffffffffffffffffffffffffff", // StateView address (dummy)
                    0,
                    10,
                    0,
                    None,
                )
                .expect("cold-start assemble should not error");
            assert!(result.is_none(), "cold-start (no store, no Db) → miss");
        });
    }

    /// Chain-arm end-to-end — a cold-start `PyBot` (empty Store, no Db)
    /// with an `io=Some(PyBotIo)` backed by an `OfflineProvider`-recorded alloy
    /// provider routes through the Chain arm + returns `Some((ticks, "sparse"))`
    /// with the recorded tick liquidity. Verifies wiring: `io=Some` → Chain arm
    /// fires → `AlloyTickWordSource` choreography runs pure-Rust under
    /// `py.detach`.
    #[test]
    fn assemble_v3_tick_map_chain_arm_fires_with_offline_io() {
        use alloy::primitives::U256;
        use alloy::sol_types::SolCall;
        use degenbot_rpc::offline::OfflineProvider;
        use serde_json::json;
        use std::sync::Arc;

        pyo3::Python::attach(|py| {
            // 1. Build an `OfflineProvider` recording the V3 tick-bitmap +
            //    tick-data responses for a known word + 2 active ticks.
            //    tick=10, tick_spacing=1 → word=0, bit_pos=10.
            //    Set bits 10 + 20 → bitmap = (1<<10) | (1<<20).
            let pool_addr = alloy::primitives::Address::from([0xaa; 20]);
            let bitmap = U256::from(1u128 << 10) | U256::from(1u128 << 20);
            let addr_lower = pool_addr.to_checksum(None).to_lowercase();

            let mut calls: std::collections::HashMap<String, Option<String>> =
                std::collections::HashMap::new();

            // tickBitmap(int16) → uint256
            let bitmap_calldata =
                degenbot_rpc::abi::IUniswapV3Pool::tickBitmapCall { wordPosition: 0 }.abi_encode();
            calls.insert(
                format!("{}:0x{}", addr_lower, hex_encode(&bitmap_calldata)),
                Some(word_u256(&bitmap)),
            );
            // ticks(int24) → (uint128 gross, int128 net)
            for &(tick, gross, net) in &[(10_i32, 1_000u128, -500i128), (20, 2_000, 750)] {
                let td_calldata = degenbot_rpc::abi::IUniswapV3Pool::ticksCall {
                    tick: tick.try_into().expect("fixture tick within int24"),
                }
                .abi_encode();
                let mut response = String::new();
                response.push_str(&word_u128(gross));
                response.push_str(&word_i128(net));
                calls.insert(
                    format!("{}:0x{}", addr_lower, hex_encode(&td_calldata)),
                    Some(response),
                );
            }

            let json_str = json!({
                "chain_id": 1u64,
                "block_number": 100u64,
                "timestamp": 0u64,
                "calls": calls,
                "code": {},
            })
            .to_string();
            let alloy = OfflineProvider::from_json_str(&json_str)
                .expect("valid offline JSON")
                .as_alloy_provider();

            // 2. Wrap the alloy provider in a `PyAlloyProvider` + `PyBotIo`.
            let pyalloy = pyo3::Bound::new(
                py,
                crate::rpc::provider::PyAlloyProvider {
                    provider: Arc::new(alloy),
                    max_blocks_per_request: 5000,
                },
            )
            .expect("PyAlloyProvider construction");
            let provider_any: pyo3::Py<pyo3::PyAny> = pyalloy.into_any().unbind();
            let io_struct = crate::bot::py_bot_io::PyBotIo::new(py, provider_any, None)
                .expect("an offline provider backs the construction seam");
            let io_bound = pyo3::Bound::new(py, io_struct).expect("wrap PyBotIo as Bound");

            // 3. Cold-start PyBot + assemble_v3_tick_map with `io=Some`.
            let py_bot = PyBot::new(1);
            let assembled = py_bot
                .assemble_v3_tick_map(py, &pool_addr.to_checksum(None), 10, 1, 100, Some(io_bound))
                .expect("Chain arm must not error")
                .expect("Chain hit → Some((ticks, sparse))");
            let (ticks, coverage) = assembled;
            assert_eq!(coverage, "sparse", "Chain-arm hit → Sparse coverage");
            assert_eq!(ticks.len(), 2, "both active ticks seeded");

            let tick_10 = ticks
                .get_item(10)
                .expect("get_item Ref")
                .expect("tick 10 present");
            let (gross10_val, _net10, _block10): (u128, i128, u64) =
                tick_10.extract().expect("tick 10 as (u128,i128,u64)");
            assert_eq!(gross10_val, 1_000);

            let tick_20 = ticks
                .get_item(20)
                .expect("get_item Ref")
                .expect("tick 20 present");
            let (gross20_val, _net20, _block20): (u128, i128, u64) =
                tick_20.extract().expect("tick 20 as (u128,i128,u64)");
            assert_eq!(gross20_val, 2_000);
        });
    }

    /// snapshot via `load_snapshot_from_db`, then `assemble_v3_tick_map(addr)`
    /// must return the seeded ticks with coverage `"tracked"`.
    #[test]
    fn assemble_v3_tick_map_returns_tracked_after_snapshot_load() {
        use alloy::primitives::{address, aliases::U128, Address, U256};
        use degenbot_db::discovery::V3PoolRowInput;
        use degenbot_db::ApplyLiquidityAtTick;
        use hashbrown::HashMap;

        // Create a temp-file path for the test DB (unique via PID + counter).
        let temp_path = std::env::temp_dir().join(format!(
            "degenbot_assemble_test_{}_{:x}.db",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap()
                .as_nanos(),
        ));
        // (Scope-guarded cleanup below; assert at end.)

        // 1. Open writable, seed exchange + V3 pool + init-map + liquidity-pos.
        {
            let (db, _state) = degenbot_db::fixture::FixtureDb::open_for_writes(&temp_path)
                .expect("open_for_writes on temp");
            let factory = address!("0x1F98431c8aD98523631AE4a59f267346ea31F984");
            db.upsert_exchange(1, "uniswap_v3", factory, None).unwrap();
            let pool_address = Address::from([0xaa; 20]);
            db.upsert_v3_pools(
                1,
                "uniswap_v3",
                1,
                1_000_000,
                &[V3PoolRowInput {
                    address: pool_address,
                    token0_address: Address::from([0x11; 20]),
                    token1_address: Address::from([0x22; 20]),
                    fee: 0,
                    tick_spacing: 10,
                }],
            )
            .unwrap();
            let pool_id: i64 = db
                .lock()
                .query_row(
                    "SELECT id FROM pools WHERE address = ?1 LIMIT 1",
                    [&pool_address.to_checksum(None)],
                    |r| r.get(0),
                )
                .unwrap();
            let mut tick_data: HashMap<i32, ApplyLiquidityAtTick> = HashMap::new();
            tick_data.insert(
                10,
                ApplyLiquidityAtTick {
                    liquidity_gross: U128::from(1_000_000u64),
                    liquidity_net: 500i128,
                    block: 0,
                },
            );
            db.upsert_v3_liquidity_positions(pool_id, &tick_data)
                .unwrap();
            let exchange_id: i64 = db
                .lock()
                .query_row(
                    "SELECT id FROM exchanges WHERE name = 'uniswap_v3' LIMIT 1",
                    [],
                    |r| r.get(0),
                )
                .unwrap();
            let hash = format!("0x{}", "11".repeat(32));
            db.lock()
                .execute_batch(&format!(
                    "INSERT INTO pool_sync_cursors \
                     (subject_kind, subject_id, exchange_id, state, snapshot_block, snapshot_hash, \
                      synced_through_block, synced_through_hash) \
                     VALUES ('pool', {pool_id}, {exchange_id}, 'ready', 100, '{hash}', 100, '{hash}')"
                ))
                .unwrap();
        }
        // The writable connection is dropped here; the file persists.

        // 2. Construct PyBot + load the snapshot from the temp file.
        pyo3::Python::attach(|py| {
            let py_bot = PyBot::new(1);
            py_bot
                .load_snapshot_from_db(py, &temp_path.to_string_lossy(), 1)
                .expect("snapshot load must succeed against the seeded temp DB");

            // 3. assemble against the seeded pool — expect a hit. The Db arm's
            //    non-empty Tracked map reconciles against CHAIN truth (word 0
            //    bit 1 = the seeded row at tick 10), so an `io` is required;
            //    without one the intake gate refuses (never a silent pass).
            let io_bound = offline_v3_tick_word_io(
                py,
                Address::from([0xaa; 20]),
                U256::from(1u64) << 1,
                &[(10, 1_000_000, 500)],
            );
            let (ticks, coverage) = py_bot
                .assemble_v3_tick_map(
                    py,
                    "0xaAaAaAaaAaAaAaaAaAAAAAAAAaaaAaAaAaaAaaAa",
                    0,
                    10,
                    0,
                    Some(io_bound),
                )
                .expect("assemble hit must not error")
                .expect("store hit against the seeded V3 pool must return Some");
            assert_eq!(coverage, "tracked");
            assert_eq!(ticks.len(), 1, "one tick seeded at index 10");
            let val = ticks
                .get_item(10)
                .expect("get_item must not error")
                .expect("tick 10 must be present");
            let (gross, _net, _block) = val
                .extract::<(u128, i128, u64)>()
                .expect("tick value is (gross, net, block)");
            assert_eq!(gross, 1_000_000);
        });

        // 4. Cleanup.
        let _ = std::fs::remove_file(&temp_path);
    }

    /// A Tracked snapshot's rows are reconciled against the word bitmaps read
    /// from chain. With no chain transport the gate refuses with a typed
    /// `RuntimeError` (never a silent pass); a chain transport that disagrees
    /// refuses with a typed `ValueError`; and a chain word that agrees with
    /// the rows is admitted. The DB stores no word bitmap, so a rows-only
    /// check would be a tautology over rows alone — chain truth owns the
    /// reconciliation.
    #[expect(clippy::too_many_lines)]
    #[test]
    fn assemble_v3_tick_map_chain_truth_gate() {
        use alloy::primitives::{address, aliases::U128, Address, U256};
        use degenbot_db::discovery::V3PoolRowInput;
        use degenbot_db::ApplyLiquidityAtTick;
        use hashbrown::HashMap;

        let temp_path = std::env::temp_dir().join(format!(
            "degenbot_assemble_inconsistent_{}_{:x}.db",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap()
                .as_nanos(),
        ));
        {
            let (db, _state) = degenbot_db::fixture::FixtureDb::open_for_writes(&temp_path)
                .expect("open_for_writes on temp");
            let factory = address!("0x1F98431c8aD98523631AE4a59f267346ea31F984");
            db.upsert_exchange(1, "uniswap_v3", factory, None).unwrap();
            let pool_address = Address::from([0xaa; 20]);
            db.upsert_v3_pools(
                1,
                "uniswap_v3",
                1,
                1_000_000,
                &[V3PoolRowInput {
                    address: pool_address,
                    token0_address: Address::from([0x11; 20]),
                    token1_address: Address::from([0x22; 20]),
                    fee: 0,
                    tick_spacing: 10,
                }],
            )
            .unwrap();
            let pool_id: i64 = db
                .lock()
                .query_row(
                    "SELECT id FROM pools WHERE address = ?1 LIMIT 1",
                    [&pool_address.to_checksum(None)],
                    |r| r.get(0),
                )
                .unwrap();
            let mut tick_data: HashMap<i32, ApplyLiquidityAtTick> = HashMap::new();
            tick_data.insert(
                10,
                ApplyLiquidityAtTick {
                    liquidity_gross: U128::from(1_000_000u64),
                    liquidity_net: 500i128,
                    block: 0,
                },
            );
            db.upsert_v3_liquidity_positions(pool_id, &tick_data)
                .unwrap();
            let exchange_id: i64 = db
                .lock()
                .query_row(
                    "SELECT id FROM exchanges WHERE name = 'uniswap_v3' LIMIT 1",
                    [],
                    |r| r.get(0),
                )
                .unwrap();
            let hash = format!("0x{}", "11".repeat(32));
            db.lock()
                .execute_batch(&format!(
                    "INSERT INTO pool_sync_cursors \
                     (subject_kind, subject_id, exchange_id, state, snapshot_block, snapshot_hash, \
                      synced_through_block, synced_through_hash) \
                     VALUES ('pool', {pool_id}, {exchange_id}, 'ready', 100, '{hash}', 100, '{hash}')"
                ))
                .unwrap();
        }
        pyo3::Python::attach(|py| {
            let py_bot = PyBot::new(1);
            py_bot
                .load_snapshot_from_db(py, &temp_path.to_string_lossy(), 1)
                .expect("snapshot load must succeed against the seeded temp DB");
            // (1) No chain transport wired → typed RuntimeError, never a
            //     silent pass and never a ValueError claiming a snapshot
            //     contradiction.
            let err = py_bot
                .assemble_v3_tick_map(
                    py,
                    "0xaAaAaAaaAaAaAaaAaAAAAAAAAaaaAaAaAaaAaaAa",
                    0,
                    10,
                    0,
                    None,
                )
                .expect_err("a Tracked snapshot with no chain transport must be refused");
            assert!(
                err.is_instance_of::<pyo3::exceptions::PyRuntimeError>(py),
                "a missing chain transport surfaces as a RuntimeError: {err}"
            );
            assert!(
                err.to_string().contains("chain transport"),
                "the refusal must name the missing chain transport: {err}"
            );

            // (2) A chain word that disagrees (empty word 0 vs the gross>0 row
            //     at tick 10) → typed ValueError naming the conflicting tick.
            let disagreeing =
                offline_v3_tick_word_io(py, Address::from([0xaa; 20]), U256::ZERO, &[]);
            let err = py_bot
                .assemble_v3_tick_map(
                    py,
                    "0xaAaAaAaaAaAaAaaAaAAAAAAAAaaaAaAaAaaAaaAa",
                    0,
                    10,
                    0,
                    Some(disagreeing),
                )
                .expect_err("a chain/snapshot disagreement must be refused at intake");
            assert!(
                err.is_instance_of::<pyo3::exceptions::PyValueError>(py),
                "the chain-truth rejection surfaces as a ValueError: {err}"
            );
            let message = err.to_string();
            assert!(
                message.contains("Tracked tick map inconsistent at intake"),
                "the refusal must carry the intake message: {message}"
            );
            assert!(
                message.contains("(tick 10)"),
                "the row without a chain bit must be named: {message}"
            );

            // (3) A chain word that agrees with the rows (bit 1 = tick 10) is
            //     admitted.
            let agreeing = offline_v3_tick_word_io(
                py,
                Address::from([0xaa; 20]),
                U256::from(1u64) << 1,
                &[(10, 1_000_000, 500)],
            );
            let (tick_data, coverage) = py_bot
                .assemble_v3_tick_map(
                    py,
                    "0xaAaAaAaaAaAaAaaAaAAAAAAAAaaaAaAaAaaAaaAa",
                    0,
                    10,
                    0,
                    Some(agreeing),
                )
                .expect("a chain-agreeing snapshot must not error")
                .expect("a chain-agreeing Tracked snapshot must return Some");
            assert_eq!(coverage, "tracked");
            assert_eq!(tick_data.len(), 1);
            let row = tick_data.get_item(10).expect("get_item must not error");
            assert!(row.is_some(), "the row at tick 10 survives admission");
        });
        let _ = std::fs::remove_file(&temp_path);
    }

    /// Calling `load_snapshot_from_db` against a missing DB fails cleanly and
    /// leaves `db_handle() == None` (the snapshot load failed → the cached
    /// handle is NOT armed).
    #[test]
    fn snapshot_load_failure_leaves_db_handle_none() {
        pyo3::Python::attach(|py| {
            let py_bot = PyBot::new(1);
            let result = py_bot.load_snapshot_from_db(py, "/nonexistent/path/to/db.sqlite", 1);
            assert!(
                result.is_err(),
                "opening a nonexistent DB path must surface a PyRuntimeError"
            );
            assert!(
                py_bot.db_handle().is_none(),
                "on snapshot-load failure the cached handle must stay None"
            );
        });
    }

    /// A successful `load_snapshot_from_db` arms `db_handle()` with a tracked
    /// holder of the frozen cut.
    /// Skipped if the parity fixture isn't reachable from this crate layout.
    #[test]
    fn snapshot_load_success_arms_db_handle() {
        let Some(fixture) = parity_fixture() else {
            eprintln!("skipping: parity fixture not reachable");
            return;
        };
        pyo3::Python::attach(|py| {
            let py_bot = PyBot::new(8453);
            let path_str = fixture.to_string_lossy().to_string();
            py_bot
                .load_snapshot_from_db(py, &path_str, 8453)
                .expect("snapshot load against the parity fixture must succeed");
            let handle = py_bot
                .db_handle()
                .expect("a successful snapshot load must arm the cached DegenbotDb handle");
            // The parity fixture's per-pool cursors are Discovered, so the
            // truthful derived seed is None even though the legacy exchange
            // marker carries a block. The retained cut is still armed and
            // readable (tokens are a non-map read).
            assert_eq!(
                py_bot.snapshot_seed_block(py),
                None,
                "Discovered cursors must yield a conservative None seed, ignoring legacy markers"
            );
            let held = py_bot.db.lock();
            assert!(
                !held
                    .as_ref()
                    .expect("successful load retains the cut")
                    .token_catalog(8453)
                    .expect("retained cut still serves non-map reads")
                    .is_empty(),
                "the held cut stays armed after a None seed"
            );
            drop(held);
            // Two clones don't interfere — PyBot retains its own Arc.
            let _second = py_bot.db_handle();
            assert!(py_bot.db_handle().is_some());
            drop(handle);
        });
    }

    // `attach_construction_io` is the method Python's `Bot.__init__` calls
    // with the resolved provider and the session's database path
    // (`src/degenbot/bot/_bot.py`), and it is the only point in a bot boot
    // holding both the session and the database handle a position read is
    // sourced from. The tests below therefore boot the way a real bot boots
    // and install nothing: the position reader they find is the one the boot
    // bound. Every other position test in the workspace installs its own
    // observer, so deleting the boot's install turns ONLY these red.

    /// A supplied-and-borrowed position in one Aave market, observed at
    /// [`POSITION_OBSERVED_AT`].
    #[cfg(feature = "aave-updater")]
    const POSITION_OBSERVED_AT: u64 = 21_000_000;

    #[cfg(feature = "aave-updater")]
    fn position_market() -> Address {
        Address::from([0x7bu8; 20])
    }

    #[cfg(feature = "aave-updater")]
    fn position_account() -> Address {
        Address::from([0x8bu8; 20])
    }

    /// The market's registered `PRICE_ORACLE` contract: the oracle a booted
    /// session prices a position against.
    #[cfg(feature = "aave-updater")]
    fn position_oracle() -> Address {
        Address::from([0x54u8; 20])
    }

    /// The seeded market's one underlying asset, in the stored
    /// (`erc20_tokens`) form its rows key on.
    #[cfg(feature = "aave-updater")]
    const POSITION_ASSET: &str = "0x0000000000000000000000000000000000000001";

    /// The oracle's answer for [`POSITION_ASSET`]: one base-currency unit in
    /// the oracle's own 8-decimal scale.
    #[cfg(feature = "aave-updater")]
    const POSITION_PRICE: u64 = 100_000_000;

    /// A throwaway database path, unique per call so a parallel test run
    /// cannot read another test's rows.
    fn position_db_path(tag: &str) -> std::path::PathBuf {
        std::env::temp_dir().join(format!(
            "degenbot_{tag}_{}_{:x}.db",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap()
                .as_nanos(),
        ))
    }

    /// Write the rows an Aave updater would have left after advancing this
    /// market to [`POSITION_OBSERVED_AT`]: one market, one supplied-and-
    /// borrowed account. Seeded through the raw connection so the fixture
    /// depends on no crate the test target does not already name.
    #[cfg(feature = "aave-updater")]
    fn seed_aave_position(path: &std::path::Path) {
        let (db, _state) =
            degenbot_db::fixture::FixtureDb::open_for_writes(path).expect("open a temp DB");
        let user = position_account().to_checksum(None);
        db.lock()
            .execute_batch(&format!(
                "INSERT INTO aave_v3_markets (id, chain_id, name, active, last_update_block) \
                 VALUES (1, 1, 'Aave Ethereum Market', 1, {POSITION_OBSERVED_AT}); \
                 INSERT INTO erc20_tokens (id, chain, address) \
                 VALUES (1, 1, '0x0000000000000000000000000000000000000001'); \
                 INSERT INTO aave_v3_assets \
                 (id, market_id, underlying_asset_id, a_token_id, a_token_revision, \
                  v_token_id, v_token_revision, liquidity_index, liquidity_rate, \
                  borrow_index, borrow_rate) \
                 VALUES (1, 1, 1, 1, 1, 1, 1, '1000000000000000000000000000', '0', \
                 '1000000000000000000000000000', '0'); \
                 INSERT INTO aave_v3_asset_configs (id, asset_id, ltv, liquidation_threshold, \
                      liquidation_bonus, borrowing_enabled, stable_borrowing_enabled, \
                      flash_loan_enabled, isolation_mode, borrowable_in_isolation) \
                 VALUES (1, 1, 8000, 8500, 10500, 1, 1, 1, 0, 0); \
                 INSERT INTO aave_v3_users (id, market_id, address, e_mode, gho_discount, \
                  isolation_mode_debt) VALUES (1, 1, '{user}', 0, 0, '0'); \
                 INSERT INTO aave_v3_collateral_positions (id, user_id, asset_id, balance) \
                 VALUES (1, 1, 1, '1000000000000000000000'); \
                 INSERT INTO aave_v3_debt_positions (id, user_id, asset_id, balance) \
                 VALUES (1, 1, 1, '1000000000000000000000');"
            ))
            .expect("seed the Aave market and position rows");
        db.lock()
            .execute(
                "INSERT INTO aave_v3_contracts (id, market_id, name, address, revision) \
                 VALUES (1, 1, 'POOL', ?1, 1)",
                [position_market().to_checksum(None)],
            )
            .expect("seed the market's pool contract");
        db.lock()
            .execute(
                "INSERT INTO aave_v3_contracts (id, market_id, name, address, revision) \
                 VALUES (2, 1, 'PRICE_ORACLE', ?1, 1)",
                [position_oracle().to_checksum(None)],
            )
            .expect("seed the market's price oracle");
    }

    /// The healthy continuous updater the decision-facing reader admits: one
    /// fenced following run over market 1, mirrored at the market's own block.
    /// Held alive for the test's whole read, exactly as a live writer holds its
    /// fence.
    #[cfg(feature = "aave-updater")]
    struct MarketUpdater {
        _guard: degenbot_db::ProjectionWriterGuard,
        fixture: degenbot_db::fixture::FixtureDb,
        registry: degenbot_db::RunRegistry,
        run: degenbot_db::StartedRun,
    }

    #[cfg(feature = "aave-updater")]
    impl MarketUpdater {
        fn following(path: &std::path::Path) -> Self {
            use degenbot_db::{
                Lifecycle, Mode, ProjectionId, ProjectionWriterGuard, RunStart, StatusUpdate,
            };
            let scope = ProjectionId::aave_market(path, 1).expect("a market scope");
            let guard =
                ProjectionWriterGuard::acquire(path, std::slice::from_ref(&scope)).expect("fence");
            let (fixture, _state) =
                degenbot_db::fixture::FixtureDb::open_for_writes(path).expect("fixture handle");
            let registry = degenbot_db::RunRegistry::new(path).expect("run registry");
            let now_ms = i64::try_from(degenbot_core::time::unix_ms()).unwrap_or(i64::MAX);
            let run = {
                let mut conn = fixture.lock();
                registry
                    .start(
                        &mut conn,
                        &guard,
                        RunStart {
                            mode: Mode::Continuous,
                            target_spec: None,
                            family: None,
                            pending_action_resolved: false,
                            now_ms,
                        },
                    )
                    .expect("start the run")
            };
            let updater = Self {
                _guard: guard,
                fixture,
                registry,
                run,
            };
            {
                let mut conn = updater.fixture.lock();
                updater
                    .registry
                    .record_status(
                        &mut conn,
                        &updater.run,
                        StatusUpdate {
                            lifecycle: Some(Lifecycle::Following),
                            cursor: Some(i64::try_from(POSITION_OBSERVED_AT).unwrap()),
                            observed_head: Some(i64::try_from(POSITION_OBSERVED_AT).unwrap()),
                            ..StatusUpdate::default()
                        },
                        now_ms,
                    )
                    .expect("record the status");
            }
            updater
        }

        /// Health loss after startup: the run pauses on purpose.
        fn pause(&self) {
            use degenbot_db::{Lifecycle, StatusUpdate};
            let mut conn = self.fixture.lock();
            self.registry
                .record_status(
                    &mut conn,
                    &self.run,
                    StatusUpdate {
                        lifecycle: Some(Lifecycle::Paused),
                        ..StatusUpdate::default()
                    },
                    i64::try_from(degenbot_core::time::unix_ms()).unwrap_or(i64::MAX),
                )
                .expect("record the pause");
        }
    }

    /// The production boot's provider argument: a `PyAlloyProvider` over an
    /// offline transport, which is the shape `extract_native_alloy` accepts
    /// and the shape a configured session resolves to.
    fn boot_provider(py: pyo3::Python<'_>) -> pyo3::Bound<'_, pyo3::PyAny> {
        use degenbot_rpc::offline::OfflineProvider;
        use serde_json::json;

        let offline = OfflineProvider::from_json_str(
            &json!({
                "chain_id": 1u64,
                "block_number": POSITION_OBSERVED_AT,
                "timestamp": 0u64,
                "calls": {},
                "code": {},
            })
            .to_string(),
        )
        .expect("valid offline JSON")
        .as_alloy_provider();
        pyo3::Bound::new(
            py,
            crate::rpc::provider::PyAlloyProvider {
                provider: Arc::new(offline),
                max_blocks_per_request: 5000,
            },
        )
        .expect("PyAlloyProvider construction")
        .into_any()
    }

    /// The same provider shape, with the market's oracle answering
    /// [`POSITION_PRICE`] for [`POSITION_ASSET`] at the block the market's rows
    /// were applied at. Every other call, at that address or any other, stays
    /// unrecorded — the node answers nothing it was not given.
    #[cfg(feature = "aave-updater")]
    fn boot_provider_pricing(py: pyo3::Python<'_>) -> pyo3::Bound<'_, pyo3::PyAny> {
        use degenbot_rpc::offline::OfflineProvider;
        use serde_json::json;

        use std::fmt::Write as _;

        let selector = alloy::primitives::keccak256("getAssetPrice(address)");
        let mut data = String::from("0x");
        for byte in &selector.0[0..4] {
            let _ = write!(data, "{byte:02x}");
        }
        data.push_str(&"0".repeat(24));
        let asset: Address = POSITION_ASSET
            .parse()
            .expect("the seeded asset address parses");
        for byte in asset.as_slice() {
            let _ = write!(data, "{byte:02x}");
        }
        let calls = std::collections::HashMap::from([(
            format!(
                "{}:{data}",
                position_oracle().to_checksum(None).to_lowercase()
            ),
            Some(format!(
                "{:064x}",
                alloy::primitives::U256::from(POSITION_PRICE)
            )),
        )]);
        let offline = OfflineProvider::from_json_str(
            &json!({
                "chain_id": 1u64,
                "block_number": POSITION_OBSERVED_AT,
                "timestamp": 0u64,
                "calls": calls,
                "code": {},
            })
            .to_string(),
        )
        .expect("valid offline JSON")
        .as_alloy_provider();
        pyo3::Bound::new(
            py,
            crate::rpc::provider::PyAlloyProvider {
                provider: Arc::new(offline),
                max_blocks_per_request: 5000,
            },
        )
        .expect("PyAlloyProvider construction")
        .into_any()
    }

    /// A session booted exactly as `degenbot.bot.Bot.__init__` boots it, with
    /// the given database as the session's own.
    #[cfg(feature = "aave-updater")]
    fn booted_session(py: pyo3::Python<'_>, db_path: &std::path::Path) -> PyBot {
        booted_session_with(py, db_path, boot_provider(py))
    }

    /// The same boot over an explicit provider, so a test can hand the boot the
    /// one node shape its acceptance needs.
    #[cfg(feature = "aave-updater")]
    fn booted_session_with(
        py: pyo3::Python<'_>,
        db_path: &std::path::Path,
        provider: pyo3::Bound<'_, pyo3::PyAny>,
    ) -> PyBot {
        let bot = PyBot::new(1);
        bot.attach_construction_io(py, provider, Some(db_path.to_string_lossy().as_ref()))
            .expect("the production boot attaches its construction I/O");
        bot
    }

    /// The regression that keeps the wiring: a session booted by the real
    /// production path, with no observer installed by this test, reads a
    /// position the updater stored. Delete the install in
    /// `attach_construction_io` and the first assertion fails here while
    /// every hand-installing position test in the workspace stays green.
    #[cfg(feature = "aave-updater")]
    #[test]
    fn a_booted_session_reads_a_position_no_test_installed_an_observer_for() {
        use degenbot_substrate::session_registry::Freshness;

        let db_path = position_db_path("position_boot_wiring");
        seed_aave_position(&db_path);
        let _updater = MarketUpdater::following(&db_path);

        pyo3::Python::attach(|py| {
            let bot = booted_session(py, &db_path);
            let registry = bot.bot.session_registry();

            assert!(
                registry.has_position_observer(),
                "a booted session reaches positions through the reader the boot bound"
            );

            let identity = registry.position_identity(position_market(), position_account());
            let read = registry.read_position(
                &identity,
                &Freshness::AtOrAfter {
                    block: POSITION_OBSERVED_AT,
                },
            );
            // The boot's reader IS the door this read reached: with no observer
            // installed the answer would be NoPositionOwner instead. The fixture
            // names an oracle that answers no price for the position's assets, so
            // the wired source's unpriced refusal is the answer.
            assert!(
                matches!(
                    &read,
                    Err(degenbot_substrate::session_registry::PositionRefusal::UnreadablePosition {
                        identity: refused,
                        reason,
                    }) if refused == &identity && reason.contains("no oracle price for")
                ),
                "a booted session reaches positions through the reader its boot bound, and that \
                 reader refuses the unpriced position, got {read:?}"
            );
        });

        let _ = std::fs::remove_file(&db_path);
    }

    /// The acceptance that makes the boot a PRICED boot: a session booted by
    /// the real production path reports a health factor for a funded position,
    /// from the oracle the market's own record names. Delete the price source
    /// the boot installs and this reading becomes the unpriced refusal — which
    /// is exactly what the boot tests beside it prove, with no priced read
    /// anywhere to notice the difference.
    #[cfg(feature = "aave-updater")]
    #[test]
    fn a_booted_session_prices_a_funded_position_from_the_market_oracle() {
        use alloy::primitives::U256;
        use degenbot_core::session_positions::HealthFactor;
        use degenbot_substrate::session_registry::Freshness;

        let db_path = position_db_path("position_boot_priced");
        seed_aave_position(&db_path);
        let _updater = MarketUpdater::following(&db_path);

        pyo3::Python::attach(|py| {
            let bot = booted_session_with(py, &db_path, boot_provider_pricing(py));
            let registry = bot.bot.session_registry();
            let identity = registry.position_identity(position_market(), position_account());
            let reading = registry
                .read_position(
                    &identity,
                    &Freshness::AtOrAfter {
                        block: POSITION_OBSERVED_AT,
                    },
                )
                .expect("a market whose oracle answers has a ratio to report");

            assert_eq!(reading.observed_block(), POSITION_OBSERVED_AT);
            // One unit of collateral shielded at 85% against one unit of debt:
            // the ratio is 8500/10000, reported EXACTLY. The reading carries the
            // analysis's integer quotient; no float is re-derived into fixed
            // point on the way here.
            assert_eq!(
                reading.health_factor(),
                HealthFactor::Ratio(U256::from(850_000_000_000_000_000u64)),
            );
            assert!(
                reading.health_factor().is_liquidatable(),
                "a ratio under the liquidation threshold says so"
            );
        });

        let _ = std::fs::remove_file(&db_path);
    }

    /// The bound reader is the boot's LIVE handle, not a snapshot taken at
    /// boot: the updater advancing the market after the boot is visible to the
    /// next read. A boot that handed the observer a stale copy, or a registry
    /// that cached a reading, would fail the second read's freshness floor.
    #[cfg(feature = "aave-updater")]
    #[test]
    fn a_read_through_the_boot_bound_observer_sees_a_later_updater_commit() {
        use degenbot_substrate::session_registry::Freshness;

        let db_path = position_db_path("position_boot_live");
        seed_aave_position(&db_path);
        let _updater = MarketUpdater::following(&db_path);

        pyo3::Python::attach(|py| {
            let bot = booted_session(py, &db_path);
            let registry = bot.bot.session_registry();

            // The updater advances the market, on its own connection, while
            // the session is already booted and reading.
            {
                let (updater_db, _state) =
                    degenbot_db::fixture::FixtureDb::open_for_writes(&db_path)
                        .expect("the updater opens its own write connection");
                updater_db
                    .lock()
                    .execute(
                        "UPDATE aave_v3_markets SET last_update_block = ?1 WHERE id = 1",
                        [i64::try_from(POSITION_OBSERVED_AT + 5).expect("block fits i64")],
                    )
                    .expect("the updater commits a later block");
            }

            let identity = registry.position_identity(position_market(), position_account());
            let read = registry.read_position(
                &identity,
                &Freshness::AtOrAfter {
                    block: POSITION_OBSERVED_AT + 5,
                },
            );
            // The LATER COMMIT is what this read proves: a stale copy or a cached
            // reading would refuse StaleObservation at this floor. Reaching the
            // price fetch is the evidence, and the fixture's oracle answers no
            // price for these assets.
            assert!(
                matches!(
                    &read,
                    Err(degenbot_substrate::session_registry::PositionRefusal::UnreadablePosition {
                        reason,
                        ..
                    }) if reason.contains("no oracle price for")
                ),
                "the boot-bound reader sees the updater's later commit and refuses only the \
                 missing price, got {read:?}"
            );
        });

        let _ = std::fs::remove_file(&db_path);
    }

    /// The cross-strategy acceptance claim, resting on production wiring
    /// rather than on a hand-install: the settlement arm and the
    /// txpool-backrun arm each ask ONE booted session for the same position,
    /// agree on one canonical identity, and each receives its own fresh
    /// reading. Neither arm's configuration reaches the reading.
    #[cfg(all(feature = "aave-updater", feature = "submission"))]
    #[test]
    fn the_settlement_and_backrun_arms_share_one_position_through_the_real_boot() {
        use degenbot_config::BotConfig;
        use degenbot_strategy::{Settlement, Strategy, StrategyName, TxpoolBackrun};
        use degenbot_substrate::session_registry::Freshness;

        let db_path = position_db_path("position_cross_strategy");
        seed_aave_position(&db_path);
        let updater = MarketUpdater::following(&db_path);

        let mut cfg = BotConfig::default();
        cfg.strategy.settlement.active = true;
        cfg.strategy.settlement.endpoints = Some(String::from("https://a.local,https://b.local"));
        cfg.strategy.txpool_backrun.bid_mode = true;
        cfg.strategy.txpool_backrun.budget_wei = 1_000_000_000_000_000_000u128;
        cfg.strategy.txpool_backrun.endpoints = Some(String::from("https://rpc.local"));

        pyo3::Python::attach(|py| {
            let bot = booted_session(py, &db_path);
            let registry = bot.bot.session_registry();
            let settlement = Settlement::from_config(&cfg);
            let backrun = TxpoolBackrun::from_config(&cfg, String::from("http://node.invalid"));
            assert_eq!(settlement.name(), StrategyName::Settlement);
            assert_eq!(
                <TxpoolBackrun as Strategy>::NAME,
                StrategyName::TxpoolBackrun
            );

            let identity = registry.position_identity(position_market(), position_account());
            let floor = Freshness::AtOrAfter {
                block: POSITION_OBSERVED_AT,
            };
            let from_settlement = registry.read_position(&identity, &floor);
            let from_backrun = registry.read_position(&identity, &floor);
            // Both arms reach the ONE booted session. What it answers for a market
            // whose oracle answers no price is the unpriced refusal — carrying
            // the one canonical identity, from either arm.
            for answer in [&from_settlement, &from_backrun] {
                assert!(
                    matches!(
                        answer,
                        Err(degenbot_substrate::session_registry::PositionRefusal::UnreadablePosition {
                            identity: refused,
                            reason,
                        }) if refused == &identity && reason.contains("no oracle price for")
                    ),
                    "both arms read through the one booted session and refuse only the missing \
                     price, got {answer:?}"
                );
            }

            // Health loss after the reads above: NEW work at both arms is
            // refused at the decision seam, typed and retryably, while the
            // exploratory door beside it stays on Observe.
            updater.pause();
            let refused_settlement = registry.read_position(&identity, &floor);
            let refused_backrun = registry.read_position(&identity, &floor);
            for refused in [&refused_settlement, &refused_backrun] {
                let refusal = refused
                    .as_ref()
                    .map(|_| ())
                    .expect_err("a paused updater refuses the decision path");
                assert!(
                    matches!(
                        refusal,
                        degenbot_substrate::session_registry::PositionRefusal::TransientRead { .. }
                    ),
                    "the decision path refuses typed and retryably, got {refusal:?}"
                );
                assert!(
                    refusal.to_string().contains("does not admit"),
                    "the refusal carries the current-state verdict verbatim: {refusal}"
                );
            }

            // Neither arm's policy reaches the answer: the same refusal, over
            // the same identity, is what both arms act on — not a per-arm
            // projection.
            assert_eq!(format!("{from_settlement:?}"), format!("{from_backrun:?}"));
            let rendered = format!("{from_settlement:?}");
            assert!(!rendered.contains("a.local"));
            assert!(!rendered.contains("rpc.local"));
            assert!(!format!("{settlement:?}{backrun:?}").contains(&rendered));
        });

        let _ = std::fs::remove_file(&db_path);
    }

    // `attach_construction_io` is the one place a session's database is
    // opened, and its `database_path` contract has three shapes: no path at
    // all, a path whose file the cold start has not created yet, and a path the
    // database cannot open. Only the first is the no-DB shape.

    /// Boot a fresh session against `db_path` and answer its rendered refusal.
    ///
    /// The helper pins the refusal's class and its consequence: a `ValueError`
    /// (the shell's one DB → Python mapping) and NO attached construction I/O —
    /// a refused boot leaves nothing a later call could mistake for the no-DB
    /// shape.
    fn boot_refusal(db_path: &std::path::Path) -> String {
        pyo3::Python::attach(|py| {
            let bot = PyBot::new(1);
            let err = bot
                .attach_construction_io(
                    py,
                    boot_provider(py),
                    Some(db_path.to_string_lossy().as_ref()),
                )
                .expect_err("a database the open refuses must refuse the boot");
            assert!(
                err.is_instance_of::<pyo3::exceptions::PyValueError>(py),
                "the DB error mapping raises ValueError, saw {err}"
            );
            assert!(
                bot.bot.construction_io_arc().is_none(),
                "a refused boot attaches no construction I/O"
            );
            // The message alone (the exception's `str`), so the assertions below
            // pin the text an operator reads rather than `PyErr`'s rendering.
            err.value(py)
                .str()
                .map_or_else(|_| err.to_string(), |message| message.to_string())
        })
    }

    /// The rendering a refusal must carry: the path the boot asked for, then
    /// the database's own reason. The expected reason comes from the same open
    /// the boot performs, so the test pins the contract (path + source) rather
    /// than a `SQLite` message vintage.
    fn expected_refusal(db_path: &std::path::Path) -> String {
        let err = degenbot_db::fixture::FixtureDb::open_for_writes(db_path)
            .err()
            .expect("the test's path must not open as a database");
        format!("cannot open database at {}: {err}", db_path.display())
    }

    /// The read a booted session's DB half answers, through the trait object
    /// the boot attached (not a handle the test opened itself).
    fn booted_token_read(
        py: pyo3::Python<'_>,
        bot: &PyBot,
        token: Address,
    ) -> Result<Option<degenbot_db::rows::Erc20TokenRow>, degenbot_db::DbError> {
        let io = bot
            .bot
            .construction_io_arc()
            .expect("the boot attaches its construction I/O");
        py.detach(|| degenbot_core::runtime::get_runtime().block_on(io.fetch_erc20_token(1, token)))
    }

    /// `database_path = None` stays the no-DB boot: nothing is opened, and the
    /// attached DB half answers the empty shape.
    #[test]
    fn a_session_with_no_database_path_attaches_the_no_db_shape() {
        assert!(
            open_construction_db(None)
                .expect("declaring no database is not a failure")
                .is_none(),
            "database_path=None is the declared no-DB shape"
        );

        pyo3::Python::attach(|py| {
            let bot = PyBot::new(1);
            bot.attach_construction_io(py, boot_provider(py), None)
                .expect("a session with no database boots");
            let read = booted_token_read(py, &bot, Address::from([0x3c; 20]));
            assert!(
                matches!(read, Ok(None)),
                "the no-DB half answers empty, saw {read:?}"
            );
        });
    }

    /// A path whose file does not exist yet is the COLD START, not a missing
    /// database: the open creates the file with the embedded schema, the boot
    /// succeeds, and the attached half is the live handle on that file (the
    /// second read sees a row written after the boot — a `NoDb` half, or a copy
    /// taken at boot, answers `None` to it).
    #[test]
    fn a_boot_against_a_path_with_no_file_starts_on_the_database_it_creates() {
        let db_path = position_db_path("construction_cold_start");
        assert!(
            !db_path.exists(),
            "precondition: a cold-start path names no file"
        );
        let token = Address::from([0x3c; 20]);

        pyo3::Python::attach(|py| {
            let bot = PyBot::new(1);
            bot.attach_construction_io(
                py,
                boot_provider(py),
                Some(db_path.to_string_lossy().as_ref()),
            )
            .expect("a path with no file yet is the cold-start boot");
            assert!(
                db_path.exists(),
                "the boot creates the database the path names"
            );

            let cold = booted_token_read(py, &bot, token);
            assert!(
                matches!(cold, Ok(None)),
                "a cold-start database answers empty, saw {cold:?}"
            );

            // The database is live: a write landing on the file after the boot
            // is what the session's attached handle reads back.
            {
                let (writer, _state) = degenbot_db::fixture::FixtureDb::open_for_writes(&db_path)
                    .expect("the writer opens its own connection");
                writer
                    .lock()
                    .execute(
                        "INSERT INTO erc20_tokens (id, chain, address, name, symbol, decimals) \
                         VALUES (1, 1, ?1, 'Cold Start Token', 'CST', 18)",
                        [token.to_checksum(None)],
                    )
                    .expect("the writer stores a token row");
            }
            let stored = booted_token_read(py, &bot, token)
                .expect("the booted session reads the database it opened")
                .expect("the attached DB half is the live handle on that file");
            assert_eq!(stored.symbol.as_deref(), Some("CST"));
        });

        let _ = std::fs::remove_file(&db_path);
    }

    /// A path that names a directory is not a database: the boot refuses with a
    /// `ValueError` carrying the path and the `SQLite` reason, and attaches
    /// nothing — never `NoDb`, which would answer every read as if the session
    /// simply held no state.
    #[test]
    fn a_boot_against_a_directory_refuses_instead_of_answering_no_db() {
        let not_a_database = position_db_path("construction_directory");
        std::fs::create_dir_all(&not_a_database).expect("create the path the boot is pointed at");

        let refused = boot_refusal(&not_a_database);

        assert_eq!(refused, expected_refusal(&not_a_database));

        let _ = std::fs::remove_dir_all(&not_a_database);
    }

    /// An existing file that is not a database refuses the boot the same way: a
    /// mistyped or foreign path cannot present as a healthy session holding an
    /// empty database.
    #[test]
    fn a_boot_against_an_invalid_database_refuses_instead_of_answering_no_db() {
        let foreign = position_db_path("construction_invalid");
        std::fs::write(&foreign, b"this file is not a sqlite database\n")
            .expect("write the file the boot is pointed at");

        let refused = boot_refusal(&foreign);

        assert_eq!(refused, expected_refusal(&foreign));

        let _ = std::fs::remove_file(&foreign);
    }

    // The construction-I/O handle is one DB half plus an `AlloyRpcConstruction`
    // RPC half, and there is no second `RpcConstruction` implementation to
    // delegate a Python-native provider to. A boot whose provider yields no
    // native alloy handle therefore refuses HERE, naming what a production
    // driver must supply, instead of attaching nothing and leaving every later
    // construction read and write on an empty answer.

    /// The provider shape `extract_native_alloy` refuses: not a
    /// `PyAlloyProvider`, and no `to_alloy_provider()` to unwrap.
    fn python_native_provider(py: pyo3::Python<'_>) -> pyo3::Bound<'_, pyo3::PyAny> {
        pyo3::types::PyModule::import(py, "builtins")
            .expect("builtins")
            .getattr("object")
            .expect("builtins.object")
            .call0()
            .expect("object()")
    }

    /// A refusal's message alone (the exception's `str`), so assertions pin the
    /// text an operator reads rather than `PyErr`'s rendering.
    fn refusal_message(py: pyo3::Python<'_>, err: &pyo3::PyErr) -> String {
        err.value(py)
            .str()
            .map_or_else(|_| err.to_string(), |message| message.to_string())
    }

    #[test]
    fn a_boot_with_a_non_alloy_provider_refuses_naming_the_requirement() {
        pyo3::Python::attach(|py| {
            let bot = PyBot::new(1);

            let err = bot
                .attach_construction_io(py, python_native_provider(py), None)
                .expect_err("a provider with no native alloy handle cannot back the seam");

            assert!(
                err.is_instance_of::<pyo3::exceptions::PyRuntimeError>(py),
                "the refusal surfaces as the RuntimeError the driver documents: {err}"
            );
            let message = refusal_message(py, &err);
            assert!(
                message.contains("alloy provider"),
                "the refusal names what the driver must supply: {message}"
            );
            assert!(
                message.contains("object"),
                "the refusal names the provider it refused: {message}"
            );
            assert!(
                bot.bot.construction_io_arc().is_none(),
                "a refused boot attaches no construction I/O"
            );
        });
    }

    #[test]
    fn a_bot_io_over_a_non_alloy_provider_refuses_at_construction() {
        pyo3::Python::attach(|py| {
            let provider: pyo3::Py<pyo3::PyAny> = python_native_provider(py).unbind();

            let err = crate::bot::py_bot_io::PyBotIo::new(py, provider, None)
                .err()
                .expect("the I/O facade carries the same provider contract");

            assert!(
                err.is_instance_of::<pyo3::exceptions::PyRuntimeError>(py),
                "the refusal surfaces as a RuntimeError: {err}"
            );
            let message = refusal_message(py, &err);
            assert!(
                message.contains("alloy provider"),
                "the refusal names what the driver must supply: {message}"
            );
        });
    }

    /// The checked bitmap words are the caller's DECLARATION of the words it
    /// looked up and found empty: a list, a set and a tuple all state them, and
    /// so does the documented dict whose keys are the words. A string and bytes
    /// are not that declaration — they are text and a byte string — so they are
    /// refused BY NAME, empty or not: a non-empty `bytes` would iterate to the
    /// bytes' integer values and seed them as the caller's checked words. The
    /// remaining documented shapes (any other iterable, read in one pass) are
    /// `the_checked_bitmap_words_read_any_iterable_in_one_pass`'s.
    #[test]
    fn the_checked_bitmap_words_refuse_shape_spellings() {
        Python::attach(|py| {
            let list = PyList::new(py, [1i32, -1]).expect("list");
            assert_eq!(
                extract_checked_bitmap_words(Some(list.as_any()), "door").expect("a list"),
                vec![1, -1]
            );

            let set = pyo3::types::PySet::new(py, [2i32]).expect("set");
            assert_eq!(
                extract_checked_bitmap_words(Some(set.as_any()), "door").expect("a set"),
                vec![2]
            );

            let tuple = pyo3::types::PyTuple::new(py, [3i32]).expect("tuple");
            assert_eq!(
                extract_checked_bitmap_words(Some(tuple.as_any()), "door").expect("a tuple"),
                vec![3]
            );

            let dict = PyDict::new(py);
            dict.set_item(4i32, true).expect("the documented key shape");
            assert_eq!(
                extract_checked_bitmap_words(Some(dict.as_any()), "door")
                    .expect("the documented dict of keys"),
                vec![4]
            );

            for (not_a_word_source, shape) in [
                (pyo3::types::PyString::new(py, "").into_any(), "str"),
                (pyo3::types::PyString::new(py, "0").into_any(), "str"),
                (pyo3::types::PyBytes::new(py, &[]).into_any(), "bytes"),
                (
                    pyo3::types::PyBytes::new(py, &[0u8, 1u8]).into_any(),
                    "bytes",
                ),
                // Not iterable at all: the refusal names the type it got.
                (pyo3::types::PyInt::new(py, 5i32).into_any(), "int"),
            ] {
                let err = extract_checked_bitmap_words(Some(&not_a_word_source), "door")
                    .expect_err("refused");
                let message = err.to_string();
                assert!(
                    message.contains("iterable of word ints"),
                    "the refusal names the contract it refused: {message}"
                );
                assert!(
                    message.contains(shape),
                    "the refusal names the shape it refused ({shape}): {message}"
                );
            }

            // Non-empty bytes iterate to the bytes' integer VALUES, and those
            // extract as words: the exclusion is the argument's contract (a
            // byte string is not a declaration of words), never an extraction
            // accident. That is why the refusal is spoken by name.
            let byte_values: Vec<i32> = pyo3::types::PyBytes::new(py, &[0u8, 1u8])
                .try_iter()
                .expect("bytes iterate")
                .map(|item| {
                    item.expect("a byte")
                        .extract::<i32>()
                        .expect("a byte is an int")
                })
                .collect();
            assert_eq!(byte_values, vec![0, 1]);

            // The refusal states what the argument is (text, a byte string),
            // which is the reason it is excluded; emptiness is not.
            for shape in ["str", "bytes"] {
                let source = if shape == "str" {
                    pyo3::types::PyString::new(py, "01").into_any()
                } else {
                    pyo3::types::PyBytes::new(py, &[0u8, 1u8]).into_any()
                };
                let message = extract_checked_bitmap_words(Some(&source), "door")
                    .expect_err("refused")
                    .to_string();
                for named in ["byte string", "text"] {
                    assert!(
                        message.contains(named),
                        "the refusal states what a {shape} is ({named}): {message}"
                    );
                }
            }

            assert_eq!(
                extract_checked_bitmap_words(None, "door")
                    .expect("an omitted declaration means no words checked"),
                Vec::<i32>::new(),
                "an omitted declaration checks no words"
            );
        });
    }

    /// A word source whose `__iter__` refuses a second entry: the door's
    /// contract is ONE pass, so a second entry is a bug this raises on rather
    /// than a state to read.
    const ONE_PASS_WORD_SOURCE: &std::ffi::CStr = c"class OnePassWordSource:
    def __init__(self, words):
        self._words = list(words)
        self.passes = 0

    def __iter__(self):
        self.passes += 1
        if self.passes > 1:
            raise AssertionError('known_bitmap_words was iterated twice')
        return iter(self._words)
";

    /// The declaration is documented as ANY iterable of word ints, so the
    /// shapes that iterate without being one of the four named containers state
    /// it too: a `range`, a `frozenset`, a one-shot generator, and an
    /// arbitrary iterable. Each is read in exactly ONE pass — a second pass over
    /// a one-shot iterator reports every word as unchecked.
    #[test]
    fn the_checked_bitmap_words_read_any_iterable_in_one_pass() {
        Python::attach(|py| {
            let range = py.eval(c"range(3)", None, None).expect("the test's range");
            assert_eq!(
                extract_checked_bitmap_words(Some(&range), "door").expect("a range of words"),
                vec![0, 1, 2]
            );

            let frozenset =
                pyo3::types::PyFrozenSet::new(py, [7i32]).expect("the test's frozenset");
            assert_eq!(
                extract_checked_bitmap_words(Some(frozenset.as_any()), "door")
                    .expect("a frozenset of words"),
                vec![7]
            );

            let generator = py
                .eval(c"(word for word in [-2, 9])", None, None)
                .expect("the test's one-shot generator");
            assert_eq!(
                extract_checked_bitmap_words(Some(&generator), "door")
                    .expect("a one-shot generator of words"),
                vec![-2, 9]
            );

            let one_pass_globals = PyDict::new(py);
            py.run(ONE_PASS_WORD_SOURCE, Some(&one_pass_globals), None)
                .expect("the one-pass word source class");
            let one_pass = one_pass_globals
                .get_item("OnePassWordSource")
                .expect("the class is defined")
                .expect("the class is a name, not a miss")
                .call1((vec![5i32, 6],))
                .expect("a one-pass word source");

            assert_eq!(
                extract_checked_bitmap_words(Some(one_pass.as_any()), "door")
                    .expect("an arbitrary one-pass iterable"),
                vec![5, 6]
            );
            assert_eq!(
                one_pass
                    .getattr("passes")
                    .expect("the pass counter")
                    .extract::<u32>()
                    .expect("a pass count"),
                1,
                "the declaration is read in one pass"
            );
        });
    }
}
