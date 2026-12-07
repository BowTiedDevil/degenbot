//! The registration cluster on the `Bot` facade. Moved from the PyO3 shell
//! (`degenbot-python/src/bot/mod.rs`): the shell keeps only arg parsing +
//! `PyErr` mapping, while the CREATE2 verification, deployer/init-hash
//! resolution, params assembly, registry-of-record payload shaping,
//! skip-label collapsing, and tick-row normalization live here so the
//! standalone-Rust path gets the same registrations.
//!
//! Invariants preserved from the shell:
//! - PRG-2: the keyed immutable V4 admission verdicts are consulted by the
//!   construction door's V4 get half before any RPC work, with the same typed
//!   refusal the live registration raises.
//! - PRG-1: the single-flight build table stays on the shell (`PyBot`);
//!   these functions take what they need as parameters and never touch
//!   flight state.
//! - A tracked holder of the process's frozen DB cut is borrowed
//!   (`&dyn TickMapDb`) by the `assemble_*` entry points — the shell asks its
//!   `PyBot.db` slot for a holder and passes the borrow, so the shared frozen
//!   WAL cut is unchanged.

use alloy::primitives::Address;
use degenbot_pools::TickWordSource;
use degenbot_substrate::state_lock::LockSite;
use degenbot_substrate::tick_assembly::TickMapAssemblyError;
use degenbot_substrate::{PoolLookup, PoolRegistration};
use degenbot_uniswap::deployments::IdentityStanding;

use super::bot::Bot;
use super::registration_ledger::{RefusalKind, RegisterRefusal, RegistrationPhase};
use crate::bot_core::pool_builder::parity;
use crate::bot_core::{
    RegisterBalancerStablePoolParams, RegisterBalancerWeightedPoolParams, RegisterCurvePoolParams,
};
#[cfg(test)]
use degenbot_core::fee::{fee_fraction, fee_ratio};
use degenbot_pools::RegisteredPoolFamily;
use degenbot_pools::TickInfo;
use degenbot_pools::{
    ConcentratedLiquiditySlotLayout, PoolTickCoverage, RegisterV3PoolError, RegisterV3PoolParams,
};
use degenbot_pools::{RegisterAerodromePoolError, RegisterAerodromeV2PoolParams};
use degenbot_pools::{RegisterV2PoolError, RegisterV2PoolParams};
use degenbot_pools::{RegisterV4PoolError, RegisterV4PoolParams};

/// One normalized tick-map row: `(tick, liquidity_gross: u128,
/// liquidity_net: i128, block: u64)` — the dict-entry shape the shell's
/// `build_tick_rows_py` turns into a Python `{tick: (gross, net, block)}`.
pub type TickRow = (i32, u128, i128, u64);

/// Parse one address string with the shell's historical message vocabulary.
///
/// # Errors
/// [`RefusalKind::MalformedInput`] (the intake phase) when `s` is not a
/// parseable address; its `detail` carries the historical
/// `Invalid address '<input>': <source>` rendering.
pub fn parse_address_str(s: &str) -> Result<Address, RefusalKind> {
    s.parse::<Address>().map_err(|source| {
        RefusalKind::malformed_input(s.to_string(), format!("Invalid address '{s}': {source}"))
    })
}

/// Parse a list of address strings (the shell extracts the `Vec<String>`
/// from the Python list, keeping its per-item "token address must be a str"
/// surface and per-item error precedence).
///
/// # Errors
/// [`RefusalKind::MalformedInput`] for the first unparseable entry.
#[cfg_attr(not(test), expect(dead_code))]
pub fn parse_address_list(items: &[String]) -> Result<Vec<Address>, RefusalKind> {
    items.iter().map(|s| parse_address_str(s)).collect()
}

/// Normalize assembled ticks into the dict-row shape the shell marshals into
/// a Python `{tick: (gross, net, block)}` dict, in the map's own iteration
/// order (the historical dict ordering — no sort is introduced).
/// `liquidity_gross` narrows `U128 → u128` (infallible for valid on-chain
/// values — Uniswap's `type(uint128).max` cap).
#[must_use]
pub fn tick_rows(ticks: &hashbrown::HashMap<i32, TickInfo>) -> Vec<TickRow> {
    ticks
        .iter()
        .map(|(&tick, info)| {
            (
                tick,
                info.liquidity_gross.to::<u128>(),
                info.liquidity_net,
                info.block,
            )
        })
        .collect()
}

/// What one registration established.
///
/// The pool id alone is what a consumer used to receive, so the standing the
/// address guard minted was dropped at the verb: a caller could not tell an
/// ASSUMED identity from a VERIFIED one. The answer carries both.
///
/// [`Self::standing`] is `None` only for a family whose declared identity is
/// not address-derived (V4's pool-manager key, Curve/Balancer metadata). No
/// guard runs for those, so reporting one would be a claim nobody made.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct RegisteredPool {
    pool_id: u64,
    standing: Option<IdentityStanding>,
}

impl RegisteredPool {
    fn new(pool_id: u64, standing: Option<IdentityStanding>) -> Self {
        Self { pool_id, standing }
    }

    /// The auto-assigned pool id.
    #[must_use]
    pub fn pool_id(self) -> u64 {
        self.pool_id
    }

    /// The identity standing the family's address guard minted, or `None` when
    /// the family's identity is not address-derived.
    #[must_use]
    pub fn standing(self) -> Option<IdentityStanding> {
        self.standing
    }
}

impl Bot {
    // === Registration cluster (moved from the PyO3 shell): ===
    // === the shell keeps only arg parsing + PyErr mapping; the CREATE2    ===
    // === verification, deployer/init-hash resolution, params assembly,   ===
    // === and the lock discipline live here so the standalone-Rust path   ===
    // === gets the same registrations.                                    ===

    /// The ONE registration verb on the engine `Bot` (ADR-078 D3 step 3): the
    /// FFI shell translates Python kwargs into one [`PoolRegistration`] and
    /// dispatches here — a new family adds a variant arm, never a pymethod.
    /// Each family's engine-side depth (the get-or-register guard, the
    /// CREATE2/EIP-1167 identity verify, the derived deployer/init-hash
    /// completion) is the request interior behind this verb; the insert
    /// itself is the substrate door (`BotState::register_pool`), so every
    /// refusal crosses as the one [`RegistrationVerdict`] vocabulary and
    /// folds onto [`RefusalKind`] at this seam.
    ///
    /// The answer is a [`RegisteredPool`]: the pool id AND the standing the
    /// family's address guard minted, so an ASSUMED identity reaches the
    /// consumer as itself instead of being dropped at the verb. A family with
    /// no address derivation answers no standing.
    ///
    /// # Errors
    /// The family's typed [`RefusalKind`] refusal.
    pub fn register(&self, registration: PoolRegistration) -> Result<RegisteredPool, RefusalKind> {
        match registration {
            PoolRegistration::V2(params) => self.register_v2_request(*params),
            PoolRegistration::V3(params) => self.register_v3_request(*params),
            PoolRegistration::V4(params) => self.register_v4_request(*params),
            PoolRegistration::Curve(params) => self.register_curve_request(*params),
            PoolRegistration::BalancerWeighted(params) => {
                self.register_balancer_weighted_request(*params)
            }
            PoolRegistration::BalancerStable(params) => {
                self.register_balancer_stable_request(*params)
            }
            PoolRegistration::AerodromeV2(params) => self.register_aerodrome_request(*params),
        }
    }

