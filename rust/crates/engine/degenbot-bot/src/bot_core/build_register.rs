//! The build cluster on the `Bot` facade. Moved from the `PyO3` shell
//! (`degenbot-python/src/bot/mod.rs`): the shell keeps only arg parsing +
//! `PyErr` mapping + the single-flight claim, while the construction-io
//! fetch, the builder run on the shared runtime, the identity shaping, the
//! `BotState` registration write, and the `degenbot.pool.register`
//! telemetry span live here so the standalone-Rust path gets the same
//! builds.
//!
//! Invariants:
//! - each build door takes a [`BuildDoorScope`] and runs the WHOLE
//!   build+register scope (construction I/O, the shared-runtime `block_on`, and
//!   the `BotState` guard) inside `scope.detached` — the Python shell implements
//!   the scope with `py.detach`, standalone Rust with [`StandaloneBuildScope`],
//!   so the GIL-release boundary lives in the door rather than caller prose.
//! - the token build doors answer an already-registered address from the
//!   registry of record BEFORE any construction I/O or metadata read.
//! - The historical Python error surfaces stay at the shell: the methods
//!   return typed errors carrying exactly the facts the shell's messages
//!   interpolate (the method prefix stays at the shell, which owns the
//!   pymethod name).

use std::sync::Arc;

use alloy::primitives::{Address, U256};
use degenbot_substrate::state_lock::LockSite;

use super::bot::Bot;
use super::construction_io::ConstructionIo;
use super::pool_builder::builder;
use super::pool_builder::construction_door::PoolConstruction;
use super::pool_builder::route;
use super::pool_ops::{
    make_exact_in_request, make_exact_out_request, tokens_in_from_read, tokens_out_from_read,
    SwapOpError,
};
use super::registration_ledger::{RefusalKind, RegistrationPhase};
#[cfg(test)]
use degenbot_core::fee::fee_ratio;
use degenbot_pools::{BuildFailure, RegisteredPoolFamily};

/// The host-lock boundary for the build-and-register doors.
///
/// The Python shell implements this with `py.detach`, so the whole build
/// (construction I/O, the runtime `block_on`, and the `BotState` guard) runs
/// with the GIL released; the standalone Rust path uses
/// [`StandaloneBuildScope`] (no host lock). A build door cannot be invoked
/// without choosing a scope, so GIL-release correctness is no longer caller
/// prose.
pub trait BuildDoorScope {
    /// Run `work` with the host lock released.
    fn detached<R: Send>(&self, work: impl FnOnce() -> R + Send) -> R;
}

/// The standalone-Rust scope: there is no host interpreter lock to release.
#[derive(Debug, Clone, Copy, Default)]
pub struct StandaloneBuildScope;

impl StandaloneBuildScope {
    /// A standalone scope value.
    #[must_use]
    pub const fn new() -> Self {
        Self
    }
}

impl BuildDoorScope for StandaloneBuildScope {
    fn detached<R: Send>(&self, work: impl FnOnce() -> R + Send) -> R {
        work()
    }
}

// The facade calc ops share the pool-handle cluster's typed failure
// ([`SwapOpError`]) and its request/`SwapRead`→result logic, so the facade and
// a `PyLiquidityPool` handle cannot diverge on which read outcomes are
// refusals versus a computed zero. There is no separate facade error
// vocabulary.

/// The refusal a token build makes when its `decimals()` read answered nothing.
///
/// A registered token's decimals is CONSUMED as a measurement — it is the
/// scale factor a stable pool's invariant multiplies by and a swap's amounts
/// are converted with — so the registry of record has no truthful stand-in for
/// an unread value. The failure is I/O-derived (a re-read can answer), so it
/// classifies as transient and is never memoized as a token fact.
fn unresolved_decimals_refusal(address: Address) -> RefusalKind {
    RefusalKind::BuildRefused {
        family: None,
        phase: RegistrationPhase::Build,
        failure: BuildFailure::Transient(format!(
            "token {address}: no read answered decimals() — refusing to register a scale factor it never measured"
        )),
    }
}

impl Bot {
    /// The attached `ConstructionIo`, or the typed no-io refusal at the
    /// named family (the shell formats the pymethod-prefixed message).
    fn construction_io_required(
        &self,
        family: Option<RegisteredPoolFamily>,
    ) -> Result<Arc<ConstructionIo>, RefusalKind> {
        self.construction_io_arc()
            .ok_or_else(|| RefusalKind::missing_construction_io(family, RegistrationPhase::Build))
    }

    /// The registry-of-record answer for an already-registered token: the
    /// get-or-register pre-check that answers BEFORE any RPC, so a repeated
    /// build of the same address issues no metadata reads.
    fn registered_token_metadata(&self, address: Address) -> Option<(String, String, u8)> {
        self.state_arc()
            .read_at(LockSite::Orchestrator)
            .token_entry(&address)
            .map(|entry| (entry.name.clone(), entry.symbol.clone(), entry.decimals))
    }