    /// The V2 request interior (see [`Self::register`]): the get-or-register
    /// family guard, the JSON-sourced CREATE2 verification (Fork A) — skipped
    /// when `(chain, factory)` is not in the shipped deployments JSON,
    /// preserving the manual/ad-hoc path — the derived deployer + init-hash
    /// completion, and the door insert under ONE core write guard.
    fn register_v2_request(
        &self,
        mut params: RegisterV2PoolParams,
    ) -> Result<RegisteredPool, RefusalKind> {
        // get-or-register, family-guarded: the same address + same family +
        // same identity answers the EXISTING pool id (the `route.rs`
        // `registered_address_pool` discipline lifted to the register entry);
        // a different family or a disagreeing identity is wire drift and stays
        // the loud typed `AlreadyRegistered` refusal.
        let mut reuse = None;
        {
            let core = self.state_arc();
            let registry = core.read_at(LockSite::Orchestrator);
            if let Some((pool_id, family)) = registry.registered_pool_by_address(&params.address) {
                let hit = family == RegisteredPoolFamily::V2
                    && registry
                        .pool_slice::<degenbot_pools::V2PoolIdentity>(pool_id)
                        .is_some_and(|ident| {
                            ident.token0 == params.token0
                                && ident.token1 == params.token1
                                && ident.factory == params.factory
                        });
                if !hit {
                    return Err(RefusalKind::from_register_v2_error(
                        &RegisterV2PoolError::AlreadyRegistered {
                            address: params.address,
                        },
                    ));
                }
                reuse = Some(pool_id);
            }
        }
        // The standing is a pure function of the declaration, so the reuse arm
        // answers the SAME standing the first registration established: asking
        // the guard again cannot mint a different one, and answers the truth
        // about a declaration the registry already holds.
        let standing = parity::verify_v2_create2(
            self.chain_id(),
            params.factory,
            params.address,
            params.token0,
            params.token1,
        )
        .map_err(|divergence| {
            RefusalKind::from_identity_divergence(Some(RegisteredPoolFamily::V2), &divergence)
        })?;
        if let Some(pool_id) = reuse {
            return Ok(RegisteredPool::new(pool_id, Some(standing)));
        }
        // Derived identity completes at the request interior: the deployer +
        // init hash are a pure function of (chain_id, factory), so a caller
        // never has to carry them (the request's carried values, if any, are
        // overwritten with the resolved ones). The init hash crosses through the
        // deployment table's one admission policy: a shipped row's measured
        // hash on any chain, the documented mainnet default on mainnet and the
        // chain-0 placeholder only.
        params.deployer =
            degenbot_uniswap::deployments::resolve_deployer(self.chain_id(), params.factory);
        params.init_hash = degenbot_uniswap::deployments::admit_init_hash(
            self.chain_id(),
            params.factory,
            degenbot_uniswap::deployments::resolve_v2_init_hash(self.chain_id(), params.factory),
        )
        .map_err(|refusal| {
            RefusalKind::unverified_init_hash(
                Some(RegisteredPoolFamily::V2),
                RegistrationPhase::Identity,
                refusal.to_string(),
            )
        })?
        .hash();
        RefusalKind::from_registration_verdict(
            self.state_arc()
                .write_at(LockSite::Orchestrator)
                .register_pool(PoolRegistration::V2(Box::new(params))),
        )
        .map(|pool_id| RegisteredPool::new(pool_id, Some(standing)))
    }

    /// Resolve a V3 pool's concrete storage-slot layout for `factory`.
    ///
    /// [`RegisterV3PoolParams::slot_layout`] is deliberately concrete, so the
    /// deployment-table deferral resolves HERE, once, for every consumer: a
    /// caller passes `None` to defer to the shipped JSON (a `PancakeSwap`
    /// factory), or an explicit layout to force it.
    #[must_use]
    pub fn v3_slot_layout_for(
        &self,
        factory: Address,
        explicit: Option<ConcentratedLiquiditySlotLayout>,
    ) -> ConcentratedLiquiditySlotLayout {
        explicit.unwrap_or_else(|| {
            if degenbot_uniswap::deployments::is_pancakeswap_v3_factory(self.chain_id(), factory) {
                ConcentratedLiquiditySlotLayout::PancakeV3
            } else {
                ConcentratedLiquiditySlotLayout::UniswapV3
            }
        })
    }

    /// The V3 request interior (see [`Self::register`]): the get-or-register
    /// family guard, the CREATE2 verify, the derived deployer + init-hash
    /// completion, and the door insert under ONE core write guard. The
    /// request's `slot_layout` is the caller-resolved concrete layout (the
    /// params type carries it as mandatory; [`Self::v3_slot_layout_for`] owns
    /// the deployment-table deferral).
    fn register_v3_request(
        &self,
        mut params: RegisterV3PoolParams,
    ) -> Result<RegisteredPool, RefusalKind> {
        // get-or-register, family-guarded (see `register_v2_request`).
        let mut reuse = None;
        {
            let core = self.state_arc();
            let registry = core.read_at(LockSite::Orchestrator);
            if let Some((pool_id, family)) = registry.registered_pool_by_address(&params.address) {
                let hit = family == RegisteredPoolFamily::V3
                    && registry
                        .pool_slice::<degenbot_pools::V3PoolIdentity>(pool_id)
                        .is_some_and(|ident| {
                            ident.token0 == params.token0
                                && ident.token1 == params.token1
                                && ident.factory == params.factory
                                && ident.fee == params.fee
                                && ident.tick_spacing == params.tick_spacing
                        });
                if !hit {
                    return Err(RefusalKind::from_register_v3_error(
                        &RegisterV3PoolError::AlreadyRegistered {
                            address: params.address,
                        },
                    ));
                }
                reuse = Some(pool_id);
            }
        }
        // The reuse arm answers the standing the guard mints for this
        // declaration (see `register_v2_request`).
        let standing = parity::verify_v3_or_clone_create2(
            self.chain_id(),
            params.factory,
            params.address,
            params.token0,
            params.token1,
            params.fee,
            params.tick_spacing,
        )
        .map_err(|divergence| {
            RefusalKind::from_identity_divergence(Some(RegisteredPoolFamily::V3), &divergence)
        })?;
        if let Some(pool_id) = reuse {
            return Ok(RegisteredPool::new(pool_id, Some(standing)));
        }
        // Derived identity completes at the request interior (see
        // `register_v2_request`).
        params.deployer =
            degenbot_uniswap::deployments::resolve_deployer(self.chain_id(), params.factory);
        params.init_hash = degenbot_uniswap::deployments::admit_init_hash(
            self.chain_id(),
            params.factory,
            degenbot_uniswap::deployments::resolve_v3_init_hash(self.chain_id(), params.factory),
        )
        .map_err(|refusal| {
            RefusalKind::unverified_init_hash(
                Some(RegisteredPoolFamily::V3),
                RegistrationPhase::Identity,
                refusal.to_string(),
            )
        })?
        .hash();
        RefusalKind::from_registration_verdict(
            self.state_arc()
                .write_at(LockSite::Orchestrator)
                .register_pool(PoolRegistration::V3(Box::new(params))),
        )
        .map(|pool_id| RegisteredPool::new(pool_id, Some(standing)))
    }

    /// The V4 request interior (see [`Self::register`]): the get-or-register
    /// guard and the door insert under ONE core write guard. The guard stays
    /// core-side: the substrate door's V4 arm refuses every duplicate
    /// `(pool_manager, pool_id)` without the currency-match nuance, so the
    /// reuse rule cannot live behind it.
    fn register_v4_request(
        &self,
        params: RegisterV4PoolParams,
    ) -> Result<RegisteredPool, RefusalKind> {
        // get-or-register on the `(pool_manager, pool_id)` pair: a matching
        // pool key answers the EXISTING pool id; a disagreeing key (same pair,
        // different currencies) is the loud `AlreadyRegistered`.
        {
            let core = self.state_arc();
            let registry = core.read_at(LockSite::Orchestrator);
            if let Some(existing) = registry.try_registered(params.pool_manager, &params.pool_id) {
                let hit = existing.pool_key.currency0 == params.pool_key.currency0
                    && existing.pool_key.currency1 == params.pool_key.currency1;
                if hit {
                    return Ok(RegisteredPool::new(existing.pool_id, None));
                }
                let refused = RegisterV4PoolError::AlreadyRegistered {
                    pool_manager: params.pool_manager,
                    pool_id: params.pool_id,
                };
                return Err(RefusalKind::RegisterRefused {
                    family: Some(RegisteredPoolFamily::V4),
                    phase: RegistrationPhase::Register,
                    reason: RegisterRefusal::AlreadyRegistered {
                        address: None,
                        pool_key: Some((params.pool_manager, params.pool_id)),
                        detail: format!("{refused:?}"),
                    },
                });
            }
        }
        RefusalKind::from_registration_verdict(
            self.state_arc()
                .write_at(LockSite::Orchestrator)
                .register_pool(PoolRegistration::V4(Box::new(params))),
        )
        .map(|pool_id| RegisteredPool::new(pool_id, None))
    }

    /// The Curve request interior (see [`Self::register`]): the
    /// get-or-register guard and the door insert.
    fn register_curve_request(
        &self,
        params: RegisterCurvePoolParams,
    ) -> Result<RegisteredPool, RefusalKind> {
        // get-or-register: a same-address entry with the same coin list reuses
        // the existing pool; a disagreeing entry is refused by the door's
        // typed duplicate-address arm (ADR-078 D1 — the state insert's
        // already-registered panic no longer fires behind this verb).
        {
            let core = self.state_arc();
            let registry = core.read_at(LockSite::Orchestrator);
            if let Some((pool_id, RegisteredPoolFamily::Curve)) =
                registry.registered_pool_by_address(&params.address)
            {
                if registry
                    .pool_slice::<degenbot_pools::CurvePoolIdentity>(pool_id)
                    .is_some_and(|ident| ident.tokens.as_ref() == params.tokens.as_slice())
                {
                    return Ok(RegisteredPool::new(pool_id, None));
                }
            }
        }
        RefusalKind::from_registration_verdict(
            self.state_arc()
                .write_at(LockSite::Orchestrator)
                .register_pool(PoolRegistration::Curve(Box::new(params))),
        )
        .map(|pool_id| RegisteredPool::new(pool_id, None))
    }

    /// The Balancer-weighted request interior (see [`Self::register`]): the
    /// get-or-register guard and the door insert.
    fn register_balancer_weighted_request(
        &self,
        params: RegisterBalancerWeightedPoolParams,
    ) -> Result<RegisteredPool, RefusalKind> {
        // get-or-register: a same-address entry with the same vault + pool id
        // + coin list reuses the existing pool (see `register_curve_request`
        // for the conflict discipline).
        {
            let core = self.state_arc();
            let registry = core.read_at(LockSite::Orchestrator);
            if let Some((pool_id, RegisteredPoolFamily::BalancerWeighted)) =
                registry.registered_pool_by_address(&params.address)
            {
                if registry
                    .pool_slice::<degenbot_pools::BalancerWeightedPoolIdentity>(pool_id)
                    .is_some_and(|ident| {
                        ident.vault == params.vault
                            && ident.pool_id == params.pool_id
                            && ident.tokens.as_ref() == params.tokens.as_slice()
                    })
                {
                    return Ok(RegisteredPool::new(pool_id, None));
                }
            }
        }
        RefusalKind::from_registration_verdict(
            self.state_arc()
                .write_at(LockSite::Orchestrator)
                .register_pool(PoolRegistration::BalancerWeighted(Box::new(params))),
        )
        .map(|pool_id| RegisteredPool::new(pool_id, None))
    }

    /// The Balancer-stable request interior (see [`Self::register`]): the
    /// get-or-register guard and the door insert.
    fn register_balancer_stable_request(
        &self,
        params: RegisterBalancerStablePoolParams,
    ) -> Result<RegisteredPool, RefusalKind> {
        // get-or-register: see `register_balancer_weighted_request`.
        {
            let core = self.state_arc();
            let registry = core.read_at(LockSite::Orchestrator);
            if let Some((pool_id, RegisteredPoolFamily::BalancerStable)) =
                registry.registered_pool_by_address(&params.address)
            {
                if registry
                    .pool_slice::<degenbot_pools::BalancerStablePoolIdentity>(pool_id)
                    .is_some_and(|ident| {
                        ident.vault == params.vault
                            && ident.pool_id == params.pool_id
                            && ident.tokens.as_ref() == params.tokens.as_slice()
                    })
                {
                    return Ok(RegisteredPool::new(pool_id, None));
                }
            }
        }
        RefusalKind::from_registration_verdict(
            self.state_arc()
                .write_at(LockSite::Orchestrator)
                .register_pool(PoolRegistration::BalancerStable(Box::new(params))),
        )
        .map(|pool_id| RegisteredPool::new(pool_id, None))
    }

    /// The Aerodrome request interior (see [`Self::register`]): the
    /// get-or-register family guard, the JSON-sourced EIP-1167
    /// deployer/implementation verification (Fork A follow-on), and the door
    /// insert under ONE core write guard. The clone families have no assumed
    /// derivation on any chain — the shipping row is what names the
    /// implementation to clone, so an unshipped `(chain, factory)` has nothing
    /// to derive a clone address from — and the EIP-1167 guard is their only
    /// identity door: a pair no shipped row names is refused everywhere, the
    /// offline placeholder included. A test fixture derives the address from
    /// the shipped row it names (or sets the factory to that row) instead of
    /// asking this door to admit an unmeasured declaration.
    fn register_aerodrome_request(
        &self,
        params: RegisterAerodromeV2PoolParams,
    ) -> Result<RegisteredPool, RefusalKind> {
        // get-or-register, family-guarded (see `register_v2_request`).
        let mut reuse = None;
        {
            let core = self.state_arc();
            let registry = core.read_at(LockSite::Orchestrator);
            if let Some((pool_id, family)) = registry.registered_pool_by_address(&params.address) {
                let hit = family == RegisteredPoolFamily::AerodromeV2
                    && registry
                        .pool_slice::<degenbot_pools::AerodromeV2PoolIdentity>(pool_id)
                        .is_some_and(|ident| {
                            ident.token0 == params.token0
                                && ident.token1 == params.token1
                                && ident.factory == params.factory
                        });
                if !hit {
                    return Err(RefusalKind::from_register_aerodrome_error(
                        &RegisterAerodromePoolError::AlreadyRegistered {
                            address: params.address,
                        },
                    ));
                }
                reuse = Some(pool_id);
            }
        }
        // The reuse arm answers the standing the guard mints for this
        // declaration (see `register_v2_request`).
        let standing = parity::verify_aerodrome_v2_create2(
            self.chain_id(),
            params.factory,
            params.address,
            params.token0,
            params.token1,
            params.stable,
        )
        .map_err(|divergence| {
            RefusalKind::from_identity_divergence(
                Some(RegisteredPoolFamily::AerodromeV2),
                &divergence,
            )
        })?;
        if let Some(pool_id) = reuse {
            return Ok(RegisteredPool::new(pool_id, Some(standing)));
        }
        RefusalKind::from_registration_verdict(
            self.state_arc()
                .write_at(LockSite::Orchestrator)
                .register_pool(PoolRegistration::AerodromeV2(Box::new(params))),
        )
        .map(|pool_id| RegisteredPool::new(pool_id, Some(standing)))
    }

    /// Register a token (the pure-Rust insertion the shell released the GIL
    /// across; the handle construction stays at the shell).
    pub fn register_token(
        &self,
        address: Address,
        name: String,
        symbol: String,
        decimals: u8,
        chain_id: u64,
    ) {
        self.state_arc()
            .write_at(LockSite::Orchestrator)
            .register_token(address, name, symbol, decimals, chain_id);
    }

    /// Seed the Rust-owned V4 `StateView` registry (ADR-005 / Option 2).
    pub fn register_state_view(&self, pool_manager: Address, state_view: Address) {
        self.state_arc()
            .write_at(LockSite::Orchestrator)
            .register_state_view(pool_manager, state_view);
    }

    /// Unregister a V2/V3 pool by its contract address (ADR-007 U3): drops
    /// the entry, journal, index entry, and buffered V3 events. `false` when
    /// the address was never registered (silent no-op). V4 tuple-key
    /// unregister is engine-side and never routed here.
    #[must_use]
    pub fn unregister_pool(&self, key: PoolLookup) -> bool {
        self.state_arc()
            .write_at(LockSite::Orchestrator)
            .unregister_pool(key)
    }

    /// The address-keyed registry-of-record payload for a V2 build: identity
    /// straight off the registered entry (parity with the builder's return
    /// surface — token0/token1/address/variant — read from the SAME source).
    /// `None` when the address is unregistered or NOT a V2 pool (the
    /// single-flight pre-check contract).
    #[must_use]
    pub fn registered_v2_payload(
        &self,
        addr: &Address,
    ) -> Option<(u64, String, String, String, String)> {
        let core = self.state_arc();
        let state = core.read_at(LockSite::Orchestrator);
        let (pool_id, RegisteredPoolFamily::V2) = state.registered_pool_by_address(addr)? else {
            return None;
        };
        let ident = state.pool_slice::<degenbot_pools::V2PoolIdentity>(pool_id)?;
        Some((
            pool_id,
            ident.token0.to_checksum(None),
            ident.token1.to_checksum(None),
            ident.address.to_checksum(None),
            ident.variant.as_str().to_string(),
        ))
    }