    /// Build + register a Curve `StableSwap` pool (the full detection
    /// choreography — coins + balances, `A`/`fee`/`admin_fee`, A-ramping,
    /// lending, crypto params, `lp_token`, metapool base + underlying coins,
    /// ERC20 decimals — registered with a Rust-native
    /// `RpcCurveDataProvider`).
    ///
    /// # Errors
    /// [`RefusalKind::MissingConstructionIo`] / [`RefusalKind::BuildRefused`].
    pub fn build_and_register_curve_pool<S: BuildDoorScope + ?Sized>(
        &self,
        scope: &S,
        address: Address,
        registry_addresses: &[Address],
        block: Option<u64>,
    ) -> Result<u64, RefusalKind> {
        scope.detached(|| {
            let io = self.construction_io_required(None)?;
            let constructed = degenbot_core::runtime::get_runtime()
                .block_on(self.construct_pool(
                    &route::ConstructionRoute::generic_only(),
                    PoolConstruction::Curve {
                        address,
                        registries: registry_addresses.to_vec(),
                    },
                    &io,
                    block,
                ))
                .into_result()
                .map_err(|refusal| {
                    RefusalKind::from_construction_refusal(
                        &refusal,
                        Some(RegisteredPoolFamily::Curve),
                    )
                })?;
            Ok(constructed.pool_id)
        })
    }

    /// Build + register an ERC-20 token: `builder::build_erc20_metadata`
    /// resolves `name`/`symbol`/`decimals` (DB row → on-chain batched read →
    /// alternate-prototype fallback, with a DB write-back), then the token
    /// registers into `BotState.tokens` exactly like
    /// [`Self::register_token`]. Returns `(name, symbol, decimals)`; the handle
    /// construction stays at the shell.
    ///
    /// A token whose `decimals` no read answered is REFUSED: the registry of
    /// record carries decimals as a measurement, so there is no stand-in for
    /// it (see [`builder::ResolvedMetadata::registry_triple`]).
    ///
    /// # Errors
    /// [`RefusalKind::MissingConstructionIo`] / [`RefusalKind::BuildRefused`].
    pub fn build_and_register_erc20_token<S: BuildDoorScope + ?Sized>(
        &self,
        scope: &S,
        chain_id: u64,
        address: Address,
        block: Option<u64>,
    ) -> Result<(String, String, u8), RefusalKind> {
        scope.detached(|| {
            // Get-or-register BEFORE I/O: an already-registered token answers its
            // existing registry row without requiring construction I/O or issuing
            // any metadata read.
            if let Some(existing) = self.registered_token_metadata(address) {
                return Ok(existing);
            }
            let io = self.construction_io_required(None)?;
            #[expect(clippy::cast_possible_wrap)] // ids are small; core signature is i64
            let resolved = degenbot_core::runtime::get_runtime()
                .block_on(builder::build_erc20_metadata(
                    &io,
                    chain_id as i64,
                    address,
                    block,
                ))
                .map_err(|err| {
                    RefusalKind::from_builder_error(&err, None, RegistrationPhase::Build)
                })?;
            let (name, symbol, decimals) = resolved
                .registry_triple()
                .ok_or_else(|| unresolved_decimals_refusal(address))?;
            self.state_arc()
                .write_at(LockSite::Orchestrator)
                .register_token(address, name.clone(), symbol.clone(), decimals, chain_id);
            Ok((name, symbol, decimals))
        })
    }

    /// Build + register MANY ERC-20 tokens: the batch call shape over the
    /// same per-token core as [`Self::build_and_register_erc20_token`] —
    /// one result per input address, in input order, with each token's
    /// DB-first resolution, fallback, write-back, and registration completing
    /// independently. A token that refuses is a failure of that entry alone
    /// (no all-or-nothing abort: the successfully built tokens stay
    /// registered). Duplicate addresses get-or-create like the single shape.
    ///
    /// # Errors
    ///
    /// Per token: [`RefusalKind::MissingConstructionIo`] (reported on every
    /// entry when no I/O is attached) or [`RefusalKind::BuildRefused`].
    pub fn build_and_register_erc20_tokens<S: BuildDoorScope + ?Sized>(
        &self,
        scope: &S,
        chain_id: u64,
        addresses: &[Address],
        block: Option<u64>,
    ) -> Vec<Result<(String, String, u8), RefusalKind>> {
        scope.detached(|| {
            // Get-or-register BEFORE I/O: already-registered addresses answer their
            // existing row, and only the missing unique addresses reach the builder.
            let existing: Vec<Option<(String, String, u8)>> = addresses
                .iter()
                .map(|&address| self.registered_token_metadata(address))
                .collect();
            let mut missing: Vec<Address> = Vec::new();
            for (&address, row) in addresses.iter().zip(&existing) {
                if row.is_none() && !missing.contains(&address) {
                    missing.push(address);
                }
            }
            if !missing.is_empty() {
                let io = match self.construction_io_required(None) {
                    Ok(io) => io,
                    Err(kind) => {
                        return addresses
                            .iter()
                            .zip(existing)
                            .map(|(_, row)| row.map_or_else(|| Err(kind.clone()), Ok))
                            .collect();
                    }
                };
                #[expect(clippy::cast_possible_wrap)] // ids are small; core signature is i64
                let results = degenbot_core::runtime::get_runtime().block_on(
                    builder::build_erc20_metadata_batch(&io, chain_id as i64, &missing, block),
                );
                let mut built: std::collections::HashMap<
                    Address,
                    Result<(String, String, u8), RefusalKind>,
                > = std::collections::HashMap::new();
                for (&address, result) in missing.iter().zip(results) {
                    let outcome = result
                        .map_err(|err| {
                            RefusalKind::from_builder_error(&err, None, RegistrationPhase::Build)
                        })
                        .and_then(|resolved| {
                            let (name, symbol, decimals) = resolved
                                .registry_triple()
                                .ok_or_else(|| unresolved_decimals_refusal(address))?;
                            self.state_arc()
                                .write_at(LockSite::Orchestrator)
                                .register_token(
                                    address,
                                    name.clone(),
                                    symbol.clone(),
                                    decimals,
                                    chain_id,
                                );
                            Ok((name, symbol, decimals))
                        });
                    built.insert(address, outcome);
                }
                return addresses
                    .iter()
                    .zip(existing)
                    .map(|(&address, row)| match row {
                        Some(existing) => Ok(existing),
                        None => match built.get(&address).cloned() {
                            Some(outcome) => outcome,
                            None => Err(RefusalKind::BuildRefused {
                                family: None,
                                phase: RegistrationPhase::Build,
                                failure: BuildFailure::Transient(format!(
                                    "token {address}: batch build returned no outcome for a requested address"
                                )),
                            }),
                        },
                    })
                    .collect();
            }
            existing
                .into_iter()
                .map(|row| {
                    row.ok_or_else(|| {
                        RefusalKind::missing_construction_io(None, RegistrationPhase::Build)
                    })
                })
                .collect()
        })
    }

    /// The attached `ConstructionIo` or the typed no-io refusal — for the
    /// families whose build entry takes the io as a parameter (the V3 route),
    /// so the shell's error message keeps its pymethod prefix.
    ///
    /// # Errors
    /// [`RefusalKind::MissingConstructionIo`] when nothing is attached.
    pub fn require_construction_io(&self) -> Result<Arc<ConstructionIo>, RefusalKind> {
        self.construction_io_required(None)
    }

    /// Simulate an exact-input swap (`getAmountOut` semantics — the request
    /// amount is negated per the sign convention) against current registered
    /// pool state under ONE core write guard (the sparse-miss recovery fills
    /// words). Every non-computed read is a typed refusal — a failing pool
    /// cannot masquerade as a zero quote — and `Ok(U256::ZERO)` is only the
    /// computed zero.
    ///
    /// # Errors
    /// [`SwapOpError`] per the typed failure vocabulary shared with the
    /// pool-handle ops.
    pub fn calculate_tokens_out(
        &self,
        pool_id: u64,
        zero_for_one: bool,
        amount_in: U256,
    ) -> Result<U256, SwapOpError> {
        let request = make_exact_in_request(zero_for_one, amount_in)?;
        let read = self
            .state_arc()
            .write_at(LockSite::Orchestrator)
            .swap_simulation(0, pool_id, request);
        tokens_out_from_read(read)
    }

    /// Simulate an exact-output swap (ADR-037: positive user-perspective
    /// request; the required input rides back as the consumed magnitude)
    /// under ONE core write guard. Every non-computed read is a typed refusal —
    /// as explicit as [`Self::calculate_tokens_out`] — and `Ok(U256::ZERO)` is
    /// only the computed zero.
    ///
    /// # Errors
    /// [`SwapOpError`] per the typed failure vocabulary shared with the
    /// pool-handle ops.
    pub fn calculate_tokens_in(
        &self,
        pool_id: u64,
        zero_for_one: bool,
        amount_out: U256,
    ) -> Result<U256, SwapOpError> {
        let request = make_exact_out_request(zero_for_one, amount_out)?;
        let read = self
            .state_arc()
            .write_at(LockSite::Orchestrator)
            .swap_simulation(0, pool_id, request);
        tokens_in_from_read(read)
    }