    /// The V3 twin of [`Self::registered_v2_payload`] — family string
    /// resolved from the registered `factory` exactly as the builder's
    /// return surface does.
    #[must_use]
    pub fn registered_v3_payload(
        &self,
        addr: &Address,
        chain_id: u64,
    ) -> Option<(u64, String, String, String, String)> {
        let core = self.state_arc();
        let state = core.read_at(LockSite::Orchestrator);
        let (pool_id, RegisteredPoolFamily::V3) = state.registered_pool_by_address(addr)? else {
            return None;
        };
        let ident = state.pool_slice::<degenbot_pools::V3PoolIdentity>(pool_id)?;
        let family = degenbot_uniswap::deployments::resolve_dex_name(chain_id, ident.factory)
            .map_or_else(|| "uniswap-v3".to_string(), |d| d.as_str().to_string());
        Some((
            pool_id,
            ident.token0.to_checksum(None),
            ident.token1.to_checksum(None),
            ident.address.to_checksum(None),
            family,
        ))
    }

    /// The registered pool's token set in canonical order — the ONE
    /// identity fact every family slice carries, read once for the
    /// construction outcome's token-companion loop (ADR-085 D5). `None`
    /// when the id is not a constructed pool.
    #[must_use]
    pub fn registered_pool_tokens(&self, pool_id: u64) -> Option<Vec<Address>> {
        let core = self.state_arc();
        let state = core.read_at(LockSite::Orchestrator);
        if let Some(i) = state.pool_slice::<degenbot_pools::V2PoolIdentity>(pool_id) {
            return Some(vec![i.token0, i.token1]);
        }
        if let Some(i) = state.pool_slice::<degenbot_pools::V3PoolIdentity>(pool_id) {
            return Some(vec![i.token0, i.token1]);
        }
        if let Some(i) = state.pool_slice::<degenbot_pools::V4PoolIdentity>(pool_id) {
            return Some(vec![i.pool_key.currency0, i.pool_key.currency1]);
        }
        if let Some(i) = state.pool_slice::<degenbot_pools::AerodromeV2PoolIdentity>(pool_id) {
            return Some(vec![i.token0, i.token1]);
        }
        if let Some(i) = state.pool_slice::<degenbot_pools::CurvePoolIdentity>(pool_id) {
            return Some(i.tokens.to_vec());
        }
        if let Some(i) = state.pool_slice::<degenbot_pools::BalancerWeightedPoolIdentity>(pool_id) {
            return Some(i.tokens.to_vec());
        }
        state
            .pool_slice::<degenbot_pools::BalancerStablePoolIdentity>(pool_id)
            .map(|i| i.tokens.to_vec())
    }

    /// The family-guarded registry-of-record identity for the multi-token
    /// families: `(pool_id, tokens)` — the id-only payload plus the token
    /// set the outcome's companion loop iterates (ADR-085 D5). `None` when
    /// the address is unregistered or the family differs from `want`.
    #[must_use]
    pub fn registered_family_identity(
        &self,
        addr: &Address,
        want: RegisteredPoolFamily,
    ) -> Option<(u64, Vec<Address>)> {
        let core = self.state_arc();
        let state = core.read_at(LockSite::Orchestrator);
        let (pool_id, family) = state.registered_pool_by_address(addr)?;
        if family != want {
            return None;
        }
        drop(state);
        let tokens = self.registered_pool_tokens(pool_id)?;
        Some((pool_id, tokens))
    }

    /// Assemble a V3 pool's tick map with the `Db → Chain` precedence
    /// (Decision 6 (B)) and normalize a hit into [`TickRow`] rows — the
    /// entry point the shell's `assemble_v3_tick_map` method drives with a
    /// tracked holder of the held read (`&dyn TickMapDb`; no `BotState` guard
    /// is held across the read, and the GIL release stays at the shell).
    ///
    /// # Errors
    /// [`TickMapAssemblyError`] from the Db or Chain arm (Decision 8 (A) —
    /// loud error over silent degrade).
    pub fn assemble_v3_tick_map(
        db: Option<&dyn degenbot_db::snapshot::TickMapDb>,
        address: Address,
        tick: i32,
        tick_spacing: i32,
        block: u64,
        chain: Option<&dyn TickWordSource>,
    ) -> Result<Option<(Vec<TickRow>, PoolTickCoverage)>, TickMapAssemblyError> {
        let hit = degenbot_substrate::tick_assembly::assemble_v3_tick_map(
            db,
            address,
            tick,
            tick_spacing,
            block,
            chain,
        )?;
        Ok(hit.map(|(ticks, coverage)| (tick_rows(&ticks), coverage)))
    }

    /// Assemble a V4 pool's tick map — the V4 twin of
    /// [`Self::assemble_v3_tick_map`] (the Chain arm targets the
    /// `StateView` contract, NOT the `PoolManager`).
    ///
    /// # Errors
    /// [`TickMapAssemblyError`] as the V3 twin.
    #[expect(clippy::too_many_arguments)]
    pub fn assemble_v4_tick_map(
        db: Option<&dyn degenbot_db::snapshot::TickMapDb>,
        pool_manager: Address,
        state_view: Address,
        pool_id: [u8; 32],
        tick: i32,
        tick_spacing: i32,
        block: u64,
        chain: Option<&dyn TickWordSource>,
    ) -> Result<Option<(Vec<TickRow>, PoolTickCoverage)>, TickMapAssemblyError> {
        let hit = degenbot_substrate::tick_assembly::assemble_v4_tick_map(
            db,
            pool_manager,
            state_view,
            pool_id,
            tick,
            tick_spacing,
            block,
            chain,
        )?;
        Ok(hit.map(|(ticks, coverage)| (tick_rows(&ticks), coverage)))
    }
}

#[cfg(test)]
mod tests {
    #![expect(clippy::unwrap_used, clippy::expect_used)]
    use super::*;
    use crate::bot_core::fixture_identity;
    use crate::bot_core::registration_ledger::BuildFailure;
    use alloy::primitives::aliases::U112;
    use degenbot_pools::V4PoolKey;
    use degenbot_pools::{
        DVariant, LendingRateStyle, MetapoolRateStyle, MetapoolUnderlyingStyle, SwapStyle,
        YDVariant, YVariant,
    };

    /// The V2 door request the fixtures register through.
    fn v2_request(address: Address, token0: Address, factory: Address) -> PoolRegistration {
        PoolRegistration::V2(Box::new(RegisterV2PoolParams {
            address,
            token0,
            token1: Address::from([0x02u8; 20]),
            reserve0: U112::from(1000),
            reserve1: U112::from(2000),
            fee_token0: fee_ratio(997, 1000),
            fee_token1: fee_ratio(997, 1000),
            factory,
            update_block: 10,
            variant: degenbot_uniswap::dex_identity::DexVariant::UniswapV2,
            deployer: Address::ZERO,
            init_hash: alloy::primitives::B256::ZERO,
            stable_swap: false,
        }))
    }

    /// The V3 door request the fixtures register through (the seeded variant
    /// carries `tick_data`; the empty map is the unseeded shape).
    fn v3_request(
        address: Address,
        tick_data: hashbrown::HashMap<i32, TickInfo>,
    ) -> PoolRegistration {
        PoolRegistration::V3(Box::new(RegisterV3PoolParams {
            address,
            token0: Address::from([0x01u8; 20]),
            token1: Address::from([0x02u8; 20]),
            fee: 3_000,
            tick_spacing: 60,
            factory: fixture_identity::V3_FACTORY,
            sqrt_price_x96: alloy::primitives::U256::from(1u128) << 96,
            liquidity: 1_000_000,
            tick: 0,
            tick_data,
            update_block: 100,
            coverage: PoolTickCoverage::Sparse,
            slot_layout: ConcentratedLiquiditySlotLayout::UniswapV3,
            ..Default::default()
        }))
    }

    /// Register a fixture V2 pool over `address` with `factory` (defaulting
    /// to a factory that is NOT in the shipped deployments JSON — the CREATE2
    /// verify is skipped, the manual/ad-hoc path).
    fn register_v2(
        bot: &Bot,
        address: Address,
        factory: Address,
    ) -> Result<RegisteredPool, RefusalKind> {
        bot.register(v2_request(address, Address::from([0x01u8; 20]), factory))
    }

    /// A factory no shipped row names.
    fn adhoc_factory() -> Address {
        Address::from([0x33u8; 20])
    }

    /// The shipped Uniswap V2 mainnet row and the CREATE2 address it derives for
    /// the fixture's pair: a registration the identity guard verifies.
    fn shipped_v2() -> (Address, Address) {
        (
            fixture_identity::v2_pool(Address::from([0x01u8; 20]), Address::from([0x02u8; 20])),
            fixture_identity::V2_FACTORY,
        )
    }

    /// The shipped Uniswap V3 mainnet row and the CREATE2 address it derives for
    /// the fixture's pair at the fixture fee.
    fn shipped_v3() -> (Address, Address) {
        (
            fixture_identity::v3_pool(
                Address::from([0x01u8; 20]),
                Address::from([0x02u8; 20]),
                3_000,
            ),
            fixture_identity::V3_FACTORY,
        )
    }

    /// The facade `register_v2_pool` resolves the deployer/init-hash, assembles
    /// the params, and registers under ONE core write — the shell only parsed
    /// args. A non-JSON factory skips the CREATE2 verify and registers.
    #[test]
    fn register_v2_pool_through_the_facade_registers_and_journals() {
        let bot = Bot::new(1);
        let (address, factory) = shipped_v2();
        let pool_id = register_v2(&bot, address, factory)
            .expect("the shipped row verifies")
            .pool_id();
        assert!(bot.has_pool(pool_id));
        assert_eq!(bot.pool_count(), 1);
        // The V2 genesis delta is journaled (the family contract).
        assert_eq!(bot.v2_journal_len(pool_id), 1);
    }

    /// A shipped `(chain, factory)` row enforces the CREATE2 address: a
    /// declared address that does not match the recomputed one is refused
    /// with the typed `Create2` arm BEFORE any registry write.
    #[test]
    fn register_v2_pool_refuses_a_create2_mismatch() {
        let bot = Bot::new(1);
        let factory = "0x5C69bEe701ef814a2B6a3EDD4B1652CB9cc5aA6f"
            .parse::<Address>()
            .unwrap();
        let err =
            register_v2(&bot, Address::from([0x99u8; 20]), factory).expect_err("CREATE2 mismatch");
        assert!(
            matches!(err, RefusalKind::IdentityMismatch { .. }),
            "{err:?}"
        );
        assert_eq!(bot.pool_count(), 0, "nothing registered on refusal");
    }

    /// Get-or-register, hit arm: a same-address + same-family + same-identity
    /// re-registration answers the EXISTING pool id and creates no second pool
    /// (the register entry is now the GET half too).
    #[test]
    fn register_v2_pool_get_or_register_returns_the_existing_id() {
        let bot = Bot::new(1);
        let (addr, factory) = shipped_v2();
        let first = register_v2(&bot, addr, factory).expect("first registration");
        let second = register_v2(&bot, addr, factory).expect("a same-identity re-registration");
        assert_eq!(first, second, "the existing handle answers");
        assert_eq!(bot.pool_count(), 1, "no second pool was created");
    }

    /// Get-or-register, wire-drift arm: a same-address + same-family entry with
    /// a DISAGREEING identity still refuses loudly with the typed
    /// `AlreadyRegistered`.
    #[test]
    fn register_v2_pool_same_address_different_identity_refuses_loudly() {
        let bot = Bot::new(1);
        let (addr, factory) = shipped_v2();
        register_v2(&bot, addr, factory).expect("first registration");
        // Same address, DIFFERENT token0 — the wire-drift class.
        let err = bot
            .register(v2_request(addr, Address::from([0x09u8; 20]), factory))
            .expect_err("a same-family identity mismatch is a loud refusal");
        assert!(
            matches!(
                err,
                RefusalKind::RegisterRefused {
                    reason: crate::bot_core::RegisterRefusal::AlreadyRegistered { .. },
                    ..
                }
            ),
            "{err:?}"
        );
        assert_eq!(bot.pool_count(), 1, "the conflict created nothing new");
    }

    /// Get-or-register, family-guard arm: an address registered under a
    /// DIFFERENT family is not an answer — the collision stays the loud typed
    /// refusal.
    #[test]
    fn register_v3_pool_on_a_registered_v2_address_refuses_the_family_collision() {
        let bot = Bot::new(1);
        let (addr, factory) = shipped_v2();
        register_v2(&bot, addr, factory).expect("first registration");
        let err = bot
            .register(v3_request(addr, hashbrown::HashMap::new()))
            .expect_err("a different-family address is not an answer");
        assert!(
            matches!(
                err,
                RefusalKind::RegisterRefused {
                    reason: crate::bot_core::RegisterRefusal::AlreadyRegistered { .. },
                    ..
                }
            ),
            "{err:?}"
        );
    }

    /// Get-or-register for the balance-vector families: a same-identity
    /// re-registration reuses the existing id instead of tripping the state
    /// insert's already-registered panic.
    #[test]
    fn register_curve_pool_get_or_register_reuses_the_existing_id() {
        let bot = Bot::new(1);
        let params = curve_params(Address::from([0x71u8; 20]));
        let first = bot
            .register(PoolRegistration::Curve(Box::new(params.clone())))
            .expect("curve registers")
            .pool_id();
        let second = bot
            .register(PoolRegistration::Curve(Box::new(params)))
            .expect("curve reuses")
            .pool_id();
        assert_eq!(first, second, "the existing Curve handle answers");
        assert_eq!(bot.pool_count(), 1, "no second Curve pool was created");
    }

    /// A minimal in-spec Curve params fixture (two coins, matching balances).
    fn curve_params(address: Address) -> RegisterCurvePoolParams {
        RegisterCurvePoolParams {
            address,
            tokens: vec![Address::from([0x01u8; 20]), Address::from([0x02u8; 20])],
            a_coefficient: 200,
            a_precision: 100,
            fee: 4_000_000,
            admin_fee: 0,
            rate_multipliers: vec![
                alloy::primitives::U256::from(1u8),
                alloy::primitives::U256::from(1u8),
            ],
            balances: vec![
                alloy::primitives::U256::from(1_000u64),
                alloy::primitives::U256::from(1_000u64),
            ],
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
        }
    }

    /// The facade `register_v3_pool` verifies, resolves deployer/init-hash,
    /// and registers with the seeded tick data inline (ADR-006 rolling-start
    /// race closure) — the shell only parsed args.
    #[test]
    fn register_v3_pool_through_the_facade_registers_seeded() {
        let bot = Bot::new(1);
        let mut tick_data = hashbrown::HashMap::new();
        tick_data.insert(
            0,
            TickInfo {
                liquidity_gross: alloy::primitives::U128::from(1_000u64),
                liquidity_net: 10,
                block: 99,
            },
        );
        let (address, _) = shipped_v3();
        let pool_id = bot
            .register(v3_request(address, tick_data))
            .expect("the shipped row verifies")
            .pool_id();
        assert!(bot.has_pool(pool_id));
    }

    /// The registry-of-record payload shaping matches the registered entry:
    /// checksummed identity + family/variant strings, `None` off-family or
    /// unregistered (the pre-check contract the single-flight peers rely on).
    #[test]
    fn registered_v2_v3_payloads_shape_the_registered_identity() {
        let bot = Bot::new(1);
        let (v2_addr, v2_factory) = shipped_v2();
        let v2_id = register_v2(&bot, v2_addr, v2_factory)
            .expect("test setup: V2 registration")
            .pool_id();
        let (v3_addr, _) = shipped_v3();
        let v3_id = bot
            .register(v3_request(v3_addr, hashbrown::HashMap::new()))
            .expect("test setup: V3 registration")
            .pool_id();

        let (pid, t0, t1, addr, variant) = bot
            .registered_v2_payload(&v2_addr)
            .expect("registered V2 answers its payload");
        assert_eq!(pid, v2_id);
        assert_eq!(
            t0.to_lowercase(),
            "0x0101010101010101010101010101010101010101"
        );
        assert_eq!(
            t1.to_lowercase(),
            "0x0202020202020202020202020202020202020202"
        );
        assert_eq!(addr.to_lowercase(), format!("{v2_addr}").to_lowercase());
        assert_eq!(variant, "uniswap-v2");

        // Wrong family: a V2 address answers None on the V3 read.
        // (kept below; the family identity read shares the guard)
        assert!(bot.registered_v3_payload(&v2_addr, 1).is_none());
        assert!(bot.registered_v2_payload(&v3_addr).is_none());
        assert!(bot
            .registered_v2_payload(&Address::from([0xEE; 20]))
            .is_none());

        // The V3 family string is the shipped row's DEX label; the builder's
        // "uniswap-v3" fallback is reserved for a factory no row names.
        let (pid3, .., family) = bot
            .registered_v3_payload(&v3_addr, 1)
            .expect("registered V3 answers its payload");
        assert_eq!(pid3, v3_id);
        assert_eq!(family, "uniswap");
    }