    /// The raw stableswap `get_dy` for a Curve pool — the read guard is
    /// taken here (`LockSite::Orchestrator`); the math + provider resolution are
    /// `BotState::get_dy`'s (their error type passes through, and the
    /// shell's `Debug`-format surface is unchanged).
    ///
    /// # Errors
    /// [`CurveInputsError`](degenbot_pools::CurveInputsError) as the state method.
    pub fn curve_get_dy(
        &self,
        pool_id: u64,
        i: usize,
        j: usize,
        dx: U256,
        block_number: u64,
        override_balances: Option<&[U256]>,
    ) -> Result<U256, degenbot_pools::CurveInputsError> {
        self.state_arc().read_at(LockSite::Orchestrator).get_dy(
            pool_id,
            i,
            j,
            dx,
            block_number,
            override_balances,
        )
    }

    /// Apply a V2 `Sync` event (reserves + journaling) under ONE core write
    /// guard.
    ///
    /// Answers the `pool_id` the Sync moved, or `None` when the address names no
    /// registered reserve pair — the substrate door's own refusal, reported to
    /// the caller instead of dropped: a Sync for an unregistered address and a
    /// Sync that landed are different facts, and this verb is where the caller
    /// can tell them apart.
    #[must_use]
    pub fn update_v2_pool(
        &self,
        address: Address,
        reserve0: alloy::primitives::aliases::U112,
        reserve1: alloy::primitives::aliases::U112,
        block_number: u64,
    ) -> Option<u64> {
        self.state_arc()
            .write_at(LockSite::Orchestrator)
            .apply_sync_by_address(address, reserve0, reserve1, block_number)
    }

    /// Apply a V3 `Swap` event (scalars + reorg journal priors; no per-tick
    /// priors — the shell entry never carried any) under ONE core write
    /// guard. No-op if the pool is not registered.
    pub fn update_pool(
        &self,
        address: Address,
        sqrt_price_x96: U256,
        liquidity: u128,
        tick: i32,
        block_number: u64,
    ) {
        self.state_arc()
            .write_at(LockSite::Orchestrator)
            .update_pool(
                address,
                sqrt_price_x96,
                liquidity,
                tick,
                block_number,
                vec![],
            );
    }
}

#[expect(clippy::expect_used)]
#[cfg(test)]
mod tests {
    use super::super::RegisterCurvePoolParams;
    use super::*;
    use crate::bot_core::fixture_identity;
    use alloy::primitives::Bytes;
    use async_trait::async_trait;
    use degenbot_pools::PoolTickCoverage;
    use degenbot_pools::RegisterV2PoolParams;
    use degenbot_pools::RegisterV3PoolParams;
    use degenbot_pools::{
        DVariant, LendingRateStyle, MetapoolRateStyle, MetapoolUnderlyingStyle, SwapStyle,
        YDVariant, YVariant,
    };
    use degenbot_substrate::PoolRegistration;

    /// The shipped Uniswap V2 mainnet factory the fixture registrations name, so
    /// the CREATE2 identity they declare is one the deployment table recomputes.
    fn shipped_v2_factory() -> Address {
        fixture_identity::V2_FACTORY
    }

    /// The V3 fixture geometry the registration fixtures share.
    fn v3_fixture_params() -> RegisterV3PoolParams {
        RegisterV3PoolParams {
            token0: Address::from([0x01u8; 20]),
            token1: Address::from([0x02u8; 20]),
            fee: 3_000,
            tick_spacing: 60,
            sqrt_price_x96: U256::from(1u128) << 96,
            liquidity: 1_000_000,
            tick: 0,
            tick_data: hashbrown::HashMap::new(),
            update_block: 100,
            coverage: PoolTickCoverage::Sparse,
            slot_layout: degenbot_pools::ConcentratedLiquiditySlotLayout::UniswapV3,
            ..Default::default()
        }
    }

    /// Register a fixture V2 pool (the facade registration; the CREATE2 verify
    /// runs against the shipped deployment row).
    fn register_v2_fixture(bot: &Bot) -> (u64, Address) {
        let token0 = Address::from([0x01u8; 20]);
        let token1 = Address::from([0x02u8; 20]);
        let address = fixture_identity::v2_pool(token0, token1);
        let pool_id = bot
            .register(PoolRegistration::V2(Box::new(RegisterV2PoolParams {
                address,
                token0,
                token1,
                reserve0: U256::from(1000).to::<alloy::primitives::aliases::U112>(),
                reserve1: U256::from(2000).to::<alloy::primitives::aliases::U112>(),
                fee_token0: fee_ratio(997, 1000),
                fee_token1: fee_ratio(997, 1000),
                factory: shipped_v2_factory(),
                update_block: 10,
                variant: degenbot_uniswap::dex_identity::DexVariant::UniswapV2,
                deployer: Address::ZERO,
                init_hash: alloy::primitives::B256::ZERO,
                stable_swap: false,
            })))
            .expect("test setup: V2 registration")
            .pool_id();
        (pool_id, address)
    }

    /// An RPC serving a DEPLOYED contract whose `name()` / `symbol()` /
    /// `decimals()` reads all answer nothing: `get_code` is non-empty (the
    /// contract-present guard passes) and every `eth_call` fails, which the
    /// metadata read reports as an unanswered field.
    struct SilentMetadataRpc;

    fn unanswered_read() -> degenbot_core::errors::ProviderError {
        degenbot_core::errors::ProviderError::ConnectionFailed {
            message: "the metadata reads answer nothing in this unit test".to_string(),
        }
    }

    #[async_trait]
    impl crate::bot_core::construction_io::RpcConstruction for SilentMetadataRpc {
        async fn get_block_number(&self) -> Result<u64, degenbot_core::errors::ProviderError> {
            Ok(1)
        }

        async fn get_block(
            &self,
            _block_number: u64,
        ) -> Result<Option<degenbot_rpc::provider::EthBlock>, degenbot_core::errors::ProviderError>
        {
            Ok(None)
        }

        async fn get_block_timestamp(
            &self,
            _block_number: u64,
        ) -> Result<Option<u64>, degenbot_core::errors::ProviderError> {
            Ok(None)
        }

        async fn get_code(
            &self,
            _address: Address,
            _block_number: Option<u64>,
        ) -> Result<Bytes, degenbot_core::errors::ProviderError> {
            Ok(Bytes::from_static(&[0x60, 0x80]))
        }

        async fn get_balance(
            &self,
            _address: Address,
            _block_number: Option<u64>,
        ) -> Result<U256, degenbot_core::errors::ProviderError> {
            Err(unanswered_read())
        }

        async fn call(
            &self,
            _to: Address,
            _data: Bytes,
            _block_number: Option<u64>,
        ) -> Result<Bytes, degenbot_core::errors::ProviderError> {
            Err(unanswered_read())
        }
    }

    /// A token whose `decimals()` read answered NOTHING must be refused at the
    /// registration door: the fabricated 18 this replaced is the scale factor a
    /// stable pool's invariant multiplies by, so a failed read would land in the
    /// registry of record as a measurement.
    #[test]
    fn a_token_whose_decimals_read_fails_registers_no_scaling_factor() {
        let bot = Bot::new(1);
        bot.set_construction_io(crate::bot_core::construction_io::ConstructionIo::new(
            std::sync::Arc::new(crate::bot_core::construction_io::NoDb),
            std::sync::Arc::new(SilentMetadataRpc),
        ));
        let token = Address::from([0x11u8; 20]);

        let outcome = bot.build_and_register_erc20_token(&StandaloneBuildScope, 1, token, None);
        assert!(
            outcome.is_err(),
            "a token whose decimals() read fails must be REFUSED, never registered with a fabricated 18: {outcome:?}"
        );
        assert!(
            !bot.state_arc()
                .read_at(LockSite::Orchestrator)
                .has_token(&token),
            "no token carrying a sentinel decimals may reach the registry of record"
        );
    }

    /// A fresh build with no `ConstructionIo` attached is refused with the
    /// typed no-io arm BEFORE any registry write (the shell maps this to the
    /// pymethod-prefixed `RuntimeError`). The construction door's own io
    /// requirement is pinned at the seam
    /// (`construct_pool_unregistered_address_requires_construction_io`).
    #[test]
    fn build_entries_require_construction_io() {
        let bot = Bot::new(1);
        let addr = Address::from([0x11u8; 20]);
        assert!(matches!(
            bot.build_and_register_curve_pool(&StandaloneBuildScope, addr, &[], None),
            Err(RefusalKind::MissingConstructionIo { .. })
        ));
        assert!(matches!(
            bot.build_and_register_erc20_token(&StandaloneBuildScope, 1, addr, None),
            Err(RefusalKind::MissingConstructionIo { .. })
        ));
        assert_eq!(bot.pool_count(), 0, "nothing registered on refusal");
    }

    /// A token already in the registry answers from its row BEFORE any
    /// construction I/O: both the single and batch build doors return the
    /// existing metadata with no `ConstructionIo` attached and no RPC issued.
    #[test]
    fn registered_token_answers_before_construction_io() {
        let bot = Bot::new(1);
        let token = Address::from([0x22u8; 20]);
        bot.state_arc()
            .write_at(LockSite::Orchestrator)
            .register_token(token, "Token".to_string(), "TKN".to_string(), 6, 1);
        let want = Ok(("Token".to_string(), "TKN".to_string(), 6u8));
        assert_eq!(
            bot.build_and_register_erc20_token(&StandaloneBuildScope, 1, token, None),
            want
        );
        assert_eq!(
            bot.build_and_register_erc20_tokens(&StandaloneBuildScope, 1, &[token, token], None),
            vec![want.clone(), want],
            "the batch door answers every already-registered entry before I/O too"
        );
    }