    /// `registered_family_pool_id` answers only the wanted family — the
    /// Aerodrome/Balancer build pre-check contract.
    #[test]
    fn registered_family_pool_id_checks_the_family() {
        let bot = Bot::new(fixture_identity::BASE_CHAIN_ID);
        let token0 = Address::from([0x01u8; 20]);
        let token1 = Address::from([0x02u8; 20]);
        let addr = fixture_identity::aerodrome_v2_pool(token0, token1, false);
        let pool_id = bot
            .register(PoolRegistration::AerodromeV2(Box::new(
                RegisterAerodromeV2PoolParams {
                    address: addr,
                    token0,
                    token1,
                    factory: fixture_identity::AERODROME_V2_FACTORY,
                    variant: degenbot_uniswap::dex_identity::DexVariant::AerodromeV2Volatile,
                    stable: false,
                    fee: fee_fraction(30, 10_000),
                    token0_decimals: 18,
                    token1_decimals: 18,
                    reserve0: U112::from(1000),
                    reserve1: U112::from(2000),
                    update_block: 10,
                },
            )))
            .expect("the shipped Aerodrome row verifies")
            .pool_id();
        let (family_pool_id, tokens) = bot
            .registered_family_identity(&addr, RegisteredPoolFamily::AerodromeV2)
            .expect("the wanted family answers its identity");
        assert_eq!(family_pool_id, pool_id);
        assert_eq!(tokens.len(), 2, "the pair rides the identity read");
        assert_eq!(
            bot.registered_family_identity(&addr, RegisteredPoolFamily::BalancerWeighted),
            None,
            "wrong family answers None"
        );
    }

    /// F1: a REAL dynamic-fee pool (`fee == 0x0080_0000`, the upstream
    /// sentinel) REGISTERS — the sentinel is a flag, not a fee to refuse. The
    /// retained `DynamicFee` vocabulary (kept for the `PyO3` boundary and the
    /// ledger's census) still classifies as the uncounted admission skip it
    /// always was; the encoder-limit arm keeps its own COUNTED
    /// `build-v4-refused` census, so the two arms stay distinct.
    #[test]
    fn the_dynamic_fee_sentinel_registers_and_the_retained_vocabulary_classifies() {
        use crate::bot_core::registration_ledger::{
            BuildRefusal, OutcomeLabel, PipelineReport, RegistrationOutcome,
            RegistrationUnitOutcome,
        };

        // The literal sentinel (never the constant) so this test cannot pass
        // by the constant moving with it.
        Bot::new(8453)
            .register(PoolRegistration::V4(Box::new(v4_params(
                Address::from([0x52u8; 20]),
                [0xE1u8; 32],
                0x0080_0000,
                Address::ZERO,
            ))))
            .expect("the real dynamic-fee sentinel registers (F1)");

        // The vocabulary's own classification is unchanged — nothing raises it
        // on the registration path any more, but the boundary mapping (the PyO3
        // exception + the ledger census) still answers.
        let failure = BuildFailure::DynamicFee;
        let refusal =
            BuildRefusal::classify(&failure, degenbot_pathfinding::graph::PoolKind::V4, None);
        assert_eq!(refusal.outcome, RegistrationOutcome::V4DynamicFeeRejected);
        assert!(refusal.stable, "an immutable pool fact is stable");
        assert!(
            !refusal.counts_as_skip,
            "admission refusals carry their own counter"
        );

        let mut report = PipelineReport::default();
        report.absorb(&RegistrationUnitOutcome::Skip {
            label: OutcomeLabel::Vocabulary(refusal.outcome),
            counts_as_skip: refusal.counts_as_skip,
            detail: refusal.detail,
        });
        assert_eq!(report.v4_dynamic_fee_rejected, 1);
        assert_eq!(report.uncounted_skip_count, 1);
        assert_eq!(report.skip_count, 0, "not the encoder-limit build-skip arm");

        // The encoder-limit arm is untouched: a static high fee still folds as
        // a COUNTED build skip under its own tag.
        let high = BuildRefusal::classify(
            &BuildFailure::HighFee,
            degenbot_pathfinding::graph::PoolKind::V4,
            None,
        );
        report.absorb(&RegistrationUnitOutcome::Skip {
            label: OutcomeLabel::Vocabulary(high.outcome),
            counts_as_skip: high.counts_as_skip,
            detail: high.detail,
        });
        assert_eq!(report.skip_count, 1);
        assert_eq!(report.skip_reasons["build-v4-refused"], 1);
        assert_eq!(report.v4_dynamic_fee_rejected, 1, "the arms stay distinct");
    }

    /// The facade `register_token` / `register_v4_state_view` /
    /// `unregister_pool` are the same lock-inside-core writes the shell
    /// performed, with the V2/V3 address-keyed unregister contract.
    #[test]
    fn token_state_view_and_unregister_write_through_the_facade() {
        let bot = Bot::new(1);
        let token = Address::from([0x77u8; 20]);
        bot.register_token(token, "T".to_string(), "T".to_string(), 18, 1);
        assert!(bot.has_token(&token));

        let pm = Address::from([0x50u8; 20]);
        let sv = Address::from([0x60u8; 20]);
        bot.register_state_view(pm, sv);

        let (v2_addr, v2_factory) = shipped_v2();
        let pool_id = register_v2(&bot, v2_addr, v2_factory)
            .expect("test setup: V2 registration")
            .pool_id();
        assert!(
            bot.unregister_pool(PoolLookup::from_address(v2_addr)),
            "a registered pool unregisters"
        );
        assert!(!bot.has_pool(pool_id));
        assert!(
            !bot.unregister_pool(PoolLookup::from_address(v2_addr)),
            "an unregistered address is a silent no-op"
        );
    }

    /// The Curve/Balancer registration facades are the same lock-inside-core
    /// inserts (the shell assembles the params; the facade owns the write).
    #[test]
    fn curve_and_balancer_facades_register_under_one_core_write() {
        let bot = Bot::new(1);
        let curve_id = bot
            .register(PoolRegistration::Curve(Box::new(RegisterCurvePoolParams {
                address: Address::from([0x71u8; 20]),
                tokens: vec![Address::from([0x01u8; 20]), Address::from([0x02u8; 20])],
                a_coefficient: 200,
                a_precision: 100,
                fee: 4_000_000,
                admin_fee: 0,
                rate_multipliers: vec![
                    alloy::primitives::U256::from(1u8),
                    alloy::primitives::U256::from(1u8),
                ],
                balances: vec![
                    alloy::primitives::U256::from(1_000u64),
                    alloy::primitives::U256::from(1_000u64),
                ],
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
            })))
            .expect("curve registers")
            .pool_id();
        assert!(bot.has_pool(curve_id));

        let weighted_id = bot
            .register(PoolRegistration::BalancerWeighted(Box::new(
                RegisterBalancerWeightedPoolParams {
                    address: Address::from([0x72u8; 20]),
                    vault: Address::from([0xBAu8; 20]),
                    pool_id: [0x07u8; 32],
                    tokens: vec![Address::from([0x01u8; 20]), Address::from([0x02u8; 20])],
                    weights: vec![
                        alloy::primitives::U256::from(1u8),
                        alloy::primitives::U256::from(1u8),
                    ],
                    scaling_factors: vec![
                        alloy::primitives::U256::from(1u8),
                        alloy::primitives::U256::from(1u8),
                    ],
                    swap_fee: 0,
                    pow_version: 1,
                    balances: vec![
                        alloy::primitives::U256::from(1_000u64),
                        alloy::primitives::U256::from(1_000u64),
                    ],
                    update_block: 5,
                },
            )))
            .expect("weighted registers")
            .pool_id();
        assert!(bot.has_pool(weighted_id));

        let stable_id = bot
            .register(PoolRegistration::BalancerStable(Box::new(
                RegisterBalancerStablePoolParams {
                    address: Address::from([0x73u8; 20]),
                    vault: Address::from([0xBAu8; 20]),
                    pool_id: [0x08u8; 32],
                    tokens: vec![Address::from([0x01u8; 20]), Address::from([0x02u8; 20])],
                    amp: 100,
                    scaling_factors: vec![
                        alloy::primitives::U256::from(1u8),
                        alloy::primitives::U256::from(1u8),
                    ],
                    swap_fee: 0,
                    bpt_idx: None,
                    invariant_version: 1,
                    balances: vec![
                        alloy::primitives::U256::from(1_000u64),
                        alloy::primitives::U256::from(1_000u64),
                    ],
                    update_block: 5,
                    rate_provider: None,
                },
            )))
            .expect("stable registers")
            .pool_id();
        assert!(bot.has_pool(stable_id));
    }