    /// In a mixed batch, a registered token answers from its row and a token
    /// whose metadata reads answer nothing is refused at its own entry — the
    /// batch door never fills a missing build outcome or fabricates decimals.
    #[test]
    fn batch_build_keeps_registered_rows_and_refuses_unanswered_metadata() {
        let bot = Bot::new(1);
        bot.set_construction_io(crate::bot_core::construction_io::ConstructionIo::new(
            std::sync::Arc::new(crate::bot_core::construction_io::NoDb),
            std::sync::Arc::new(SilentMetadataRpc),
        ));
        let known = Address::from([0x22u8; 20]);
        let unknown = Address::from([0x33u8; 20]);
        bot.state_arc()
            .write_at(LockSite::Orchestrator)
            .register_token(known, "Token".to_string(), "TKN".to_string(), 6, 1);

        let results =
            bot.build_and_register_erc20_tokens(&StandaloneBuildScope, 1, &[known, unknown], None);
        assert_eq!(results.len(), 2);
        assert_eq!(
            results[0],
            Ok(("Token".to_string(), "TKN".to_string(), 6u8))
        );
        assert!(
            results[1].is_err(),
            "an unanswered token build is refused, not fabricated: {:?}",
            results[1]
        );
        assert!(
            !bot.state_arc()
                .read_at(LockSite::Orchestrator)
                .has_token(&unknown),
            "the refused token never reaches the registry of record"
        );
    }

    /// `calculate_tokens_out` through the facade matches the on-chain
    /// `getAmountOut` arithmetic against the registered reserves, and every
    /// non-computed read is a typed refusal (unknown pool, request-amount
    /// overflow, and the not-computable `uint256` overflow) — a failing pool
    /// never masquerades as a zero quote.
    #[test]
    fn calculate_tokens_out_through_the_facade() {
        let bot = Bot::new(1);
        let (pool_id, _addr) = register_v2_fixture(&bot);

        // 1000 in against (1000, 2000) reserves with the 997/1000 fee:
        // floor(1000*997*2000 / (1000*1000 + 1000*997)) = 998.
        let out = bot
            .calculate_tokens_out(pool_id, true, U256::from(1000u64))
            .expect("exact-input computes");
        assert_eq!(out, U256::from(998u64));

        // The zero request is the computed 0 -> 0: the one zero that is a
        // success.
        assert_eq!(
            bot.calculate_tokens_out(pool_id, true, U256::ZERO),
            Ok(U256::ZERO)
        );

        // Unknown pool: the typed refusal, never a zero quote.
        assert!(matches!(
            bot.calculate_tokens_out(9_999, true, U256::from(1u64)),
            Err(SwapOpError::UnknownPool { pool_id: 9_999 })
        ));

        // A request that does not fit the signed delta is the typed overflow.
        assert!(matches!(
            bot.calculate_tokens_out(pool_id, true, U256::MAX),
            Err(SwapOpError::AmountOverflow)
        ));

        // 2**250 fits the signed request but overflows the constant-product
        // multiply: the not-computable class, never a zero quote.
        assert!(matches!(
            bot.calculate_tokens_out(pool_id, true, U256::from(1u8) << 250),
            Err(SwapOpError::NotComputable)
        ));
    }

    /// `calculate_tokens_in` through the facade is as explicit as
    /// `calculate_tokens_out`: the required input feeds `calculate_tokens_out`
    /// back to exactly the requested output, and every non-computed read is a
    /// typed refusal (unknown, request overflow, and the exact-output overdraw).
    #[test]
    fn calculate_tokens_in_through_the_facade() {
        let bot = Bot::new(1);
        let (pool_id, _addr) = register_v2_fixture(&bot);

        let required = bot
            .calculate_tokens_in(pool_id, true, U256::from(998u64))
            .expect("exact-output computes");
        let delivered = bot
            .calculate_tokens_out(pool_id, true, required)
            .expect("round-trip computes");
        assert_eq!(delivered, U256::from(998u64), "exact-output inverts");

        // The zero request is the computed 0 -> 0: success, not a refusal.
        assert_eq!(
            bot.calculate_tokens_in(pool_id, true, U256::ZERO),
            Ok(U256::ZERO)
        );

        // Unknown pool refuses, never a zero quote.
        assert!(matches!(
            bot.calculate_tokens_in(9_999, true, U256::from(1u64)),
            Err(SwapOpError::UnknownPool { pool_id: 9_999 })
        ));

        // Overflowing request: the typed overflow.
        assert!(matches!(
            bot.calculate_tokens_in(pool_id, true, U256::MAX),
            Err(SwapOpError::AmountOverflow)
        ));

        // amount_out == the output reserve: the exact-output overdraw is the
        // typed not-computable refusal, never a zero quote.
        assert!(matches!(
            bot.calculate_tokens_in(pool_id, true, U256::from(2000u64)),
            Err(SwapOpError::NotComputable)
        ));
    }

    /// A sparse concentrated-liquidity pool whose word recovery is impossible
    /// (no fetcher) refuses through the facade with the typed exhausted
    /// recovery — never a zero quote.
    #[test]
    fn calculate_tokens_out_through_the_facade_types_an_exhausted_recovery() {
        let bot = Bot::new(1);
        let addr = fixture_identity::v3_pool(
            Address::from([0x01u8; 20]),
            Address::from([0x02u8; 20]),
            v3_fixture_params().fee,
        );
        let pool_id = bot
            .register(PoolRegistration::V3(Box::new(RegisterV3PoolParams {
                address: addr,
                factory: fixture_identity::V3_FACTORY,
                ..v3_fixture_params()
            })))
            .expect("test setup: sparse V3 registration")
            .pool_id();
        assert!(matches!(
            bot.calculate_tokens_out(pool_id, true, U256::from(1000u64)),
            Err(SwapOpError::FetchExhausted { .. })
        ));
    }

    /// `get_dy` through the facade delegates to the state method under
    /// the core read guard, passing the typed error through unchanged (the
    /// shell's `Debug`-format surface).
    #[test]
    fn curve_get_dy_through_the_facade() {
        let bot = Bot::new(1);
        let params = RegisterCurvePoolParams {
            address: Address::from([0x44u8; 20]),
            tokens: vec![Address::from([0x01u8; 20]), Address::from([0x02u8; 20])],
            a_coefficient: 100,
            a_precision: 100,
            fee: 0,
            admin_fee: 0,
            rate_multipliers: vec![U256::from(1_000_000_000_000_000_000u128); 2],
            balances: vec![U256::from(1_000_000_000_000_000_000_000_000u128); 2],
            update_block: 10,
            // STANDARD (=1) discriminants: the dy calculator's vocabularies
            // (SwapStyle / LENDING_NONE / D / Y / Yd) are 1-based.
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
        };
        let pool_id = bot
            .register(PoolRegistration::Curve(Box::new(params)))
            .expect("curve registers")
            .pool_id();

        let dy = bot
            .curve_get_dy(
                pool_id,
                0,
                1,
                U256::from(1_000_000_000_000_000_000u128),
                10,
                None,
            )
            .expect("stableswap get_dy computes");
        assert!(dy > U256::ZERO, "positive dy");
        assert!(
            dy <= U256::from(1_000_000_000_000_000_000u128),
            "dy never exceeds dx at parity"
        );

        // Unknown pool: the typed error passes through (UnknownPool arm).
        let err = bot
            .curve_get_dy(
                9_999,
                0,
                1,
                U256::from(1_000_000_000_000_000_000u128),
                10,
                None,
            )
            .expect_err("unknown pool refused");
        assert!(
            matches!(err, degenbot_pools::CurveInputsError::UnknownPool(_)),
            "{err:?}"
        );
    }

    /// `update_v2_pool` lands the Sync reserves under the core write guard
    /// (journaling the priors), visible to the next swap simulation.
    #[test]
    fn update_v2_pool_through_the_facade() {
        let bot = Bot::new(1);
        let (pool_id, addr) = register_v2_fixture(&bot);

        // Before: 100 in against (1000, 2000) → 181.
        let before = bot
            .calculate_tokens_out(pool_id, true, U256::from(100u64))
            .expect("pre-update computes");
        assert_eq!(before, U256::from(181u64));

        assert_eq!(
            bot.update_v2_pool(
                addr,
                U256::from(500).to::<alloy::primitives::aliases::U112>(),
                U256::from(600).to::<alloy::primitives::aliases::U112>(),
                20,
            ),
            Some(pool_id),
            "the applied Sync answers the pool it moved"
        );

        // After: 100 in against (500, 600) → 99.
        let after = bot
            .calculate_tokens_out(pool_id, true, U256::from(100u64))
            .expect("post-update computes");
        assert_eq!(after, U256::from(99u64));
    }

    /// The Python-facing V2 Sync verb reports WHICH pool it moved, and answers
    /// `None` for an address it could not apply to.
    ///
    /// The substrate door answers `Option<u64>` (an unregistered address is its
    /// `None`); the facade returned `()` off a discarded answer, so the caller
    /// could not tell an applied Sync from a refused one.
    #[test]
    fn update_v2_pool_reports_the_applied_pool_and_refuses_an_unregistered_address() {
        let bot = Bot::new(1);
        let (pool_id, addr) = register_v2_fixture(&bot);
        let u112 = |value: u64| U256::from(value).to::<alloy::primitives::aliases::U112>();

        assert_eq!(
            bot.update_v2_pool(addr, u112(500), u112(600), 20),
            Some(pool_id),
            "an applied Sync answers the pool it moved"
        );
        assert_eq!(
            bot.update_v2_pool(Address::from([0xAAu8; 20]), u112(500), u112(600), 20),
            None,
            "an address that is not a registered reserve pair is the refusal, not a silent no-op"
        );
    }

    /// The build doors route the whole build+register scope through the
    /// caller-supplied host-lock scope: one detach per call, and construction
    /// I/O runs while detached.
    #[test]
    #[expect(clippy::too_many_lines)]
    fn build_doors_run_the_whole_scope_inside_the_supplied_detach() {
        use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};