    /// `resolve_v4_identity` requires an attached `ConstructionIo` — the
    /// typed `NoConstructionIo` arm the shell maps to its historical
    /// "<method>: no `ConstructionIo` attached" `RuntimeError` — the V4
    /// twin retired with the identity-verb fold (the door's io requirement
    /// is pinned at the seam's V4 flight test).
    /// The assemble entry points keep the Db→Chain precedence contract: with
    /// no Db handle and no Chain transport, a miss is `Ok(None)` (the
    /// cold-start path the shell's `None` return preserves).
    #[test]
    fn assemble_tick_maps_miss_without_db_or_chain() {
        let v3 = Bot::assemble_v3_tick_map(None, Address::from([0x22u8; 20]), 0, 10, 0, None)
            .expect("a miss is not an error");
        assert!(v3.is_none(), "cold-start (no Db, no Chain) → miss");

        let v4 = Bot::assemble_v4_tick_map(
            None,
            Address::from([0xBBu8; 20]),
            Address::from([0x7Fu8; 20]),
            [0xCCu8; 32],
            0,
            10,
            0,
            None,
        )
        .expect("a miss is not an error");
        assert!(v4.is_none());
    }

    /// The row-normalization half of the shell's `build_tick_rows_py`:
    /// `TickInfo` narrows to the `(tick, gross: u128, net: i128, block: u64)`
    /// dict rows in the map's own iteration order.
    #[test]
    fn tick_rows_normalize_tickinfo() {
        let mut ticks = hashbrown::HashMap::new();
        ticks.insert(
            10,
            TickInfo {
                liquidity_gross: alloy::primitives::U128::from(5u64),
                liquidity_net: -3,
                block: 7,
            },
        );
        ticks.insert(
            -20,
            TickInfo {
                liquidity_gross: alloy::primitives::U128::MAX,
                liquidity_net: 0,
                block: 0,
            },
        );
        let rows = super::tick_rows(&ticks);
        assert_eq!(rows.len(), 2);
        for (tick, gross, net, block) in rows {
            if tick == 10 {
                assert_eq!((gross, net, block), (5u128, -3i128, 7u64));
            } else {
                assert_eq!(tick, -20, "unexpected tick {tick}");
                assert_eq!(gross, alloy::primitives::U128::MAX.to::<u128>());
                assert_eq!((net, block), (0i128, 0u64));
            }
        }
    }

    /// The intake rendering of an unparseable address.
    #[expect(clippy::panic)] // the malformed-input invariant is by construction; the test helper asserts it loudly
    fn malformed_detail(err: &RefusalKind) -> String {
        match err {
            RefusalKind::MalformedInput { detail, .. } => detail.clone(),
            other => panic!("an unparseable entry is malformed input: {other:?}"),
        }
    }

    /// The string-list address parse keeps the shell's historical message
    /// vocabulary byte-identically (`Invalid address '<input>': <source>`).
    #[test]
    fn parse_address_list_keeps_the_historical_message_vocabulary() {
        let parsed =
            super::parse_address_list(&["0x0101010101010101010101010101010101010101".to_string()])
                .expect("a valid list parses");
        assert_eq!(parsed, vec![Address::from([0x01u8; 20])]);

        let err = super::parse_address_list(&["zz".to_string()]).expect_err("invalid entry");
        let message = malformed_detail(&err);
        assert!(
            message.starts_with("Invalid address 'zz': "),
            "historical vocabulary preserved: {message}"
        );
        let single = super::parse_address_str("zz").expect_err("invalid single");
        assert_eq!(malformed_detail(&single), message);
    }

    /// A V4 registration fixture: pool key over the fixture tokens with the
    /// given fee and hook.
    fn v4_params(pm: Address, pid: [u8; 32], fee: u32, hook: Address) -> RegisterV4PoolParams {
        RegisterV4PoolParams {
            pool_manager: pm,
            pool_id: pid,
            pool_key: V4PoolKey {
                currency0: Address::from([0x01u8; 20]),
                currency1: Address::from([0x02u8; 20]),
                fee,
                tick_spacing: 60,
                hooks: hook,
            },
            state_view: Address::ZERO,
            protocol_fee: 0,
            sqrt_price_x96: alloy::primitives::U256::from(1u128) << 96,
            liquidity: 1_000_000,
            tick: 0,
            tick_data: hashbrown::HashMap::new(),
            update_block: 100,
            tick_data_block: None,
            coverage: PoolTickCoverage::Sparse,
            fetcher: None,
            known_bitmap_words: Vec::new(),
        }
    }

    // --- the init-hash admission boundary --------------------------------

    /// BSC: no `deployments.json` row names any of its factories, so every
    /// `(56, factory)` is an unmeasured deployment identity.
    const BSC: u64 = 56;

    /// The chain-56 boundary refuses: an unshipped factory has no measured
    /// CREATE2 init hash, so the register entry stores nothing rather than
    /// carrying the Uniswap mainnet default onto a foreign chain.
    #[test]
    #[expect(clippy::panic)] // the refusal shape is the assertion; a wrong arm must stop the test loudly
    fn register_v2_refuses_an_unverifiable_identity_off_mainnet() {
        let bot = Bot::new(BSC);
        let err = register_v2(&bot, Address::from([0x11u8; 20]), adhoc_factory())
            .expect_err("chain 56 has no shipped row for this factory");
        let detail = match err {
            RefusalKind::IdentityMismatch {
                shape:
                    crate::bot_core::IdentityMismatchShape::Unverifiable {
                        chain_id,
                        factory,
                        detail,
                    },
                ..
            } => {
                assert_eq!(chain_id, BSC);
                assert_eq!(factory, adhoc_factory());
                detail
            }
            other => panic!("expected the unverifiable-identity refusal, got {other:?}"),
        };
        assert!(
            detail.contains("56"),
            "the refusal names the chain: {detail}"
        );
        assert_eq!(bot.pool_count(), 0, "nothing registered on refusal");
    }

    /// The V3 twin of the chain-56 refusal.
    #[test]
    fn register_v3_refuses_an_unverifiable_identity_off_mainnet() {
        let bot = Bot::new(BSC);
        let err = bot
            .register(v3_request(
                Address::from([0x11u8; 20]),
                hashbrown::HashMap::new(),
            ))
            .expect_err("chain 56 has no shipped row for the V3 factory");
        assert!(
            matches!(
                err,
                RefusalKind::IdentityMismatch {
                    shape: crate::bot_core::IdentityMismatchShape::Unverifiable {
                        chain_id: BSC,
                        ..
                    },
                    ..
                }
            ),
            "{err:?}"
        );
        assert_eq!(bot.pool_count(), 0, "nothing registered on refusal");
    }

    /// The other direction of the same policy: on mainnet and on the offline
    /// placeholder the documented Uniswap mainnet default IS admitted for an
    /// ad-hoc factory, and the request's carried (zeroed) value is overwritten
    /// by the resolution. The identity is ASSUMED, never verified.
    #[test]
    fn register_v2_adhoc_stores_the_admitted_mainnet_default_on_both_admitted_chains() {
        for chain_id in [1, degenbot_uniswap::deployments::PLACEHOLDER_CHAIN_ID] {
            let bot = Bot::new(chain_id);
            let pool_id = register_v2(&bot, Address::from([0x11u8; 20]), adhoc_factory())
                .expect("the ad-hoc path registers on an admitted chain")
                .pool_id();
            let core = bot.state_arc();
            let state = core.read_at(LockSite::Core);
            let identity = state
                .pool_slice::<degenbot_pools::V2PoolIdentity>(pool_id)
                .expect("the V2 identity is registered");
            assert_eq!(
                identity.init_hash,
                degenbot_uniswap::deployments::UNISWAP_V2_MAINNET_INIT_HASH,
                "chain {chain_id}"
            );
            assert_eq!(identity.deployer, adhoc_factory(), "chain {chain_id}");
        }
    }

    /// The V3 twin: the same two chains admit the V3 mainnet default for an
    /// ad-hoc factory, and the registered identity carries it as ASSUMED.
    #[test]
    #[expect(clippy::panic)] // the fixture's request shape is an assertion; a wrong arm must stop the test loudly
    fn register_v3_adhoc_stores_the_admitted_mainnet_default_on_both_admitted_chains() {
        for chain_id in [1, degenbot_uniswap::deployments::PLACEHOLDER_CHAIN_ID] {
            let bot = Bot::new(chain_id);
            let mut params =
                match v3_request(Address::from([0x11u8; 20]), hashbrown::HashMap::new()) {
                    PoolRegistration::V3(params) => params,
                    other => panic!("the fixture builds a V3 request: {other:?}"),
                };
            params.factory = adhoc_factory();
            let pool_id = bot
                .register(PoolRegistration::V3(params))
                .expect("the ad-hoc path registers on an admitted chain")
                .pool_id();
            let core = bot.state_arc();
            let state = core.read_at(LockSite::Core);
            let identity = state
                .pool_slice::<degenbot_pools::V3PoolIdentity>(pool_id)
                .expect("the V3 identity is registered");
            assert_eq!(
                identity.init_hash,
                degenbot_uniswap::deployments::UNISWAP_V3_MAINNET_INIT_HASH,
                "chain {chain_id}"
            );
        }
    }

    /// The documented ad-hoc door, end to end at the consumer: an unshipped V2
    /// factory on an admitted chain REGISTERS, the guard names the identity
    /// ASSUMED, and the authority a consumer asks still says NOT verified — the
    /// distinction survives as a fact, not as a success value.
    #[test]
    fn register_v2_adhoc_registers_an_assumed_identity_that_nothing_claims_verified() {
        let bot = Bot::new(1);
        let factory = adhoc_factory();
        let address = Address::from([0x11u8; 20]);
        let registered = register_v2(&bot, address, factory)
            .expect("the documented ad-hoc door registers on an admitted chain");
        let standing = crate::bot_core::pool_builder::parity::verify_v2_create2(
            1,
            factory,
            address,
            Address::from([0x01u8; 20]),
            Address::from([0x02u8; 20]),
        )
        .expect("the ad-hoc declaration is admitted");
        assert!(standing.is_assumed(), "the ad-hoc identity is ASSUMED");
        assert!(
            !degenbot_uniswap::deployments::resolve_v2_init_hash(1, factory).is_verified(),
            "nothing claims the assumed identity was verified"
        );
        let core = bot.state_arc();
        let state = core.read_at(LockSite::Core);
        let identity = state
            .pool_slice::<degenbot_pools::V2PoolIdentity>(registered.pool_id())
            .expect("the V2 identity is registered");
        assert_eq!(
            identity.init_hash,
            degenbot_uniswap::deployments::UNISWAP_V2_MAINNET_INIT_HASH,
            "the stored hash is the ASSUMED mainnet default"
        );
    }

    /// The standing the register path minted reaches the caller: an ad-hoc V2
    /// registration on an admitted chain answers ASSUMED alongside the pool id,
    /// and a shipped row's registration answers VERIFIED. Dropping it at the
    /// verb is what left a Python operator unable to tell the two apart.
    #[test]
    fn register_answers_the_identity_standing_it_minted() {
        let bot = Bot::new(1);
        let assumed = register_v2(&bot, Address::from([0x11u8; 20]), adhoc_factory())
            .expect("the ad-hoc door registers on an admitted chain");
        assert!(
            assumed.standing().is_some_and(IdentityStanding::is_assumed),
            "an unshipped factory's identity is ASSUMED: {assumed:?}"
        );

        let (address, factory) = shipped_v2();
        let verified = register_v2(&bot, address, factory).expect("the shipped row verifies");
        assert!(
            verified
                .standing()
                .is_some_and(IdentityStanding::is_verified),
            "a shipped row's measured derivation is VERIFIED: {verified:?}"
        );
    }

    /// The offline placeholder is the one scope a synthetic clone identity is
    /// admitted on either: the shipping row is what names the implementation to
    /// clone, so an unshipped pair has nothing to derive a clone address from
    /// and no assumed value can stand in for that measurement. The offline
    /// placeholder is not a carve-out — a clone identity there is as
    /// unmeasurable as on mainnet.
    #[test]
    #[expect(clippy::panic)] // the refusal shape is the assertion; a wrong arm must stop the test loudly
    fn register_aerodrome_adhoc_refuses_on_the_offline_placeholder() {
        let bot = Bot::new(degenbot_uniswap::deployments::PLACEHOLDER_CHAIN_ID);
        let factory = adhoc_factory();
        let err = bot
            .register(aerodrome_request(Address::from([0xd1u8; 20]), factory))
            .expect_err("the placeholder admits no synthetic clone identity");
        match err {
            RefusalKind::IdentityMismatch {
                shape:
                    crate::bot_core::IdentityMismatchShape::Unverifiable {
                        chain_id,
                        factory: refused,
                        ..
                    },
                ..
            } => {
                assert_eq!(
                    chain_id,
                    degenbot_uniswap::deployments::PLACEHOLDER_CHAIN_ID
                );
                assert_eq!(refused, factory);
            }
            other => panic!("expected the unverifiable-identity refusal, got {other:?}"),
        }
        assert_eq!(bot.pool_count(), 0, "nothing registered on the refusal");
    }

    /// The Aerodrome registration fixture: the volatile variant at an arbitrary
    /// declared address over `factory`.
    fn aerodrome_request(address: Address, factory: Address) -> PoolRegistration {
        PoolRegistration::AerodromeV2(Box::new(RegisterAerodromeV2PoolParams {
            address,
            token0: Address::from([0x01u8; 20]),
            token1: Address::from([0x02u8; 20]),
            factory,
            variant: degenbot_uniswap::dex_identity::DexVariant::AerodromeV2Volatile,
            stable: false,
            fee: fee_fraction(30, 10_000),
            token0_decimals: 18,
            token1_decimals: 18,
            reserve0: U112::from(1000),
            reserve1: U112::from(2000),
            update_block: 10,
        }))
    }

    /// The chain-1 Aerodrome bypass: an unshipped factory plus an arbitrary
    /// address was ADMITTED as an assumed identity on a real network. The clone
    /// families have no assumed derivation — no shipped row names an
    /// implementation to clone, never mind an assumed one — so the registration
    /// is refused before the registry write.
    #[test]
    #[expect(clippy::panic)] // the refusal shape is the assertion; a wrong arm must stop the test loudly
    fn register_aerodrome_refuses_an_unshipped_factory_on_mainnet() {
        let bot = Bot::new(1);
        let factory = adhoc_factory();
        let err = bot
            .register(aerodrome_request(Address::from([0xd1u8; 20]), factory))
            .expect_err("an unshipped Aerodrome factory has no assumed clone derivation");
        match err {
            RefusalKind::IdentityMismatch {
                shape:
                    crate::bot_core::IdentityMismatchShape::Unverifiable {
                        chain_id,
                        factory: refused,
                        detail,
                    },
                ..
            } => {
                assert_eq!(chain_id, 1);
                assert_eq!(refused, factory);
                assert!(
                    detail.contains("no shipped deployment row"),
                    "the refusal names what is missing: {detail}"
                );
            }
            other => panic!("expected the unverifiable-identity refusal, got {other:?}"),
        }
        assert_eq!(bot.pool_count(), 0, "nothing registered on the refusal");
    }
}