        #[derive(Default)]
        struct RecordingScope {
            calls: AtomicUsize,
            active: Arc<AtomicBool>,
        }

        impl BuildDoorScope for RecordingScope {
            fn detached<R: Send>(&self, work: impl FnOnce() -> R + Send) -> R {
                self.calls.fetch_add(1, Ordering::SeqCst);
                self.active.store(true, Ordering::SeqCst);
                let outcome = work();
                self.active.store(false, Ordering::SeqCst);
                outcome
            }
        }

        struct DetachWatchingRpc {
            active: Arc<AtomicBool>,
            saw_detached_read: Arc<AtomicBool>,
        }

        #[async_trait]
        impl crate::bot_core::construction_io::RpcConstruction for DetachWatchingRpc {
            async fn get_block_number(&self) -> Result<u64, degenbot_core::errors::ProviderError> {
                Ok(1)
            }

            async fn get_block(
                &self,
                _block_number: u64,
            ) -> Result<
                Option<degenbot_rpc::provider::EthBlock>,
                degenbot_core::errors::ProviderError,
            > {
                Ok(None)
            }

            async fn get_block_timestamp(
                &self,
                _block_number: u64,
            ) -> Result<Option<u64>, degenbot_core::errors::ProviderError> {
                Ok(None)
            }

            async fn get_code(
                &self,
                _address: Address,
                _block_number: Option<u64>,
            ) -> Result<Bytes, degenbot_core::errors::ProviderError> {
                Ok(Bytes::from_static(&[0x60, 0x80]))
            }

            async fn get_balance(
                &self,
                _address: Address,
                _block_number: Option<u64>,
            ) -> Result<U256, degenbot_core::errors::ProviderError> {
                Err(unanswered_read())
            }

            async fn call(
                &self,
                _to: Address,
                _data: Bytes,
                _block_number: Option<u64>,
            ) -> Result<Bytes, degenbot_core::errors::ProviderError> {
                self.saw_detached_read
                    .store(self.active.load(Ordering::SeqCst), Ordering::SeqCst);
                Err(unanswered_read())
            }
        }

        let scope = RecordingScope::default();
        let saw_detached = Arc::new(AtomicBool::new(false));
        let bot = Bot::new(1);
        bot.set_construction_io(crate::bot_core::construction_io::ConstructionIo::new(
            Arc::new(crate::bot_core::construction_io::NoDb),
            Arc::new(DetachWatchingRpc {
                active: Arc::clone(&scope.active),
                saw_detached_read: Arc::clone(&saw_detached),
            }),
        ));
        let token = Address::from([0x44u8; 20]);
        let _ = bot.build_and_register_erc20_token(&scope, 1, token, None);
        assert_eq!(scope.calls.load(Ordering::SeqCst), 1);
        assert!(
            saw_detached.load(Ordering::SeqCst),
            "the construction read ran inside the door's detach scope"
        );

        let curve_scope = RecordingScope::default();
        let curve_bot = Bot::new(1);
        assert!(matches!(
            curve_bot.build_and_register_curve_pool(
                &curve_scope,
                Address::from([0x55u8; 20]),
                &[],
                None,
            ),
            Err(RefusalKind::MissingConstructionIo { .. })
        ));
        assert_eq!(curve_scope.calls.load(Ordering::SeqCst), 1);

        let batch_scope = RecordingScope::default();
        let batch_bot = Bot::new(1);
        let known = Address::from([0x66u8; 20]);
        batch_bot
            .state_arc()
            .write_at(LockSite::Orchestrator)
            .register_token(known, "Token".to_string(), "TKN".to_string(), 6, 1);
        let results = batch_bot.build_and_register_erc20_tokens(&batch_scope, 1, &[known], None);
        assert_eq!(results.len(), 1);
        assert_eq!(batch_scope.calls.load(Ordering::SeqCst), 1);
    }

    /// `update_v3_pool` journals the scalar priors under the core write
    /// guard (the reorg-restore discipline).
    #[test]
    fn update_v3_pool_through_the_facade() {
        let bot = Bot::new(1);
        let addr = fixture_identity::v3_pool(
            Address::from([0x01u8; 20]),
            Address::from([0x02u8; 20]),
            v3_fixture_params().fee,
        );
        let pool_id = bot
            .register(PoolRegistration::V3(Box::new(RegisterV3PoolParams {
                address: addr,
                factory: fixture_identity::V3_FACTORY,
                ..v3_fixture_params()
            })))
            .expect("test setup: V3 registration")
            .pool_id();
        assert_eq!(bot.v3_journal_len(pool_id), Some(0));
        bot.update_pool(addr, U256::from(2u128) << 96, 2_000_000, -1, 101);
        assert_eq!(
            bot.v3_journal_len(pool_id),
            Some(1),
            "the scalar priors journal (reorg-restore discipline)"
        );
    }
}
