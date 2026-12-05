//! The config-event direct-decode dispatch for the Rust-owned Aave V3 chunk
//! loop (`run_aave_sync`).
//!
//! This module owns the orchestrator's per-transaction configuration
//! handling: loop over a tx's logs, decode each via
//! [`degenbot_decoders::aave_event_decoder::decode_aave_log`], + for the 10
//! enum-covered config event types, resolve ids from the chunk's
//! `ChunkSeed`/`ChunkSubstrate` (the seed interned every row a resolution may
//! name) + emit [`ConfigurationEffect`] variants — the tx's first dispatch
//! phase. Each effect is reduced into a [`CanonicalDelta`] at its exact log
//! position, carrying the generation the event activated (ADR-105 D6, D7), and
//! the chunk's one writer persists it at the write stage. The reduction and the
//! emission belong to the transaction sequencer
//! (`run::resolution::TransactionResolution`), which owns one transaction's
//! canonical event order.
//!
//! # Scope (this module)
//!
//! The dispatch loop + the shared decode/RPC helpers every resolver rides
//! (the checksum/calldata encoders, the batch-or-direct multicall seam, the
//! word/string decoders). `resolve_config_log` routes one decoded event to its
//! resolver and hands the resolution to the transaction sequencer, whose
//! configuration stage projects the effect onto the chunk substrate's read
//! position in logIndex order, so a later event's resolution sees an earlier
//! event's effect — surface-table row 6
//! (`tests/fixtures/cassettes/aave_upgrade_spans/UPGRADE-MAP.md` §(A)). The dispatch takes no
//! `Connection`: the chunk's one writer persists the delta stream at the write
//! stage, and the VIEW advance is the sequencer's — configuration and operation
//! deltas advance the projection in canonical event order
//! (`OperationReducer::reduce_transaction`).
//!
//! The resolvers live in the child modules, one seam each:
//! - `context`: the per-chunk dispatch context (`ChunkContext` + the
//!   block-pinned `RevisionMemo`) + the apply→bump→dispatch ordering
//!   (rows 3, 7, 11).
//! - `revision`: the upgrade-transition revision resolvers — `Upgraded`,
//!   `PoolUpdated`/`PoolConfiguratorUpdated`, `ProxyCreated` (rows 4, 5, 11).
//! - `discount`: the GHO-discount channel — the per-tx snapshot pre-pass,
//!   the discount-config dispatchers, the stkAAVE transfer path (row 7's
//!   consumer side; §(C)).
//! - `asset_config`: the per-asset config handlers — the 8 sync
//!   dispatchers + the `ReserveInitialized`/`CollateralConfigurationChanged`
//!   RPC resolutions + the ERC20 metadata family (row 9).
//!
//! Six config events route through `resolve_missing_variant_event` —
//! `Upgraded`, `PoolUpdated`, `PoolConfiguratorUpdated`,
//! `PoolDataProviderUpdated`, `AddressSet`, `ProxyCreated` — the
//! upgrade-transition resolvers in `revision` + the pure-decode arms here.
//!
//! # The dispatch flow
//!
//! The dispatch loops over the tx's UNASSIGNED events
//! (those not matched to an Operation by the parser) + dispatches by topic0.
//! In Rust, the config events are NEVER operation-assigned (the parser only
//! assigns Mint/Burn/BalanceTransfer/Transfer/Pool-event Supply/Borrow/etc.),
//! so this module loops over ALL tx logs (the decode + dispatch is identical).
//!
//! # Chunk atomicity
//!
//! The dispatch rides the chunk's RESOLUTION, not its transaction: the
//! `ChunkContext` borrows the chunk substrate + span and no `Connection`, so
//! every id it names is the seed's (interned before resolution opened) and an
//! unseeded fact is an `IncompleteChunkSeed` refusal, never a lazy query. The
//! chunk-atomicity invariant (ONE `Transaction` per chunk) is unaffected: the
//! dispatch resolves [`ConfigurationEffect`]s, and the chunk's one writer persists
//! their deltas
//! inside that transaction. No `Transaction` lifecycle here — this file owns
//! neither `commit` nor `drop`.

mod asset_config;
mod context;
mod discount;
mod revision;

use crate::projection::{ConfigurationEffect, GenerationRef, ProjectionError};
use alloy::primitives::{keccak256, Address, Bytes, U256};
use alloy::sol_types::SolValue;
use degenbot_core::canonical_head::LogRef;
use degenbot_db::DbError;
use degenbot_decoders::aave_event_decoder::{decode_aave_log, DecodedAaveEvent};
use degenbot_rpc::chain_evidence::BlockReads;
use degenbot_rpc::multicall3::MulticallOutcome;

// ── the module's exported face ────────────────────────────────────────────
//
// The re-export tiers collapse to what the crate actually consumes. The
// names `run/` reaches through this module are `pub(crate)`: the context and
// its span/memo, the proxy matcher and its resolution, and the post-apply
// discount refresh. Every dispatch arm is reached only through this module's
// own dispatch loop and the in-crate unit tests, so it stays a private import
// (its definition drops to `pub(super)` at the child-module seam).

pub(crate) use asset_config::read_implementation_slot;
pub(crate) use context::{ChunkContext, ChunkSpan, ParentAnchors, RevisionMemo};
pub(crate) use revision::{match_proxy_id, ProxyCreationResolution};

use asset_config::{
    dispatch_asset_collateral_in_emode_changed, dispatch_asset_source_updated,
    dispatch_e_mode_asset_category_changed, dispatch_e_mode_category_added,
    dispatch_price_oracle_updated, dispatch_reserve_data_updated,
    dispatch_reserve_used_as_collateral, dispatch_user_e_mode_set,
    resolve_collateral_configuration, resolve_reserve_initialized,
};
use discount::{
    build_discount_snapshot, dispatch_discount_percent_updated,
    dispatch_discount_rate_strategy_updated, dispatch_discount_token_updated,
    dispatch_stk_aave_transfer,
};
use revision::{resolve_contract_revision_updated, resolve_upgraded};

// ── error ──────────────────────────────────────────────────────────────────

/// A config-event dispatch failure.
#[derive(Debug, thiserror::Error)]
pub enum ConfigDispatchError {
    /// A substrate (`DegenbotDb::`) failure.
    #[error("substrate error: {0}")]
    Substrate(#[from] DbError),
    /// A decoded-event shape failure (missing topic, malformed data — the
    /// decoder returned a struct but a required field is the zero address or
    /// a missing id).
    #[error("decode shape error: {0}")]
    DecodeShape(String),
    /// A chain answer outside the domain of the column it feeds
    /// (`aave_v3_users.gho_discount` / `*_revision` are signed 64-bit). The read
    /// and the target it was read from are part of the failure: truncating to
    /// the low eight bytes stores a value the chain never answered.
    #[error("{read} on {target} answered {value}, which does not fit a signed 64-bit column")]
    OutOfColumn {
        read: String,
        target: String,
        value: U256,
    },
    /// An `address`-shaped read answered a word that is not a canonical ABI
    /// `address` — short return data, or one whose high twelve bytes are dirty.
    /// The read and the contract it was issued to are part of the failure: a
    /// malformed answer is never the zero address, and it never reaches a column.
    #[error("{read} on {target} did not answer a canonical address: {reason}")]
    AddressDecode {
        read: String,
        target: String,
        reason: String,
    },
    /// An RPC failure from a `ReserveInitialized` / `CollateralConfiguration`
    /// resolution.
    #[error("rpc error: {0}")]
    Rpc(#[from] degenbot_core::errors::ProviderError),
    /// The vToken revision could not be resolved (needed for the
    /// `is_discount_supported` gate).
    #[error("missing vtoken revision for market {0}")]
    MissingVtokenRevision(i64),
    /// The projection refused the configuration delta (a stale generation, or
    /// a revision the generation vocabulary cannot hold).
    #[error("projection error: {0}")]
    Projection(#[from] ProjectionError),
    /// A configuration read could not be served at the exact anchor it claims:
    /// the node has no hash-pinned read capability, or the anchored block is no
    /// longer canonical. The chunk fails before its transaction opens, so no
    /// cursor moves on a read the anchor could not prove (ADR-105 D3, D11).
    #[error("exact read error: {0}")]
    ExactRead(#[from] degenbot_rpc::chain_evidence::ExactReadError),
    /// The parent read position could not be named: a same-height substitution
    /// between the child's header and the parent's, a missing parent header, or
    /// a parent on another chain.
    #[error("parent anchor error: {0}")]
    ParentAnchor(#[from] degenbot_rpc::chain_evidence::ParentAnchorError),
    /// Resolution asked for a relational fact the chunk's seed does not hold.
    /// Nothing was queried and nothing moved: the seed is the complete read
    /// position, so a miss is a refusal (ADR-105 D4).
    #[error("{0}")]
    IncompleteSeed(#[from] crate::updater::run::seed::IncompleteChunkSeed),
    /// A dispatch read named a block the chunk does not cover: the read would
    /// state another chunk's position, and the revision/configuration state it
    /// feeds would persist at the wrong one. The block and the span are part of
    /// the refusal, in every build (ADR-105 D1, D3).
    #[error("dispatch read at block {block_number} is outside the chunk span [{chunk_start}, {chunk_end}]")]
    OutsideChunkSpan {
        /// The block the read claims.
        block_number: u64,
        /// The chunk span's first block.
        chunk_start: u64,
        /// The chunk span's last block.
        chunk_end: u64,
    },
}

/// The 4-byte selector of a revision signature (the memo key's middle lane).
pub(crate) fn revision_selector(sig: &str) -> [u8; 4] {
    let hash = keccak256(sig.as_bytes());
    [hash[0], hash[1], hash[2], hash[3]]
}

/// The in-crate fixtures' deterministic transaction reference: one
/// transaction per block.
#[cfg(test)]
#[expect(clippy::expect_used)] // the fixture identity is a construction fact
fn fixture_tx(block_number: u64) -> degenbot_core::canonical_head::TxRef {
    let anchor = degenbot_core::canonical_head::ChainAnchor::new(
        1,
        block_number,
        alloy::primitives::B256::from(U256::from(block_number)),
        alloy::primitives::B256::repeat_byte(0xaa),
    )
    .expect("the fixture header is a complete identity");
    degenbot_core::canonical_head::TxRef::new(
        anchor,
        alloy::primitives::B256::from(U256::from(0x1000 + block_number)),
        0,
    )
    .expect("the fixture transaction names its hash")
}

// ── the dispatch loop ──────────────────────────────────────────────────────

/// One configuration event's resolution: the effect it states, the exact
/// position it was resolved at, the generation it names, the generation it
/// supersedes, and the exact-block observations its resolution resolved first.
///
/// Resolution stops at the facts. The transaction sequencer's configuration
/// stage records the observations into the chunk substrate, projects the effect
/// onto it, seals the superseded generation, repoints the POOL, and reduces the
/// positioned delta — in canonical log order, so a later event's dispatch reads
/// an earlier event's overlay (ADR-105 D4).
#[derive(Debug)]
pub(crate) struct ConfigEventResolution {
    pub(crate) source: LogRef,
    pub(crate) effect: ConfigurationEffect,
    pub(crate) generation: Option<GenerationRef>,
    pub(crate) superseded: Option<GenerationRef>,
    pub(crate) observations: Vec<(i64, alloy::primitives::U256)>,
}

/// Resolve ONE transaction log's configuration event: decode it via
/// [`decode_aave_log`] and, for the 10 enum-covered config event types,
/// resolve its ids into a [`ConfigurationEffect`]. Non-config events
/// (Supply/Borrow/Mint/Burn/Transfer — the Operation events
/// `OperationReducer::reduce_transaction` handles) are skipped. The six upgrade-transition
/// events (`Upgraded`/`PoolUpdated`/`PoolConfiguratorUpdated`/
/// `PoolDataProviderUpdated`/`AddressSet`/`ProxyCreated`) all route through
/// [`resolve_missing_variant_event`]: the upgrade-transition resolvers
/// fetch revisions, `PoolDataProviderUpdated` + the `AddressSet` name decode
/// are pure decode, and `ProxyCreated` resolves the filtered proxy.
/// `AddressSet` covers BOTH shapes — a registration (an insert) and an
/// address rotation (an in-place replace through [`ChunkContext`]).
pub(crate) async fn resolve_config_log(
    ctx: &mut ChunkContext<'_>,
    log: &alloy::rpc::types::Log,
) -> Result<Option<ConfigEventResolution>, ConfigDispatchError> {
    let Some(decoded) = decode_aave_log(log) else {
        return Ok(None); // not an Aave event (may be an unrelated ERC20/etc.).
    };
    let source = ctx.log_ref(log)?;
    let Some(effect) = dispatch_single_config_event(&decoded, ctx).await? else {
        return Ok(None);
    };
    let generation = effect.generation(ctx.chain_id(), source)?;
    let superseded = ctx.superseded_generation(&effect);
    let observations = ctx.take_observations();
    Ok(Some(ConfigEventResolution {
        source,
        effect,
        generation,
        superseded,
        observations,
    }))
}

/// Resolve the `PRICE_ORACLE` contract address for `ReserveInitialized`
/// dispatch, FRESH from `conn` on EVERY event: the row is registered OR
/// replaced by a `PriceOracleUpdated` apply (mainnet: block 16291126,
/// chunk 1 registers it mid-loop; a supported replacement updates it in
/// place) — mid-chunk and cross-chunk — so a run-start or chunk-start
/// snapshot would serve a stale oracle. Read-your-own-writes within the
/// chunk + prior chunks' committed writes are both visible on `conn`;
/// initial absence (no row yet) stays the loud error.
fn resolve_reserve_oracle_address(
    ctx: &mut ChunkContext<'_>,
) -> Result<Address, ConfigDispatchError> {
    let projected = ctx.substrate_mut().contract_address("PRICE_ORACLE")?;
    projected.and_then(|s| s.parse().ok()).ok_or_else(|| {
        ConfigDispatchError::DecodeShape(
            "ReserveInitialized: no PRICE_ORACLE contract resolved".to_string(),
        )
    })
}

/// Dispatch a single decoded config event to its handler + return the emitted
/// [`ConfigurationEffect`] (`None` for skipped/non-config events). Extracted from
/// [`dispatch_config_events`] to keep the loop fn under the 100-line
/// `clippy::too_many_lines` limit (the 14-arm match is naturally one unit).
async fn dispatch_single_config_event(
    decoded: &DecodedAaveEvent,
    ctx: &mut ChunkContext<'_>,
) -> Result<Option<ConfigurationEffect>, ConfigDispatchError> {
    let ev = match decoded {
        // ── the 8 sync handlers (no RPC) ──
        DecodedAaveEvent::ReserveDataUpdated(ev) => Some(dispatch_reserve_data_updated(ctx, ev)?),
        DecodedAaveEvent::UserEModeSet(ev) => Some(dispatch_user_e_mode_set(ctx, ev)?),
        DecodedAaveEvent::ReserveUsedAsCollateralEnabled(ev) => Some(
            dispatch_reserve_used_as_collateral(ctx, ev.reserve, ev.user, true)?,
        ),
        DecodedAaveEvent::ReserveUsedAsCollateralDisabled(ev) => Some(
            dispatch_reserve_used_as_collateral(ctx, ev.reserve, ev.user, false)?,
        ),
        DecodedAaveEvent::PriceOracleUpdated(ev) => Some(dispatch_price_oracle_updated(ctx, ev)?),
        DecodedAaveEvent::AssetSourceUpdated(ev) => dispatch_asset_source_updated(ctx, ev)?,
        DecodedAaveEvent::EModeCategoryAdded(ev) => Some(dispatch_e_mode_category_added(ctx, ev)?),
        DecodedAaveEvent::EModeAssetCategoryChanged(ev) => {
            Some(dispatch_e_mode_asset_category_changed(ctx, ev)?)
        }
        DecodedAaveEvent::AssetCollateralInEModeChanged(ev) => {
            Some(dispatch_asset_collateral_in_emode_changed(ctx, ev)?)
        }
        DecodedAaveEvent::DiscountPercentUpdated(ev) => {
            Some(dispatch_discount_percent_updated(ctx, ev)?)
        }
        DecodedAaveEvent::DiscountTokenUpdated(ev) => dispatch_discount_token_updated(ctx, ev)?,
        DecodedAaveEvent::DiscountRateStrategyUpdated(ev) => {
            dispatch_discount_rate_strategy_updated(ctx, ev)?
        }
        // ── the 2 async RPC handlers ──
        DecodedAaveEvent::CollateralConfigurationChanged(ev) => {
            Some(resolve_collateral_configuration(ctx, ev).await?)
        }
        DecodedAaveEvent::ReserveInitialized(ev) => {
            let oracle = resolve_reserve_oracle_address(ctx)?;
            Some(resolve_reserve_initialized(ctx, ev, oracle).await?)
        }
        // ── stkAAVE Staked/Redeem semantic events: NO balance-mutation
        // dispatch. They are not proxies for the zero-leg Transfers; the
        // Python never treated them that way (Staked/Redeem are fetched only
        // for classification in `fetch_stk_aave_events`). The decoders stay
        // (harmless, available for future classification). Balance mutation
        // flows through the Transfer arm below. ──
        DecodedAaveEvent::Staked(_) | DecodedAaveEvent::Redeem(_) => None,
        // ── stkAAVE `Transfer` arm (covers the zero-leg arms + the
        // neither-zero case via Option<i64>; scoped to the discount token). ──
        DecodedAaveEvent::Erc20Transfer(ev) => dispatch_stk_aave_transfer(ctx, ev).await?,
        // ── upgrade-transition config events ──────────────────
        // Delegated to `resolve_missing_variant_event` to keep this fn under
        // the 100-line `clippy::too_many_lines` limit.
        //
        // Operation events (Supply/Borrow/Mint/Burn/Transfer/...) + the
        // upgrade-transition events both fall through to the `_` arm. The
        // `resolve_missing_variant_event` fn matches on the six variants; for
        // operation events it returns `Ok(None)`.
        _ => resolve_missing_variant_event(decoded, ctx).await?,
    };
    Ok(ev)
}

/// Whether `id` names a proxy component this market tracks: the Pool or the
/// Pool Configurator. Any other `ProxyCreated` id names a component outside the
/// market's tracked roles, so its deployment is deliberately out of scope rather
/// than refused (the `035ce3da2` incentives-controller case). The receipt's
/// ownership census is the caller that needs this distinction.
#[must_use]
pub(super) fn tracks_proxy_id(id: &alloy::primitives::B256) -> bool {
    id.as_slice() == revision::POOL_PROXY_ID
        || id.as_slice() == revision::POOL_CONFIGURATOR_PROXY_ID
}

/// Resolve the upgrade-transition config events (`Upgraded`,
/// `PoolUpdated`, `PoolConfiguratorUpdated`, `PoolDataProviderUpdated`,
/// `AddressSet`, `ProxyCreated`). Extracted from
/// [`dispatch_single_config_event`] to keep that fn under the 100-line
/// `clippy::too_many_lines` limit. Returns `Ok(None)` for other events
/// (operation events) and for `ProxyCreated` ids outside the tracked
/// Pool and Pool Configurator components.
///
/// # Events
///
/// - `Upgraded` — RPC `ATOKEN_REVISION()`/`DEBT_TOKEN_REVISION()` + the
///   GHO-discount-deprecation side effect.
/// - `PoolUpdated`/`PoolConfiguratorUpdated` — RPC `*_REVISION()` on the new
///   address → `ContractRevisionUpdated` (revision ONLY — the parity gate).
/// - `PoolDataProviderUpdated` — pure-decode (INSERT when old==zero, else
///   UPDATE-by-old-address).
/// - `AddressSet` — ASCII-decode the bits32 id into the contract name; a
///   registration (`old == ZERO`) inserts the row, a rotation (`old != ZERO`)
///   replaces the existing row's address in place.
/// - `ProxyCreated` — match the id against the right-padded ASCII `b"POOL"`/
///   `b"POOL_CONFIGURATOR"`; RPC the revision on the impl address.
async fn resolve_missing_variant_event(
    decoded: &DecodedAaveEvent,
    ctx: &mut ChunkContext<'_>,
) -> Result<Option<ConfigurationEffect>, ConfigDispatchError> {
    let market_id = ctx.market_id();
    let ev = match decoded {
        DecodedAaveEvent::Upgraded(ev) => Some(resolve_upgraded(ctx, ev).await?),
        DecodedAaveEvent::PoolUpdated(ev) => Some(
            resolve_contract_revision_updated(ctx, ev.new_address, "POOL", "POOL_REVISION()")
                .await?,
        ),
        DecodedAaveEvent::PoolConfiguratorUpdated(ev) => Some(
            resolve_contract_revision_updated(
                ctx,
                ev.new_address,
                "POOL_CONFIGURATOR",
                "CONFIGURATOR_REVISION()",
            )
            .await?,
        ),
        DecodedAaveEvent::PoolDataProviderUpdated(ev) => {
            Some(ConfigurationEffect::PoolDataProviderUpdated {
                market_id,
                old_address: (ev.old_address != Address::ZERO).then(|| checksum(&ev.old_address)),
                new_address: checksum(&ev.new_address),
            })
        }
        DecodedAaveEvent::AddressSet(ev) => {
            let name = strip_trailing_nulls_from_ascii(&ev.id);
            if ev.old_address == Address::ZERO {
                // A fresh registration: INSERT the contract row under the
                // decoded name (unchanged behavior).
                Some(ConfigurationEffect::ContractInserted {
                    market_id,
                    name,
                    address: checksum(&ev.new_address),
                    revision: None,
                })
            } else {
                // An address rotation: replace the old row's `address` in
                // place — see [`ConfigurationEffect::ContractAddressChanged`] for
                // the disposition the schema convention dictates.
                Some(ConfigurationEffect::ContractAddressChanged {
                    market_id,
                    name,
                    old_address: checksum(&ev.old_address),
                    new_address: checksum(&ev.new_address),
                })
            }
        }
        DecodedAaveEvent::ProxyCreated(ev) => ctx
            .resolve_proxy_created(&ev.id, &ev.proxy_address, &ev.implementation_address)
            .await?
            .map(|resolved| ConfigurationEffect::ContractInserted {
                market_id,
                name: resolved.name,
                address: resolved.address,
                revision: Some(resolved.revision),
            }),
        // Events outside the six (operation events + the 10 already-handled
        // config events — unreachable from `dispatch_single_config_event`'s `_`
        // arm for the 10, reachable for the operation events).
        _ => None,
    };
    Ok(ev)
}

// ── RPC helpers (hand-encoded calldata — no degenbot-abi helper) ──

/// Encode a single-`address`-arg `eth_call`: 4-byte selector
/// (`keccak256(sig)[0..4]`) + 32-byte left-padded address. For
/// `getConfiguration(address)`, `getSourceOfAsset(address)`,
/// `getDiscountPercent(address)`.
pub(crate) fn encode_single_address_call(sig: &str, addr: &Address) -> Bytes {
    let selector = &keccak256(sig.as_bytes())[..4];
    let mut calldata = Vec::with_capacity(36);
    calldata.extend_from_slice(selector);
    calldata.extend_from_slice(&[0u8; 12]); // left-pad the address to 32 bytes
    calldata.extend_from_slice(addr.as_slice());
    Bytes::from(calldata)
}

/// Encode a no-arg `eth_call`: 4-byte selector only. For
/// `ATOKEN_REVISION()`, `DEBT_TOKEN_REVISION()`.
pub(crate) fn encode_no_arg_call(sig: &str) -> Bytes {
    Bytes::from(keccak256(sig.as_bytes())[..4].to_vec())
}

/// Pad a 20-byte address to a 32-byte topic (left-padded with zeros). For
/// constructing fixture log topics for the discount pre-pass tests.
#[cfg(test)]
fn pad_address(addr: &Address) -> alloy::primitives::B256 {
    let mut word = [0u8; 32];
    word[12..].copy_from_slice(addr.as_slice());
    alloy::primitives::B256::from(word)
}

// ── the multicall batching seam ────────────────────────────────────────────

/// Run a set of same-block read-only `eth_call`s in ONE transport pass when
/// 2+ are pending, or as the exact single sequential `eth_call` when exactly
/// one is — the config dispatch's batching seam.
///
/// The batch rides the anchored read view's own
/// [`BlockReads::batch`] (`aggregate3`, `allowFailure = true` — the liquidity
/// verifier's idiom), so the whole pass is pinned to the transaction's exact
/// block hash (EIP-1898): a node without that capability refuses the pass, and
/// no leg degrades to a number-addressed read. A
/// reverted sub-call is a HARD error here, never a silent default: the
/// sequential reads this replaces propagate an `eth_call` failure as
/// [`ConfigDispatchError::Rpc`] (the chunk rolls back), and the batch preserves
/// that contract. The classification is the batch's own — a revert arrives as a
/// typed sub-call outcome (Multicall3 has no JSON-RPC error body for one) while
/// the batch's transport faults propagate verbatim, so an outage reads as the
/// provider error it is instead of as a fan of reverts. A batch of one degrades
/// to the direct call so a single-call dispatch keeps its exact wire shape — a
/// 1-call `aggregate3` wrapper would change the recorded request set for no
/// round-trip gain.
///
/// # Errors
///
/// Propagates the direct `eth_call`'s error (the 1-call shape), the batch's own
/// transport error, or fails on any sub-call that reverted.
pub(crate) async fn eth_calls_batched_or_direct(
    reads: &BlockReads<'_>,
    calls: &[(Address, Bytes)],
) -> Result<Vec<Bytes>, ConfigDispatchError> {
    match calls {
        [] => Ok(Vec::new()),
        [(target, data)] => {
            let ret = reads.call(*target, data.clone()).await?;
            Ok(vec![ret])
        }
        many => {
            let results = reads.batch(many).await?;
            let mut out = Vec::with_capacity(results.len());
            for (i, outcome) in results.into_iter().enumerate() {
                match outcome {
                    MulticallOutcome::Returned(ret) => out.push(ret),
                    MulticallOutcome::Reverted(_) => {
                        return Err(ConfigDispatchError::Rpc(
                            degenbot_core::errors::ProviderError::RpcError {
                                code: -32000,
                                message: format!(
                                    "multicall3 sub-call {i} of {} reverted (target {}); the sequential reads would have failed the chunk the same way",
                                    many.len(),
                                    checksum(&many[i].0)
                                ),
                            },
                        ));
                    }
                }
            }
            Ok(out)
        }
    }
}

/// Decode the first 32-byte word of an `eth_call` return as a `U256`.
pub(crate) fn word0_to_u256(ret: &[u8]) -> Option<U256> {
    if ret.len() < 32 {
        return None;
    }
    let mut buf = [0u8; 32];
    buf.copy_from_slice(&ret[0..32]);
    Some(U256::from_be_bytes::<32>(buf))
}

/// The strict [`word0_to_u256`]: a successful response carrying short return
/// data is malformed for a `uint256` read, never a zero value — the error
/// names the read + target so the abort is diagnosable.
pub(crate) fn require_word0_u256(
    ret: &[u8],
    read: &str,
    target: &Address,
) -> Result<U256, ConfigDispatchError> {
    word0_to_u256(ret).ok_or_else(|| {
        ConfigDispatchError::DecodeShape(format!(
            "{read} on {}: short return data ({} bytes, expected at least 32)",
            checksum(target),
            ret.len()
        ))
    })
}

/// The address fact an `address`-returning `eth_call` stated, with the two
/// decisions kept apart: an answer that names an address, an answer that names
/// no source, and — at the decode — a word that is no answer at all.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum AddressAnswer {
    /// A canonical `address` word naming a non-zero address.
    Value(Address),
    /// The canonical zero address: the contract stated "no source". That is an
    /// answer about the chain, not a failed read.
    ZeroSource,
}

impl AddressAnswer {
    /// The `aave_v3_assets.price_source` text this answer states.
    ///
    /// The zero-address fact is stored as a VALUE — the zero-address checksum —
    /// exactly as the `EModeCategoryAdded` arm stores the zero oracle on
    /// `aave_v3_emode_categories.price_source`: on both columns an address
    /// answer is a value, so a NULL means "this resolution stated no source" and
    /// never "the oracle answered zero". The write layer's UPDATE relies on that
    /// reading (`degenbot_db::write::pools`) to preserve a previously-resolved
    /// source when a pass states nothing.
    pub(crate) fn price_source(self) -> String {
        match self {
            Self::Value(addr) => checksum(&addr),
            Self::ZeroSource => checksum(&Address::ZERO),
        }
    }
}

/// Decode the return of an `address`-shaped read into the [`AddressAnswer`] it
/// states.
///
/// The word crosses Alloy's VALIDATING `address` decoder, so a return shorter
/// than one word and a word whose high twelve bytes are dirty are typed
/// refusals naming the read and the contract — never a zero source, which would
/// be an answer the contract never gave.
///
/// # Errors
///
/// [`ConfigDispatchError::AddressDecode`] naming the read and its target.
pub(crate) fn decode_address_return(
    ret: &[u8],
    read: &str,
    target: &Address,
) -> Result<AddressAnswer, ConfigDispatchError> {
    let addr =
        Address::abi_decode_validate(ret).map_err(|e| ConfigDispatchError::AddressDecode {
            read: read.to_string(),
            target: checksum(target),
            reason: e.to_string(),
        })?;
    Ok(if addr.is_zero() {
        AddressAnswer::ZeroSource
    } else {
        AddressAnswer::Value(addr)
    })
}

/// EIP-55 checksum an address (for DB storage + RPC addresses).
pub(crate) fn checksum(addr: &Address) -> String {
    degenbot_core::address_utils::address_to_checksum_string(addr)
}

/// Narrow a `U256` discount/revision answer to the signed 64-bit column domain
/// (`aave_v3_users.gho_discount` / `*_revision`): the ONE checked narrowing
/// every consumer shares. The Aave protocol caps the discount at 100% and
/// revisions at single digits, so the domain holds every legitimate answer; a
/// value outside it is a chain answer the column cannot represent.
///
/// # Errors
///
/// [`ConfigDispatchError::OutOfColumn`] naming the read and its target. A
/// `2^64 + 3` revision is never revision 3, and a `2^63` revision is never a
/// negative one.
pub(crate) fn discount_to_i64(
    v: U256,
    read: &str,
    target: &impl core::fmt::Display,
) -> Result<i64, ConfigDispatchError> {
    i64::try_from(v).map_err(|_| ConfigDispatchError::OutOfColumn {
        read: read.to_string(),
        target: target.to_string(),
        value: v,
    })
}

/// ASCII-decode a bytes32 + strip the trailing NUL bytes (the `AddressSet`
/// event's `id` topic). The bytes2 is left-aligned ASCII (the protocol writes the
/// contract name into the bytes32 + right-pads with zeros).
pub(crate) fn strip_trailing_nulls_from_ascii(id: &alloy::primitives::B256) -> String {
    let bytes = id.as_slice();
    let end = bytes.iter().rposition(|&b| b != 0).map_or(0, |p| p + 1);
    String::from_utf8_lossy(&bytes[..end]).into_owned()
}

#[expect(clippy::doc_markdown, clippy::expect_used, clippy::panic)]
#[cfg(test)]
#[expect(clippy::unwrap_used)]
mod tests {
    use super::asset_config::EIP_1967_IMPLEMENTATION_SLOT;
    use super::revision::{POOL_CONFIGURATOR_PROXY_ID, POOL_PROXY_ID};
    use super::*;
    use crate::updater::run::substrate::ChunkSubstrate;
    use alloy::primitives::{Bytes, Log as AlloyLog, B256};
    use alloy::rpc::types::Log;
    use degenbot_db::fixture::FixtureDb;
    use degenbot_decoders::aave_event_decoder::{
        AaveV3AddressSetEvent, AaveV3DiscountRateStrategyUpdatedEvent,
        AaveV3DiscountTokenUpdatedEvent, AaveV3Erc20TransferEvent, AaveV3ProxyCreatedEvent,
        AaveV3ReserveInitializedEvent,
    };
    use degenbot_rpc::provider::AlloyProvider;
    use rusqlite::{params, Connection};
    use std::path::Path;

    /// An in-memory writeable DB seeded with: a market (id=1, chain=1) + 1
    /// asset (underlying `0xUND`, aToken `0xATK`, vToken `0xVTK`) + 1 user
    /// (`0xUSR`, gho_discount=15) + a PRICE_ORACLE contract.
    fn db_seeded() -> (FixtureDb, Vec<u8>) {
        let (db, _state) = FixtureDb::open_for_writes(Path::new(":memory:")).unwrap();
        let conn = db.lock();
        conn.execute(
            "INSERT INTO aave_v3_markets (id, chain_id, name, active, last_update_block) \
             VALUES (1, 1, 'm', 1, NULL)",
            [],
        )
        .unwrap();
        // 3 erc20 tokens at stable addresses.
        let underlying =
            Address::from([0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 1]);
        let a_token = Address::from([0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 2]);
        let v_token = Address::from([0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 3]);
        let addr_str = |a: Address| degenbot_core::address_utils::address_to_checksum_string(&a);
        for (id, a) in [(1_i64, underlying), (2, a_token), (3, v_token)] {
            conn.execute(
                "INSERT INTO erc20_tokens (id, chain, address) VALUES (?1, 1, ?2)",
                params![id, addr_str(a)],
            )
            .unwrap();
        }
        conn.execute(
            "INSERT INTO aave_v3_assets \
                (id, market_id, underlying_asset_id, a_token_id, a_token_revision, \
                 v_token_id, v_token_revision, liquidity_index, liquidity_rate, \
                 borrow_index, borrow_rate) \
             VALUES (1, 1, 1, 2, 1, 3, 2, '0', '0', '0', '0')",
            [],
        )
        .unwrap();
        let user_addr = Address::repeat_byte(0x42);
        conn.execute(
            "INSERT INTO aave_v3_users (market_id, address, e_mode, gho_discount, isolation_mode_debt) \
             VALUES (1, ?1, 0, 15, '0')",
            params![addr_str(user_addr)],
        )
        .unwrap();
        // PRICE_ORACLE contract.
        let oracle_addr = Address::repeat_byte(0x99);
        conn.execute(
            "INSERT INTO aave_v3_contracts (id, market_id, name, address, revision) \
             VALUES (1, 1, 'PRICE_ORACLE', ?1, 1)",
            params![addr_str(oracle_addr)],
        )
        .unwrap();
        drop(conn);
        // Return the underlying address bytes for test fixture building.
        let _ = (underlying, a_token, v_token);
        (db, vec![])
    }

    /// Build a dispatch context over `conn` + `substrate` for the unit tests:
    /// a whole-range span (every test block sits inside it) and a dead-URL
    /// provider (the sync handlers never reach the wire).
    fn seed(conn: &Connection, users: &[Address]) -> ChunkSubstrate {
        crate::updater::run::seed::ChunkSeed::for_tests_users(conn, 1, 1, users).into_substrate()
    }

    fn ctx_for(substrate: &mut ChunkSubstrate) -> ChunkContext<'_> {
        ChunkContext::for_chunk(
            super::context::whole_range_span(),
            dummy_provider(),
            1,
            1,
            Address::ZERO,
            substrate,
        )
    }

    #[test]
    fn encode_single_address_call_is_selector_plus_padded_address() {
        let addr = Address::from([0xaa; 20]);
        let calldata = encode_single_address_call("getSourceOfAsset(address)", &addr);
        assert_eq!(calldata.len(), 36, "4-byte selector + 32-byte address");
        // the address is in the last 20 bytes (left-padded by 12 zeros).
        assert_eq!(&calldata[16..36], addr.as_slice());
        // the selector is the first 4 bytes of keccak256("getSourceOfAsset(address)").
        let expected_selector = &keccak256("getSourceOfAsset(address)".as_bytes())[..4];
        assert_eq!(&calldata[0..4], expected_selector);
    }

    #[test]
    fn encode_no_arg_call_is_selector_only() {
        let calldata = encode_no_arg_call("ATOKEN_REVISION()");
        assert_eq!(calldata.len(), 4);
        let expected = &keccak256("ATOKEN_REVISION()".as_bytes())[..4];
        assert_eq!(&calldata[..], expected);
    }

    #[test]
    fn word0_to_u256_decodes_first_32_bytes() {
        let mut bytes = vec![0u8; 64];
        bytes[29] = 0x01;
        bytes[30] = 0x02;
        bytes[31] = 0x03;
        let v = word0_to_u256(&bytes).unwrap();
        assert_eq!(v, U256::from(0x01_0203));
    }

    #[test]
    fn word0_to_u256_returns_none_for_short_return() {
        assert!(word0_to_u256(&[0u8; 16]).is_none());
    }

    /// The oracle every codec test reads through (only its address is named in
    /// the refusals).
    fn codec_oracle() -> Address {
        Address::repeat_byte(0x99)
    }

    #[test]
    fn decode_address_return_zero_address_is_the_zero_source_answer() {
        let answer =
            decode_address_return(&[0u8; 32], "getSourceOfAsset(address)", &codec_oracle())
                .unwrap();

        assert_eq!(answer, AddressAnswer::ZeroSource);
        assert_eq!(
            answer.price_source(),
            checksum(&Address::ZERO),
            "the zero source is a value the column states"
        );
    }

    #[test]
    fn decode_address_return_nonzero_yields_the_checksummed_value() {
        let mut ret = vec![0u8; 32];
        ret[31] = 0x42;
        let answer =
            decode_address_return(&ret, "getSourceOfAsset(address)", &codec_oracle()).unwrap();

        let mut expected = [0u8; 20];
        expected[19] = 0x42;
        assert_eq!(answer, AddressAnswer::Value(Address::from(expected)));
        let s = answer.price_source();
        assert!(s.starts_with("0x"));
        assert_eq!(s.len(), 42);
        assert!(s.ends_with("42"));
    }

    /// A return shorter than one word is no answer at all: the refusal names the
    /// read and the contract, and it is never the zero source.
    #[test]
    fn decode_address_return_refuses_a_short_return() {
        for len in [0usize, 31] {
            let err = decode_address_return(
                &vec![0u8; len],
                "getSourceOfAsset(address)",
                &codec_oracle(),
            )
            .unwrap_err();

            let ConfigDispatchError::AddressDecode { read, target, .. } = err else {
                panic!("a {len}-byte address answer is a decode failure, got {err:?}");
            };
            assert!(
                read.contains("getSourceOfAsset"),
                "the refusal names the read"
            );
            assert_eq!(target, checksum(&codec_oracle()));
        }
    }

    /// The padding is part of the type: dirty high bytes are not an address.
    #[test]
    fn decode_address_return_refuses_a_dirty_word() {
        let mut ret = vec![0u8; 32];
        ret[0] = 0x01;
        ret[31] = 0x42;

        let err =
            decode_address_return(&ret, "getSourceOfAsset(address)", &codec_oracle()).unwrap_err();

        assert!(
            matches!(err, ConfigDispatchError::AddressDecode { .. }),
            "a dirty address word is a decode failure, got {err:?}"
        );
    }

    #[test]
    fn eip_1967_slot_matches_canonical_constant() {
        // The canonical EIP-1967 slot is
        // 0x360894a13ba1a3210667c828492db98dca3e2076cc3735a920a3ca505d382bbc.
        let mut expected = [0u8; 32];
        // parse the hex.
        let hex = "360894a13ba1a3210667c828492db98dca3e2076cc3735a920a3ca505d382bbc";
        for (i, byte) in hex.as_bytes().chunks(2).enumerate() {
            expected[i] = u8::from_str_radix(std::str::from_utf8(byte).unwrap(), 16).unwrap();
        }
        assert_eq!(
            EIP_1967_IMPLEMENTATION_SLOT,
            U256::from_be_bytes::<32>(expected),
            "the EIP-1967 implementation slot is the canonically-fixed value"
        );
    }

    #[test]
    fn build_discount_snapshot_path1_db_cache_reads_gho_discount() {
        // path #1: the user exists in aave_v3_users with gho_discount=15.
        // The snapshot should hold that value without any RPC (no provider
        // needed). We build a Mint log for the GHO vToken + the user.
        let (db, _seed) = db_seeded();
        let conn = db.lock();
        let vtoken_addr =
            Address::from([0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 3]);
        let user_addr = Address::repeat_byte(0x42);
        // AAVE_MINT_TOPIC — the mint event with topic[2] = onBehalfOf (the user).
        let mint_topic = degenbot_decoders::aave_event_decoder::AAVE_MINT_TOPIC;
        let inner = AlloyLog::new_unchecked(
            vtoken_addr,
            vec![mint_topic, B256::ZERO, pad_address(&user_addr)],
            Bytes::new(),
        );
        let log = Log {
            inner,
            block_hash: None,
            block_number: Some(100),
            block_timestamp: None,
            transaction_hash: None,
            transaction_index: None,
            log_index: Some(0),
            removed: false,
        };
        // vtoken_revision = 2 (< 4, so discount_supported); but path #1
        // resolves before the gate is checked. Build the snapshot via the
        // SHARED process runtime (degenbot_core::runtime::get_runtime()) —
        // no ad-hoc test runtime; the shared low-latency budget is exactly
        // right for a test bench.
        let provider = dummy_provider();
        let snapshot = degenbot_core::runtime::get_runtime()
            .block_on(build_discount_snapshot(
                // no live ledger read — path #1 doesn't RPC.
                &fixture_reads(&provider, 100),
                &[&log],
                Some(vtoken_addr),
                Some(2),
                &mut seed(&conn, &[user_addr]),
            ))
            .unwrap();
        assert_eq!(snapshot.get(&user_addr), Some(&U256::from(15)));
        drop(conn);
    }

    #[test]
    fn build_discount_snapshot_no_vtoken_returns_empty() {
        let (db, _) = db_seeded();
        let conn = db.lock();
        let provider = dummy_provider();
        let snapshot = degenbot_core::runtime::get_runtime()
            .block_on(build_discount_snapshot(
                &fixture_reads(&provider, 100),
                &[],
                None,
                Some(2),
                &mut seed(&conn, &[]),
            ))
            .unwrap();
        assert!(snapshot.is_empty());
    }

    #[test]
    fn build_discount_snapshot_v4_plus_zeros_path3() {
        // path #3: vtoken_revision >= 4 → discount deprecated → 0. The user
        // doesn't exist in DB (path #1 fails) → path #3 (not path #2 RPC).
        let (db, _seed) = db_seeded();
        let conn = db.lock();
        let vtoken_addr =
            Address::from([0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 3]);
        let fresh_user = Address::repeat_byte(0x77);
        let mint_topic = degenbot_decoders::aave_event_decoder::AAVE_MINT_TOPIC;
        let inner = AlloyLog::new_unchecked(
            vtoken_addr,
            vec![mint_topic, B256::ZERO, pad_address(&fresh_user)],
            Bytes::new(),
        );
        let log = Log {
            inner,
            block_hash: None,
            block_number: Some(100),
            block_timestamp: None,
            transaction_hash: None,
            transaction_index: None,
            log_index: Some(0),
            removed: false,
        };
        let provider = dummy_provider();
        let snapshot = degenbot_core::runtime::get_runtime()
            .block_on(build_discount_snapshot(
                &fixture_reads(&provider, 100),
                &[&log],
                Some(vtoken_addr),
                Some(4), // V4+ — discount deprecated.
                &mut seed(&conn, &[fresh_user]),
            ))
            .unwrap();
        assert_eq!(snapshot.get(&fresh_user), Some(&U256::ZERO));
        drop(conn);
    }

    /// Path #2's `getDiscountPercent` return carrying a short word is
    /// malformed — the snapshot build must abort naming the read + target,
    /// never record a zero discount.
    #[test]
    fn build_discount_snapshot_short_discount_return_aborts_naming_read_and_target() {
        let (db, _seed) = db_seeded();
        let conn = db.lock();
        let vtoken_addr =
            Address::from([0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 3]);
        let fresh_user = Address::repeat_byte(0x77);
        let mint_topic = degenbot_decoders::aave_event_decoder::AAVE_MINT_TOPIC;
        let inner = AlloyLog::new_unchecked(
            vtoken_addr,
            vec![mint_topic, B256::ZERO, pad_address(&fresh_user)],
            Bytes::new(),
        );
        let log = Log {
            inner,
            block_hash: None,
            block_number: Some(100),
            block_timestamp: None,
            transaction_hash: None,
            transaction_index: None,
            log_index: Some(0),
            removed: false,
        };
        let key = eth_call_key(
            &address_arg_input("getDiscountPercent(address)", &fresh_user),
            &format!("0x{}", alloy::hex::encode(vtoken_addr)),
            100,
        );
        let transport =
            CassetteReplayTransport::new(test_cassette(vec![(key, "0x01".to_string())]));
        let provider = transport.as_alloy_provider();
        let err = degenbot_core::runtime::get_runtime()
            .block_on(build_discount_snapshot(
                &fixture_reads(&provider, 100),
                &[&log],
                Some(vtoken_addr),
                Some(2),
                &mut seed(&conn, &[fresh_user]),
            ))
            .expect_err("a short getDiscountPercent return must abort, never record zero");
        match err {
            ConfigDispatchError::DecodeShape(msg) => {
                assert!(msg.contains("getDiscountPercent"), "names the read: {msg}");
                assert!(
                    msg.contains(&checksum(&vtoken_addr)),
                    "names the target: {msg}"
                );
            }
            other => panic!("expected DecodeShape, got {other:?}"),
        }
    }

    #[test]
    #[expect(clippy::too_many_lines)]
    fn captured_rev1_stk_aave_burn_applies_its_parent_balance_observation_first() {
        let (db, _state) = FixtureDb::open_for_writes(Path::new(":memory:")).unwrap();
        let discount_token: Address = "0x4da27a545c0c5B758a6BA100e3a049001de870f5"
            .parse()
            .unwrap();
        let from_user: Address = "0x6b62909aD3F315833a5e5062b670034A3016910b"
            .parse()
            .unwrap();
        let amount = U256::from(205_695_339_213_386_432_596_u128);
        {
            let conn = db.lock();
            conn.execute(
                "INSERT INTO aave_v3_markets (id, chain_id, name, active, last_update_block) \
                 VALUES (1, 1, 'm', 1, NULL)",
                [],
            )
            .unwrap();
            seed_gho_row(&conn, Some(Address::repeat_byte(0xa0)));
            conn.execute(
                "UPDATE aave_gho_tokens SET v_gho_discount_token = ?1 WHERE id = 1",
                params![checksum(&discount_token)],
            )
            .unwrap();
        }
        let conn = db.lock();
        let parent = B256::repeat_byte(0xaa);
        let key = eth_call_hash_key(
            &address_arg_input("balanceOf(address)", &from_user),
            &format!("0x{}", alloy::hex::encode(discount_token)),
            &format!("{parent}"),
        );
        let transport = CassetteReplayTransport::new(test_cassette_values(vec![
            ("[\"eth_chainId\",null]".to_string(), "\"0x1\"".to_string()),
            (
                header_key(17_699_304),
                format!(
                    "{{\"number\":\"17699304\",\"hash\":\"{parent}\",\"parentHash\":\"{}\"}}",
                    B256::repeat_byte(0x9f)
                ),
            ),
            (key, format!("\"0x{amount:064x}\"")),
        ]));
        let mut substrate = seed(&conn, &[from_user]);
        let mut ctx = ChunkContext::for_chunk(
            super::context::whole_range_span(),
            transport.as_alloy_provider(),
            1,
            1,
            Address::ZERO,
            &mut substrate,
        );
        ctx.begin_transaction_at(17_699_305);
        let log = Log {
            inner: AlloyLog::new_unchecked(
                discount_token,
                vec![
                    degenbot_decoders::aave_event_decoder::ERC20_TRANSFER_TOPIC,
                    from_user.into_word(),
                    Address::ZERO.into_word(),
                ],
                Bytes::from(amount.to_be_bytes::<32>().to_vec()),
            ),
            block_hash: None,
            block_number: Some(17_699_305),
            block_timestamp: None,
            transaction_hash: Some(
                "0x411a900563fd4bf5091a56651b22a0d621f0bd5d0319d05948a1510a6df12b1b"
                    .parse()
                    .unwrap(),
            ),
            transaction_index: Some(127),
            log_index: Some(328),
            removed: false,
        };
        let _prelude = degenbot_core::runtime::get_runtime()
            .block_on(ctx.begin_dispatch(&[&log]))
            .unwrap();
        let mut view = crate::projection::ProjectionView::new();
        let mut resolution =
            crate::updater::run::resolution::TransactionResolution::for_transaction(
                &mut ctx,
                &mut view,
                1,
                1,
                fixture_tx(17_699_305),
            );
        let deltas = degenbot_core::runtime::get_runtime()
            .block_on(resolution.apply_configuration(&[&log]))
            .unwrap();
        drop(resolution);

        assert_eq!(deltas.len(), 2);
        assert!(matches!(
            deltas[0].effect(),
            crate::projection::DeltaEffect::StkAaveBalanceObserved { balance, .. }
                if *balance == amount
        ));
        assert!(matches!(
            deltas[1].effect(),
            crate::projection::DeltaEffect::Configuration(
                crate::projection::ConfigurationEffect::StkAaveTransfer { .. }
            )
        ));
        assert_eq!(
            ctx.substrate_mut()
                .user_stk_aave_balance(&checksum(&from_user))
                .unwrap(),
            Some(Some(U256::ZERO))
        );
    }

    /// A stkAAVE `Transfer` whose NULL-balance backfill reads a short
    /// `balanceOf` word must abort the dispatch (the event never applies),
    /// never backfill a zero balance.
    #[test]
    fn stk_aave_transfer_short_balance_return_aborts_naming_read_and_target() {
        let (db, _state) = FixtureDb::open_for_writes(Path::new(":memory:")).unwrap();
        let gho_vtoken = Address::from([0xa0; 20]);
        let discount_token = Address::from([0xd1; 20]);
        let from_user = Address::repeat_byte(0x51);
        let to_user = Address::repeat_byte(0x52);
        {
            let conn = db.lock();
            conn.execute(
                "INSERT INTO aave_v3_markets (id, chain_id, name, active, last_update_block) \
                 VALUES (1, 1, 'm', 1, NULL)",
                [],
            )
            .unwrap();
            seed_gho_row(&conn, Some(gho_vtoken));
            conn.execute(
                "UPDATE aave_gho_tokens SET v_gho_discount_token = ?1 WHERE id = 1",
                params![checksum(&discount_token)],
            )
            .unwrap();
        }
        let conn = db.lock();
        // The stkAAVE seed reads at the transaction's exact PARENT anchor, so
        // the ledger carries the parent header plus the hash-pinned balance.
        let parent = B256::repeat_byte(0xaa);
        let key = eth_call_hash_key(
            &address_arg_input("balanceOf(address)", &from_user),
            &format!("0x{}", alloy::hex::encode(discount_token)),
            &format!("{parent}"),
        );
        let transport = CassetteReplayTransport::new(test_cassette_values(vec![
            ("[\"eth_chainId\",null]".to_string(), "\"0x1\"".to_string()),
            (
                header_key(99),
                format!(
                    "{{\"number\":\"99\",\"hash\":\"{parent}\",\"parentHash\":\"{}\"}}",
                    B256::repeat_byte(0x9f)
                ),
            ),
            (key, "\"0x01\"".to_string()),
        ]));
        let mut substrate = seed(&conn, &[from_user, to_user]);
        let mut ctx = ChunkContext::for_chunk(
            super::context::whole_range_span(),
            transport.as_alloy_provider(),
            1,
            1,
            Address::ZERO,
            &mut substrate,
        );
        ctx.begin_transaction_at(100);
        let ev = AaveV3Erc20TransferEvent {
            token_address: discount_token,
            from: from_user,
            to: to_user,
            value: U256::from(5),
        };
        let err = degenbot_core::runtime::get_runtime()
            .block_on(dispatch_stk_aave_transfer(&mut ctx, &ev))
            .expect_err("a short balanceOf return must abort the dispatch, never backfill zero");
        match err {
            ConfigDispatchError::DecodeShape(msg) => {
                assert!(msg.contains("balanceOf"), "names the read: {msg}");
                assert!(
                    msg.contains(&checksum(&discount_token)),
                    "names the target: {msg}"
                );
            }
            other => panic!("expected DecodeShape, got {other:?}"),
        }
    }

    /// A dummy `AlloyProvider` pointing at a dead URL. Used for path #1 / #3
    /// tests (which short-circuit before any `eth_call`). Path #2 tests need
    /// a live node + are `#[ignore]`-gated.
    fn dummy_provider() -> AlloyProvider {
        // Construct pointing at a dead URL; the path #1 / #3 tests never RPC.
        // Rides the shared process runtime — tests are exactly the callers
        // its low-latency budget serves.
        degenbot_core::runtime::get_runtime()
            .block_on(AlloyProvider::new("http://127.0.0.1:1", 1))
            .expect("a dead-URL provider constructs without contact")
    }

    // ── the 8 sync dispatch handler tests ───────────────────────────────

    #[test]
    fn dispatch_reserve_data_updated_resolves_asset_id() {
        let (db, _) = db_seeded();
        let conn = db.lock();
        let underlying =
            Address::from([0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 1]);
        let ev = degenbot_decoders::aave_event_decoder::AaveV3ReserveDataUpdatedEvent {
            pool_address: Address::ZERO,
            reserve: underlying,
            liquidity_rate: U256::from(100),
            stable_borrow_rate: U256::ZERO,
            variable_borrow_rate: U256::from(200),
            liquidity_index: U256::from(300),
            variable_borrow_index: U256::from(400),
        };
        let mut substrate = seed(&conn, &[]);
        let mut ctx = ctx_for(&mut substrate);
        ctx.begin_transaction_at(100);
        let chunk_ev = dispatch_reserve_data_updated(&mut ctx, &ev).unwrap();
        match chunk_ev {
            ConfigurationEffect::ReserveDataUpdated {
                asset_id,
                liquidity_rate,
                variable_borrow_rate,
                liquidity_index,
                variable_borrow_index,
                block_number,
            } => {
                assert_eq!(asset_id, 1);
                assert_eq!(liquidity_rate, U256::from(100));
                assert_eq!(variable_borrow_rate, U256::from(200));
                assert_eq!(liquidity_index, U256::from(300));
                assert_eq!(variable_borrow_index, U256::from(400));
                assert_eq!(block_number, 100);
            }
            other => panic!("expected ReserveDataUpdated, got {other:?}"),
        }
    }

    #[test]
    fn dispatch_reserve_data_updated_missing_asset_errors() {
        let (db, _) = db_seeded();
        let conn = db.lock();
        let ev = degenbot_decoders::aave_event_decoder::AaveV3ReserveDataUpdatedEvent {
            pool_address: Address::ZERO,
            reserve: Address::repeat_byte(0xff), // no asset at this underlying.
            liquidity_rate: U256::ZERO,
            stable_borrow_rate: U256::ZERO,
            variable_borrow_rate: U256::ZERO,
            liquidity_index: U256::ZERO,
            variable_borrow_index: U256::ZERO,
        };
        let mut substrate = seed(&conn, &[]);
        let mut ctx = ctx_for(&mut substrate);
        ctx.begin_transaction_at(100);
        assert!(dispatch_reserve_data_updated(&mut ctx, &ev).is_err());
    }

    /// An `AssetSourceUpdated` naming an asset this chunk never initializes is
    /// a refusal, not a silent drop: no later `ReserveInitialized` in the chunk
    /// can restate the source it states, so the event's only evidence is the
    /// event itself, and the seed holds no row to position it against.
    #[test]
    fn dispatch_asset_source_updated_for_an_uninterned_asset_refuses() {
        let (db, _) = db_seeded();
        let conn = db.lock();
        let asset = Address::repeat_byte(0xff);
        let ev = degenbot_decoders::aave_event_decoder::AaveV3AssetSourceUpdatedEvent {
            oracle_address: Address::repeat_byte(0x99),
            asset,
            source: Address::repeat_byte(0x81),
        };
        let mut substrate = seed(&conn, &[]);
        let mut ctx = ctx_for(&mut substrate);

        let err = dispatch_asset_source_updated(&mut ctx, &ev)
            .expect_err("an asset outside the seed has no position to state the source at");

        assert!(
            matches!(err, ConfigDispatchError::IncompleteSeed(_)),
            "the refusal is the seed's own typed miss, got {err:?}"
        );
        let message = err.to_string();
        assert!(message.contains("market 1"), "names the market: {message}");
        assert!(
            message.contains(&checksum(&asset)),
            "names the underlying: {message}"
        );
    }

    /// A fresh-market cold-boot sees `AssetSourceUpdated` for a reserve whose
    /// `ReserveInitialized` is later in the same chunk (mainnet block 16496792:
    /// `AssetSourceUpdated` at logIdx 409, `ReserveInitialized` at logIdx 413).
    /// The seed interned that reserve, so the event states its source at its own
    /// position against the interned asset — the chunk's evidence records the
    /// event instead of dropping it and relying on a later read.
    #[test]
    fn dispatch_asset_source_updated_before_its_reserve_initialized_states_the_interned_asset() {
        let (db, _) = db_seeded();
        let conn = db.lock();
        let underlying = reserve_init_tokens()[0].0;
        let source = Address::repeat_byte(0x81);
        let mut substrate = seed_with_reserve(&conn, &[]);
        let interned = substrate
            .reserve(&checksum(&underlying))
            .expect("the fixture seed interned this reserve")
            .asset_id;
        let ev = degenbot_decoders::aave_event_decoder::AaveV3AssetSourceUpdatedEvent {
            oracle_address: Address::repeat_byte(0x99),
            asset: underlying,
            source,
        };
        let mut ctx = ctx_for(&mut substrate);

        let out = dispatch_asset_source_updated(&mut ctx, &ev)
            .expect("an interned reserve positions the event at its own log");

        match out {
            Some(ConfigurationEffect::AssetSourceUpdated {
                asset_id,
                source_address,
            }) => {
                assert_eq!(asset_id, interned);
                assert_eq!(source_address, checksum(&source));
            }
            other => panic!("expected Some(AssetSourceUpdated), got {other:?}"),
        }
    }

    /// The existing-asset path: when the asset EXISTS, `AssetSourceUpdated`
    /// dispatches normally (the later-update case), never over-skipping.
    #[test]
    fn dispatch_asset_source_updated_existing_asset_dispatches() {
        let (db, _) = db_seeded();
        let conn = db.lock();
        let underlying =
            Address::from([0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 1]);
        let ev = degenbot_decoders::aave_event_decoder::AaveV3AssetSourceUpdatedEvent {
            oracle_address: Address::repeat_byte(0x99),
            asset: underlying, // db_seeded's asset id 1.
            source: Address::repeat_byte(0x81),
        };
        let mut substrate = seed(&conn, &[]);
        let mut ctx = ctx_for(&mut substrate);
        let out = dispatch_asset_source_updated(&mut ctx, &ev).unwrap();
        match out {
            Some(ConfigurationEffect::AssetSourceUpdated {
                asset_id,
                source_address,
            }) => {
                assert_eq!(asset_id, 1);
                assert!(source_address.starts_with("0x81"));
            }
            other => panic!("expected Some(AssetSourceUpdated), got {other:?}"),
        }
    }

    #[test]
    fn dispatch_user_e_mode_set_creates_user_and_sets_emode() {
        let (db, _) = db_seeded();
        let conn = db.lock();
        let fresh_user = Address::repeat_byte(0xab);
        let ev = degenbot_decoders::aave_event_decoder::AaveV3UserEModeSetEvent {
            pool_address: Address::ZERO,
            user: fresh_user,
            category_id: 2,
        };
        let mut substrate = seed(&conn, &[fresh_user]);
        let mut ctx = ctx_for(&mut substrate);
        let chunk_ev = dispatch_user_e_mode_set(&mut ctx, &ev).unwrap();
        match chunk_ev {
            ConfigurationEffect::UserEModeSet { e_mode, .. } => assert_eq!(e_mode, 2),
            other => panic!("expected UserEModeSet, got {other:?}"),
        }
    }

    #[test]
    fn dispatch_price_oracle_updated_emits_new_address() {
        let (db, _) = db_seeded();
        let conn = db.lock();
        let new_oracle = Address::repeat_byte(0x55);
        let ev = degenbot_decoders::aave_event_decoder::AaveV3ConfigAddressPairEvent {
            address_provider: Address::ZERO,
            old_address: Address::ZERO,
            new_address: new_oracle,
        };
        let mut substrate = seed(&conn, &[]);
        let mut ctx = ctx_for(&mut substrate);
        let chunk_ev = dispatch_price_oracle_updated(&mut ctx, &ev).unwrap();
        match chunk_ev {
            ConfigurationEffect::PriceOracleUpdated {
                market_id,
                new_oracle_address,
            } => {
                assert_eq!(market_id, 1);
                assert_eq!(new_oracle_address.len(), 42);
            }
            other => panic!("expected PriceOracleUpdated, got {other:?}"),
        }
    }

    /// The `Some(A) -> Some(B)` regression, driven through the REAL
    /// `ReserveInitialized` dispatch: a mid-run `PriceOracleUpdated`
    /// replacement must repoint the NEXT event's `getSourceOfAsset` RPC at
    /// the replacement oracle. The cassette answers `getSourceOfAsset` ONLY
    /// on the replacement address — a resolution served from the stale
    /// run-start cache is a loud fixture miss, never a silent success.
    #[test]
    fn price_oracle_updated_mid_run_repoints_the_next_reserve_initializeds_source_read() {
        let (db, _) = db_seeded();
        let conn = db.lock();
        let replacement_oracle = Address::repeat_byte(0xaa);
        FixtureDb::apply_price_oracle_updated_on_conn(&conn, 1, &checksum(&replacement_oracle))
            .unwrap();

        let transport = CassetteReplayTransport::new(test_cassette(reserve_init_entries_oracle(
            true,
            &replacement_oracle,
        )));
        let mut substrate = seed_with_reserve(&conn, &[]);
        let mut ctx = ChunkContext::for_chunk(
            super::context::whole_range_span(),
            transport.as_alloy_provider(),
            1,
            1,
            Address::ZERO,
            &mut substrate,
        );
        ctx.begin_transaction_at(100);
        let decoded = DecodedAaveEvent::ReserveInitialized(reserve_initialized_event());
        let ev = degenbot_core::runtime::get_runtime()
            .block_on(super::dispatch_single_config_event(&decoded, &mut ctx))
            .expect(
                "the dispatch must resolve the oracle FRESH from conn; a stale run-start cache \
                 would call the OLD oracle and miss the ledger loudly",
            );
        match ev {
            Some(ConfigurationEffect::ReserveInitialized { price_source, .. }) => {
                assert_eq!(
                    price_source.as_deref(),
                    Some(checksum(&Address::repeat_byte(0xc1)).as_str()),
                    "the getSourceOfAsset answer came from the REPLACEMENT oracle's RPC"
                );
            }
            other => panic!("expected ReserveInitialized, got {other:?}"),
        }
    }

    #[test]
    fn dispatch_e_mode_category_added_emits_full_fields() {
        let (db, _) = db_seeded();
        let conn = db.lock();
        let oracle = Address::repeat_byte(0x33);
        let ev = degenbot_decoders::aave_event_decoder::AaveV3EModeCategoryAddedEvent {
            pool_configurator_address: Address::ZERO,
            category_id: 1,
            ltv: U256::from(8000),
            liquidation_threshold: U256::from(8500),
            liquidation_bonus: U256::from(10500),
            oracle,
            label: "stablecoins".to_string(),
        };
        let mut substrate = seed(&conn, &[]);
        let mut ctx = ctx_for(&mut substrate);
        let chunk_ev = dispatch_e_mode_category_added(&mut ctx, &ev).unwrap();
        match chunk_ev {
            ConfigurationEffect::EModeCategoryAdded {
                market_id,
                category_id,
                ltv,
                liquidation_threshold,
                liquidation_bonus,
                price_source,
                label,
            } => {
                assert_eq!(market_id, 1);
                assert_eq!(category_id, 1);
                assert_eq!(ltv, 8000);
                assert_eq!(liquidation_threshold, 8500);
                assert_eq!(liquidation_bonus, 10500);
                assert!(price_source.is_some(), "oracle is non-zero → Some");
                assert_eq!(label, "stablecoins");
            }
            other => panic!("expected EModeCategoryAdded, got {other:?}"),
        }
    }

    #[test]
    fn dispatch_e_mode_category_added_zero_oracle_yields_zero_address_string() {
        // Parity-directed behavior: when EModeCategoryAdded emits
        // `oracle = Address::ZERO` (the canonical Aave V3 "no specific price
        // oracle" sentinel), Rust MUST emit `price_source =
        // Some("0x0000000000000000000000000000000000000000")` — the Python
        // gold stores the checksummed zero address (web3's truthiness check
        // on the decoded address string passes it through
        // `get_checksum_address`).
        // Without this, Rust stores NULL — a 1-row byte-divergence vs Python
        // gold on `aave_v3_emode_categories.price_source` (surfaced by the
        // full-schema-diff at the 16591070 parity gate).
        let (db, _) = db_seeded();
        let conn = db.lock();
        let ev = degenbot_decoders::aave_event_decoder::AaveV3EModeCategoryAddedEvent {
            pool_configurator_address: Address::ZERO,
            category_id: 1,
            ltv: U256::from(8000),
            liquidation_threshold: U256::from(8500),
            liquidation_bonus: U256::from(10500),
            oracle: Address::ZERO,
            label: String::new(),
        };
        let mut substrate = seed(&conn, &[]);
        let mut ctx = ctx_for(&mut substrate);
        let chunk_ev = dispatch_e_mode_category_added(&mut ctx, &ev).unwrap();
        match chunk_ev {
            ConfigurationEffect::EModeCategoryAdded { price_source, .. } => {
                assert_eq!(
                    price_source.as_deref(),
                    Some("0x0000000000000000000000000000000000000000"),
                    "zero oracle → Some(zero-address checksum string), matching Python gold"
                );
            }
            other => panic!("expected EModeCategoryAdded, got {other:?}"),
        }
    }

    #[test]
    fn dispatch_discount_percent_updated_clamps_to_i64() {
        let (db, _) = db_seeded();
        let conn = db.lock();
        let user = Address::repeat_byte(0x42);
        let ev = degenbot_decoders::aave_event_decoder::AaveV3DiscountPercentUpdatedEvent {
            v_token_address: Address::ZERO,
            user,
            old_discount_percent: U256::from(10),
            new_discount_percent: U256::from(25),
        };
        let mut substrate = seed(&conn, &[]);
        let mut ctx = ctx_for(&mut substrate);
        ctx.begin_transaction_at(100);
        let chunk_ev = dispatch_discount_percent_updated(&mut ctx, &ev).unwrap();
        match chunk_ev {
            ConfigurationEffect::GhoDiscountPercentUpdated {
                new_discount_percent,
                ..
            } => {
                assert_eq!(new_discount_percent, 25);
            }
            other => panic!("expected GhoDiscountPercentUpdated, got {other:?}"),
        }
    }

    /// Parity-gate pin: the gate is `revision < 4`, read from the revision
    /// policy's one threshold rather than restated here.
    #[test]
    fn is_discount_supported_gate_is_revision_lt_4() {
        use crate::updater::revision::{gho_discount_retired, RevisionChange};

        assert_eq!(
            RevisionChange::GhoDiscountRetirement.introduced_at(),
            4,
            "the vToken revision that retires the discount"
        );
        assert!(
            [0_u32, 1, 2, 3].iter().all(|r| !gho_discount_retired(*r)),
            "V1/V2/V3 support discount"
        );
        assert!(
            [4_u32, 5, 6].iter().all(|r| gho_discount_retired(*r)),
            "V4+ deprecates"
        );
    }

    // ── the pure-decode tests ─────────────────────────────────

    #[test]
    fn strip_trailing_nulls_from_ascii_decodes_pool() {
        // The AddressSet `id` = right-padded ASCII bytes32 (a parity-gate finding: NOT
        // keccak256). The Python: `contract_id_bytes.decode("ascii").strip("\0")`.
        let mut id = [0u8; 32];
        id[..4].copy_from_slice(b"POOL");
        assert_eq!(strip_trailing_nulls_from_ascii(&B256::from(id)), "POOL");
    }

    #[test]
    fn strip_trailing_nulls_from_ascii_decodes_long_string() {
        let mut id = [0u8; 32];
        id[..17].copy_from_slice(b"POOL_CONFIGURATOR");
        assert_eq!(
            strip_trailing_nulls_from_ascii(&B256::from(id)),
            "POOL_CONFIGURATOR"
        );
    }

    #[test]
    fn strip_trailing_nulls_from_ascii_all_zeros_yields_empty() {
        assert_eq!(strip_trailing_nulls_from_ascii(&B256::ZERO), "");
    }

    #[test]
    fn proxy_id_consts_are_right_padded_ascii_not_keccak() {
        // Parity-gate finding: the Python's
        // `eth_abi.abi.encode(["bytes32"], [b"POOL"])` is right-padded ASCII,
        // NOT `keccak256("POOL")`. Pin this so a future refactor doesn't
        // accidentally switch to keccak256 (which would break the proxy-id
        // match for the Aave PoolAddressesProvider).
        assert_eq!(&POOL_PROXY_ID[..4], b"POOL");
        assert!(POOL_PROXY_ID[4..].iter().all(|&b| b == 0));
        assert_eq!(&POOL_CONFIGURATOR_PROXY_ID[..17], b"POOL_CONFIGURATOR");
        assert!(POOL_CONFIGURATOR_PROXY_ID[17..].iter().all(|&b| b == 0));
    }

    // ── the `AddressSet` arms (registration + address rotation) ─────────

    /// A right-padded ASCII bytes32 id for `name` (the AddressSet `id` shape).
    fn ascii_id(name: &str) -> B256 {
        let mut id = [0u8; 32];
        id[..name.len()].copy_from_slice(name.as_bytes());
        B256::from(id)
    }

    /// The `AddressSet` registration arm: `old == ZERO` emits a
    /// `ContractInserted`, and applying it lands exactly one `aave_v3_contracts`
    /// row under the ASCII-decoded name (with a NULL revision — no revision
    /// RPC on this path).
    #[test]
    fn address_set_registration_inserts_a_contract_row() {
        let (db, _) = db_seeded();
        let conn = db.lock();
        let new_addr = Address::repeat_byte(0x71);
        let mut substrate = seed(&conn, &[]);
        let mut ctx = ctx_for(&mut substrate);
        ctx.begin_transaction_at(100);
        let decoded = DecodedAaveEvent::AddressSet(AaveV3AddressSetEvent {
            address_provider: Address::ZERO,
            id: ascii_id("POOL"),
            old_address: Address::ZERO,
            new_address: new_addr,
        });
        let ev = degenbot_core::runtime::get_runtime()
            .block_on(resolve_missing_variant_event(&decoded, &mut ctx))
            .unwrap()
            .expect("a registration emits a chunk event");
        match &ev {
            ConfigurationEffect::ContractInserted {
                name,
                address,
                revision,
                ..
            } => {
                assert_eq!(name.as_str(), "POOL");
                assert_eq!(address.as_str(), checksum(&new_addr));
                assert!(revision.is_none(), "AddressSet fetches no revision");
            }
            other => panic!("expected ContractInserted, got {other:?}"),
        }
        ctx.apply_effects_for_test(&conn, std::slice::from_ref(&ev))
            .unwrap();
        let (addr, rev): (String, Option<i64>) = conn
            .query_row(
                "SELECT address, revision FROM aave_v3_contracts \
                 WHERE market_id = 1 AND name = 'POOL'",
                [],
                |r| Ok((r.get(0)?, r.get(1)?)),
            )
            .unwrap();
        assert_eq!(addr, checksum(&new_addr));
        assert!(rev.is_none());
    }

    /// The address-ROTATION arm (`old != ZERO`): the existing row's `address`
    /// is replaced IN PLACE (old-row disposition), its `revision` is left
    /// untouched, and NO second row appears (no supersede/duplicate).
    #[test]
    fn address_set_rotation_replaces_the_row_address_in_place() {
        let (db, _) = db_seeded();
        let conn = db.lock();
        let old_addr = Address::repeat_byte(0x51);
        let new_addr = Address::repeat_byte(0x52);
        conn.execute(
            "INSERT INTO aave_v3_contracts (market_id, name, address, revision) \
             VALUES (1, 'POOL', ?1, 7)",
            params![checksum(&old_addr)],
        )
        .unwrap();
        let mut substrate = seed(&conn, &[]);
        let mut ctx = ctx_for(&mut substrate);
        ctx.begin_transaction_at(100);
        let decoded = DecodedAaveEvent::AddressSet(AaveV3AddressSetEvent {
            address_provider: Address::ZERO,
            id: ascii_id("POOL"),
            old_address: old_addr,
            new_address: new_addr,
        });
        let ev = degenbot_core::runtime::get_runtime()
            .block_on(resolve_missing_variant_event(&decoded, &mut ctx))
            .unwrap()
            .expect("a rotation emits a chunk event");
        match &ev {
            ConfigurationEffect::ContractAddressChanged {
                name,
                old_address,
                new_address,
                ..
            } => {
                assert_eq!(name.as_str(), "POOL");
                assert_eq!(old_address.as_str(), checksum(&old_addr));
                assert_eq!(new_address.as_str(), checksum(&new_addr));
            }
            other => panic!("expected ContractAddressChanged, got {other:?}"),
        }
        ctx.apply_effects_for_test(&conn, std::slice::from_ref(&ev))
            .unwrap();
        // The old row moved to the new address; its revision is untouched;
        // replace-in-place leaves exactly one row.
        let (addr, rev): (String, Option<i64>) = conn
            .query_row(
                "SELECT address, revision FROM aave_v3_contracts \
                 WHERE market_id = 1 AND name = 'POOL'",
                [],
                |r| Ok((r.get(0)?, r.get(1)?)),
            )
            .unwrap();
        assert_eq!(
            addr,
            checksum(&new_addr),
            "the row moved to the new address"
        );
        assert_eq!(rev, Some(7), "a rotation does not change the revision");
        let total: i64 = conn
            .query_row(
                "SELECT COUNT(*) FROM aave_v3_contracts \
                 WHERE market_id = 1 AND name = 'POOL'",
                [],
                |r| r.get(0),
            )
            .unwrap();
        assert_eq!(total, 1, "replace-in-place, not supersede: one row remains");
    }

    /// Event order within a tx: a registration (earlier log) applies BEFORE
    /// the rotation (later log) that targets the address it left behind —
    /// the read-your-own-writes order the dispatch loop enforces.
    #[test]
    fn address_set_registration_then_rotation_in_tx_order() {
        let (db, _) = db_seeded();
        let conn = db.lock();
        let first = Address::repeat_byte(0x61);
        let second = Address::repeat_byte(0x62);
        let mut substrate = seed(&conn, &[]);
        let mut ctx = ctx_for(&mut substrate);
        ctx.begin_transaction_at(100);
        let registration = DecodedAaveEvent::AddressSet(AaveV3AddressSetEvent {
            address_provider: Address::ZERO,
            id: ascii_id("POOL"),
            old_address: Address::ZERO,
            new_address: first,
        });
        let rotation = DecodedAaveEvent::AddressSet(AaveV3AddressSetEvent {
            address_provider: Address::ZERO,
            id: ascii_id("POOL"),
            old_address: first,
            new_address: second,
        });
        for decoded in [&registration, &rotation] {
            let ev = degenbot_core::runtime::get_runtime()
                .block_on(resolve_missing_variant_event(decoded, &mut ctx))
                .unwrap()
                .expect("each log emits a chunk event");
            ctx.apply_effects_for_test(&conn, std::slice::from_ref(&ev))
                .unwrap();
        }
        let address: String = conn
            .query_row(
                "SELECT address FROM aave_v3_contracts \
                 WHERE market_id = 1 AND name = 'POOL'",
                [],
                |r| r.get(0),
            )
            .unwrap();
        assert_eq!(
            address,
            checksum(&second),
            "the rotation lands on the address the registration left behind"
        );
    }

    // ── the `ProxyCreated` arms (tracked insert + unrelated no-op) ──

    /// The resolvable arm: a known proxy id resolves the contract
    /// name + the proxy address + the implementation's RPC-fetched revision,
    /// and applying the emitted event lands exactly one `aave_v3_contracts`
    /// row carrying that revision.
    #[test]
    fn proxy_created_resolvable_id_inserts_a_contract_row() {
        let (db, _) = db_seeded();
        let conn = db.lock();
        let proxy_addr = Address::repeat_byte(0x71);
        let implementation_addr = Address::repeat_byte(0x72);
        // The one read the resolver issues: `POOL_REVISION()` on the
        // implementation at block 100 (its canonical ledger-key form).
        let key = eth_call_key(
            &canonical_selector_input("POOL_REVISION()"),
            &format!("0x{}", alloy::hex::encode(implementation_addr)),
            100,
        );
        let transport =
            CassetteReplayTransport::new(test_cassette(vec![(key, word_result_hex(3))]));
        let mut substrate = seed(&conn, &[]);
        let mut ctx = ChunkContext::for_chunk(
            super::context::whole_range_span(),
            transport.as_alloy_provider(),
            1,
            1,
            Address::ZERO,
            &mut substrate,
        );
        ctx.begin_transaction_at(100);
        let decoded = DecodedAaveEvent::ProxyCreated(AaveV3ProxyCreatedEvent {
            address_provider: Address::ZERO,
            id: B256::from(POOL_PROXY_ID),
            proxy_address: proxy_addr,
            implementation_address: implementation_addr,
        });
        let ev = degenbot_core::runtime::get_runtime()
            .block_on(resolve_missing_variant_event(&decoded, &mut ctx))
            .unwrap()
            .expect("a resolvable proxy id emits a chunk event");
        match &ev {
            ConfigurationEffect::ContractInserted {
                name,
                address,
                revision,
                ..
            } => {
                assert_eq!(name.as_str(), "POOL");
                assert_eq!(address.as_str(), checksum(&proxy_addr));
                assert_eq!(*revision, Some(3), "the revision comes from the RPC");
            }
            other => panic!("expected ContractInserted, got {other:?}"),
        }
        ctx.apply_effects_for_test(&conn, std::slice::from_ref(&ev))
            .unwrap();
        let (addr, rev): (String, Option<i64>) = conn
            .query_row(
                "SELECT address, revision FROM aave_v3_contracts \
                 WHERE market_id = 1 AND name = 'POOL'",
                [],
                |r| Ok((r.get(0)?, r.get(1)?)),
            )
            .unwrap();
        assert_eq!(addr, checksum(&proxy_addr));
        assert_eq!(rev, Some(3));
        assert_eq!(transport.served_snapshot().served, 1, "one revision read");
    }

    /// An unrelated proxy component produces no event and no RPC.
    #[test]
    fn proxy_created_unrelated_id_is_ignored() {
        let (db, _) = db_seeded();
        let conn = db.lock();
        let proxy_addr = Address::repeat_byte(0x81);
        let implementation_addr = Address::repeat_byte(0x82);
        let unknown_id = B256::from([0x11u8; 32]);
        let mut substrate = seed(&conn, &[]);
        let mut ctx = ctx_for(&mut substrate);
        ctx.begin_transaction_at(100);
        let decoded = DecodedAaveEvent::ProxyCreated(AaveV3ProxyCreatedEvent {
            address_provider: Address::ZERO,
            id: unknown_id,
            proxy_address: proxy_addr,
            implementation_address: implementation_addr,
        });
        let event = degenbot_core::runtime::get_runtime()
            .block_on(resolve_missing_variant_event(&decoded, &mut ctx))
            .unwrap();
        assert!(event.is_none());
    }

    // ── Discount-event emitter-validation guard ────────────────────────
    // The dispatch returns Ok(None) when (a) the GHO asset has no vToken FK,
    // or (b) the decoded emitter (log.address) doesn't match
    // gho_asset.v_token_address. Only an emitting
    // log from the matching vToken yields a chunk event. Every test reads the
    // asset through the ctx-owned always-fresh accessor, so the rows below are
    // the accessor's source.
    fn seed_gho_row(conn: &Connection, v_token_address: Option<Address>) {
        let addr_str = |a: Address| degenbot_core::address_utils::address_to_checksum_string(&a);
        conn.execute(
            "INSERT INTO erc20_tokens (id, chain, address) VALUES (10, 1, ?1)",
            params![addr_str(Address::ZERO)],
        )
        .unwrap();
        let v_token_id = v_token_address.map(|a| {
            conn.execute(
                "INSERT INTO erc20_tokens (id, chain, address) VALUES (11, 1, ?1)",
                params![addr_str(a)],
            )
            .unwrap();
            11_i64
        });
        conn.execute(
            "INSERT INTO aave_gho_tokens (id, token_id, v_token_id) VALUES (1, 10, ?1)",
            params![v_token_id],
        )
        .unwrap();
    }

    /// The ctx-owned accessor re-resolves the GHO asset FRESH on every call
    /// (read-your-own-writes), so a same-tx `ReserveInitialized` that links
    /// `v_token_id` between dispatch reads is visible to the
    /// `dispatch_discount_token_updated` emitter guard. With a per-tx snapshot
    /// that FK would be stale `None` → the INITIAL-set event (old=None→stkAAVE)
    /// is SKIPPED. On mainnet both events fire in tx 0xae8e542d… at block
    /// 17699249 (ReserveInitialized logIdx 85, DiscountTokenUpdated logIdx 91)
    /// — same tx, so a per-tx snapshot is necessarily stale.
    #[test]
    fn discount_token_updated_fresh_resolution_sees_intra_tx_v_token_link() {
        let (db, _state) = FixtureDb::open_for_writes(Path::new(":memory:")).unwrap();
        let gho_vtoken = Address::from([0xa0; 20]);
        let new_discount_token = Address::from([0xc; 20]);
        let addr_str = |a: Address| degenbot_core::address_utils::address_to_checksum_string(&a);
        {
            let conn = db.lock();
            conn.execute(
                "INSERT INTO aave_v3_markets (id, chain_id, name, active, last_update_block) \
                 VALUES (1, 1, 'm', 1, NULL)",
                [],
            )
            .unwrap();
            conn.execute(
                "INSERT INTO erc20_tokens (id, chain, address) VALUES \
                 (10, 1, ?1), (11, 1, ?2)",
                params![addr_str(Address::ZERO), addr_str(gho_vtoken)],
            )
            .unwrap();
            // aave_gho_tokens row with v_token_id=NULL — the pre-
            // ReserveInitialized coldboot state.
            conn.execute(
                "INSERT INTO aave_gho_tokens (id, token_id, v_token_id) VALUES (1, 10, NULL)",
                [],
            )
            .unwrap();
        }
        let conn = db.lock();
        let mut substrate = seed_with_reserve(&conn, &[]);
        // Simulate the same-tx ReserveInitialized projection: the effect links
        // the vToken identity onto the resolution read position.
        substrate.project_gho(|gho| {
            gho.v_token_id = Some(11);
            gho.v_token_address = Some(addr_str(gho_vtoken));
        });
        let mut ctx = ctx_for(&mut substrate);
        let ev = AaveV3DiscountTokenUpdatedEvent {
            v_token_address: gho_vtoken,       // the GHO vToken emitter
            old_discount_token: Address::ZERO, // the INITIAL set (old=None)
            new_discount_token,
        };
        // The accessor re-resolves FRESH → sees the link → guard passes.
        let r = dispatch_discount_token_updated(&mut ctx, &ev).unwrap();
        match r {
            Some(ConfigurationEffect::GhoDiscountTokenUpdated {
                gho_token_id,
                new_discount_token: ndt,
            }) => {
                assert_eq!(gho_token_id, 1);
                assert_eq!(ndt.as_deref(), Some(addr_str(new_discount_token).as_str()));
            }
            other => panic!("expected Some(GhoDiscountTokenUpdated), got {other:?}"),
        }
    }

    #[test]
    fn dispatch_discount_token_updated_returns_none_when_emitter_mismatches() {
        let (db, _state) = FixtureDb::open_for_writes(Path::new(":memory:")).unwrap();
        let conn = db.lock();
        let gho_vtoken = Address::from([0xa0; 20]);
        seed_gho_row(&conn, Some(gho_vtoken));
        // An off-market emitter (any other contract) — the chain-wide fetch can
        // surface these; the Python guard drops them.
        let off_emitter = Address::from([0xb; 20]);
        let ev = AaveV3DiscountTokenUpdatedEvent {
            v_token_address: off_emitter,
            old_discount_token: Address::ZERO,
            new_discount_token: Address::from([0xc; 20]),
        };
        let mut substrate = seed(&conn, &[]);
        let mut ctx = ctx_for(&mut substrate);
        assert!(dispatch_discount_token_updated(&mut ctx, &ev)
            .unwrap()
            .is_none());
    }

    #[test]
    fn dispatch_discount_token_updated_returns_none_when_vtoken_fk_missing() {
        let (db, _state) = FixtureDb::open_for_writes(Path::new(":memory:")).unwrap();
        let conn = db.lock();
        // gho_asset.v_token is None — the Python's first guard.
        seed_gho_row(&conn, None);
        let ev = AaveV3DiscountTokenUpdatedEvent {
            v_token_address: Address::from([0xa0; 20]),
            old_discount_token: Address::ZERO,
            new_discount_token: Address::from([0xc; 20]),
        };
        let mut substrate = seed(&conn, &[]);
        let mut ctx = ctx_for(&mut substrate);
        assert!(dispatch_discount_token_updated(&mut ctx, &ev)
            .unwrap()
            .is_none());
    }

    #[test]
    fn dispatch_discount_token_updated_emits_when_emitter_matches() {
        let (db, _state) = FixtureDb::open_for_writes(Path::new(":memory:")).unwrap();
        let conn = db.lock();
        let gho_vtoken = Address::from([0xa0; 20]);
        seed_gho_row(&conn, Some(gho_vtoken));
        let new_tok = Address::from([0xc; 20]);
        let ev = AaveV3DiscountTokenUpdatedEvent {
            v_token_address: gho_vtoken,
            old_discount_token: Address::ZERO,
            new_discount_token: new_tok,
        };
        let mut substrate = seed(&conn, &[]);
        let mut ctx = ctx_for(&mut substrate);
        match dispatch_discount_token_updated(&mut ctx, &ev).unwrap() {
            Some(ConfigurationEffect::GhoDiscountTokenUpdated {
                gho_token_id,
                new_discount_token,
            }) => {
                assert_eq!(gho_token_id, 1);
                assert_eq!(
                    new_discount_token.as_deref(),
                    Some(checksum(&new_tok).as_str())
                );
            }
            other => panic!("expected Some(GhoDiscountTokenUpdated), got {other:?}"),
        }
    }

    #[test]
    fn dispatch_discount_rate_strategy_updated_returns_none_when_emitter_mismatches() {
        let (db, _state) = FixtureDb::open_for_writes(Path::new(":memory:")).unwrap();
        let conn = db.lock();
        let gho_vtoken = Address::from([0xa0; 20]);
        seed_gho_row(&conn, Some(gho_vtoken));
        let off_emitter = Address::from([0xb; 20]);
        let ev = AaveV3DiscountRateStrategyUpdatedEvent {
            v_token_address: off_emitter,
            old_strategy: Address::ZERO,
            new_strategy: Address::from([0xd; 20]),
        };
        let mut substrate = seed(&conn, &[]);
        let mut ctx = ctx_for(&mut substrate);
        assert!(dispatch_discount_rate_strategy_updated(&mut ctx, &ev)
            .unwrap()
            .is_none());
    }

    #[test]
    fn dispatch_discount_rate_strategy_updated_emits_when_emitter_matches() {
        let (db, _state) = FixtureDb::open_for_writes(Path::new(":memory:")).unwrap();
        let conn = db.lock();
        let gho_vtoken = Address::from([0xa0; 20]);
        seed_gho_row(&conn, Some(gho_vtoken));
        let new_strat = Address::from([0xd; 20]);
        let ev = AaveV3DiscountRateStrategyUpdatedEvent {
            v_token_address: gho_vtoken,
            old_strategy: Address::ZERO,
            new_strategy: new_strat,
        };
        let mut substrate = seed(&conn, &[]);
        let mut ctx = ctx_for(&mut substrate);
        match dispatch_discount_rate_strategy_updated(&mut ctx, &ev).unwrap() {
            Some(ConfigurationEffect::GhoDiscountRateStrategyUpdated {
                gho_token_id,
                new_strategy,
            }) => {
                assert_eq!(gho_token_id, 1);
                assert_eq!(new_strategy.as_deref(), Some(checksum(&new_strat).as_str()));
            }
            other => panic!("expected Some(GhoDiscountRateStrategyUpdated), got {other:?}"),
        }
    }

    // ── the revision memo + the multicall batching seam ─────────────────
    //
    // The offline provider seam: an in-memory cassette ledger built from a
    // JSON literal (the recorder's own format) + the replay transport — the
    // same D5 injection the committed-corpus replay suites use, so the
    // served/request counters are the SAME measurement the replay gates read.

    use degenbot_rpc::cassette::Cassette;
    use degenbot_rpc::cassette_replay::CassetteReplayTransport;
    use degenbot_rpc::multicall3::{encode_aggregate3, MULTICALL3_ADDRESS};

    /// The independent `eth_abi`-encoded `(bool,bytes)[]` aggregate3 return
    /// for two 32-byte successes (`0x…2a`, `0x…2b`) — the multicall3 module's
    /// reference-vector precedent (computed with a DIFFERENT ABI encoder).
    const AGGREGATE3_RETURN_2_SUCCESSES: &str = "00000000000000000000000000000000000000000000000000000000000000200000000000000000000000000000000000000000000000000000000000000002000000000000000000000000000000000000000000000000000000000000004000000000000000000000000000000000000000000000000000000000000000c0000000000000000000000000000000000000000000000000000000000000000100000000000000000000000000000000000000000000000000000000000000400000000000000000000000000000000000000000000000000000000000000020000000000000000000000000000000000000000000000000000000000000002a000000000000000000000000000000000000000000000000000000000000000100000000000000000000000000000000000000000000000000000000000000400000000000000000000000000000000000000000000000000000000000000020000000000000000000000000000000000000000000000000000000000000002b";

    /// An in-memory cassette from `(ledger key, result hex)` pairs — the
    /// recorder's JSON format parsed through the crate's own parser, with
    /// the write digest computed over the same compact response JSON the
    /// recorder digests.
    fn test_cassette(entries: Vec<(String, String)>) -> Cassette {
        let body: Vec<String> = entries
            .into_iter()
            .map(|(key, result_hex)| {
                let response_json = format!(r#"{{"result":"{result_hex}"}}"#);
                let digest = alloy::primitives::keccak256(response_json.as_bytes()).to_string();
                // The ledger key is itself a JSON STRING in the file form —
                // the embedded quotes escape (the keys are pure ASCII, so
                // `escape_default` produces exactly the recorder's `\"`).
                let escaped_key = key.escape_default().to_string();
                format!(r#""{escaped_key}": {{"response": {response_json}, "digest": "{digest}"}}"#)
            })
            .collect();
        let json = format!(
            "{{\"schema\":\"degenbot.cassette/v1\",\"chain_id\":1,             \"provenance\":{{\"source\":\"test\",\"recorded_at\":\"1970-01-01T00:00:00Z\",             \"span\":{{\"from_block\":0,\"to_block\":0}}}},\"entries\":{{{}}}}}",
            body.join(",")
        );
        Cassette::from_json_str(&json).expect("the in-memory test cassette parses")
    }

    /// An in-memory cassette from `(ledger key, raw JSON result)` pairs: the
    /// string-result [`test_cassette`] cannot carry a header object or a
    /// chain-id quantity.
    fn test_cassette_values(entries: Vec<(String, String)>) -> Cassette {
        let body: Vec<String> = entries
            .into_iter()
            .map(|(key, result)| {
                let response_json = format!(r#"{{"result":{result}}}"#);
                let digest = alloy::primitives::keccak256(response_json.as_bytes()).to_string();
                let escaped_key = key.escape_default().to_string();
                format!(r#""{escaped_key}": {{"response": {response_json}, "digest": "{digest}"}}"#)
            })
            .collect();
        let json = format!(
            "{{\"schema\":\"degenbot.cassette/v1\",\"chain_id\":1,\"provenance\":{{\"source\":\"test\",\"recorded_at\":\"1970-01-01T00:00:00Z\",\"span\":{{\"from_block\":0,\"to_block\":0}}}},\"entries\":{{{}}}}}",
            body.join(",")
        );
        Cassette::from_json_str(&json).expect("the in-memory test cassette parses")
    }

    /// The canonical ledger key for a header read of one height.
    fn header_key(block: u64) -> String {
        format!("[\"eth_getBlockByNumber\",[\"{block}\",false]]")
    }

    /// The canonical ledger key for an `eth_call`: the compact JSON pair the
    /// recorder writes — the calldata under `input` in its ALREADY-CANONICAL
    /// form (the caller canonicalizes), the target lowercase (a ≥17-digit
    /// verbatim hex address), and the block tag in the canonical
    /// decimal-string form.
    /// The fixture anchor one test block number resolves to (the deterministic
    /// fixture identity, not a header read).
    fn fixture_anchor(block: u64) -> degenbot_core::canonical_head::ChainAnchor {
        *fixture_tx(block).anchor()
    }

    /// The hash-pinned read view of one fixture block.
    fn fixture_reads(provider: &AlloyProvider, block: u64) -> BlockReads<'_> {
        BlockReads::at(provider, fixture_anchor(block))
    }

    /// The canonical ledger key of a hash-pinned `eth_call`: the anchor's own
    /// hash with `requireCanonical`, never a height.
    fn eth_call_hash_key(canonical_input: &str, to_hex: &str, block_hash: &str) -> String {
        format!(
            "[\"eth_call\",[{{\"data\":\"{canonical_input}\",\"to\":\"{to_hex}\"}},{{\"blockHash\":\"{block_hash}\",\"requireCanonical\":true}}]]"
        )
    }

    fn eth_call_key(canonical_input: &str, to_hex: &str, block: u64) -> String {
        eth_call_hash_key(
            canonical_input,
            to_hex,
            &format!("{}", fixture_anchor(block).hash()),
        )
    }

    /// The canonical form of a 4-byte selector-only calldata — the cassette
    /// short-hex precision rule applied to the selector the code encodes: a
    /// minimal-form short quantity (≤16 hex digits, no leading zero, `0x0`
    /// aside) DECIMALIZES; a leading-zero digit marks a NON-minimal byte-hex
    /// that stays verbatim. `ATOKEN_REVISION()` = `0x0bd7ad3b` (leading zero
    /// → verbatim) and `DEBT_TOKEN_REVISION()` = `0xb9a7b622` (→ decimal)
    /// cover both classes. Mirrors `canonical_hex_quantity` (the committed
    /// corpus guard in `degenbot-rpc::cassette` pins the rule).
    fn canonical_selector_input(sig: &str) -> String {
        let selector = revision_selector(sig);
        let digits = alloy::hex::encode(selector);
        if digits.starts_with('0') {
            // Non-minimal byte-hex — stays verbatim (decimalizing would not
            // re-hex back to the same wire string).
            format!("0x{digits}")
        } else {
            u64::from_str_radix(&digits, 16)
                .expect("an 8-hex-digit selector parses as u64")
                .to_string()
        }
    }

    /// The verbatim (≥17-digit) form of a selector+address calldata —
    /// canonicalization leaves it untouched (the recorded getDiscountPercent
    /// entry's shape).
    fn address_arg_input(sig: &str, user: &Address) -> String {
        format!("0x{}{}", alloy::hex::encode(revision_selector(sig)), {
            let mut word = [0u8; 32];
            word[12..].copy_from_slice(user.as_slice());
            alloy::hex::encode(word)
        })
    }

    /// A 32-byte big-endian word as a `0x`-prefixed hex string (the wire form
    /// an `eth_call` result carries).
    fn word_result_hex(v: u64) -> String {
        format!("0x{v:064x}")
    }

    /// The same return shape for a word wider than `u64`.
    fn word_result_hex_u256(v: U256) -> String {
        format!("0x{}", alloy::hex::encode(v.to_be_bytes::<32>()))
    }

    /// An ABI dynamic-`string` return: the 0x20 offset word, the length word,
    /// the data right-padded to a 32-byte multiple.
    fn dynamic_string_return(s: &str) -> Vec<u8> {
        let len = u8::try_from(s.len()).expect("the test strings fit one length word");
        let mut v = vec![0u8; 64];
        v[31] = 0x20;
        v[63] = len;
        v.extend_from_slice(s.as_bytes());
        while !v.len().is_multiple_of(32) {
            v.push(0);
        }
        v
    }

    #[test]
    fn revision_memo_second_same_key_read_serves_no_new_entry() {
        let target = Address::repeat_byte(0x11);
        let input = encode_no_arg_call("ATOKEN_REVISION()");
        // The wire calldata is the 4-byte selector; its canonical ledger-key
        // form is the DECIMALIZED quantity (the short-hex precision rule).
        assert_eq!(
            input.as_ref(),
            revision_selector("ATOKEN_REVISION()"),
            "the memo read issues the selector-only calldata"
        );
        let key = eth_call_key(
            &canonical_selector_input("ATOKEN_REVISION()"),
            &format!("0x{}", alloy::hex::encode(target)),
            100,
        );
        let transport =
            CassetteReplayTransport::new(test_cassette(vec![(key, word_result_hex(7))]));
        let provider = transport.as_alloy_provider();
        degenbot_core::runtime::get_runtime().block_on(async {
            let mut memo = RevisionMemo::new();
            let v1 = memo
                .read(&fixture_reads(&provider, 100), &target, "ATOKEN_REVISION()")
                .await
                .unwrap();
            let v2 = memo
                .read(&fixture_reads(&provider, 100), &target, "ATOKEN_REVISION()")
                .await
                .unwrap();
            assert_eq!(v1, U256::from(7));
            assert_eq!(v2, U256::from(7), "the memo hit returns the recorded value");
            let snap = transport.served_snapshot();
            assert_eq!(
                snap.served, 1,
                "the second same-(impl, selector, block) read must be a memo hit, not a new RPC"
            );
            assert_eq!(snap.requests, 1, "no extra request left the transport");
            // A different block is a different key — the memo never serves a
            // read across blocks (the `Upgraded` safety lane).
            let miss = memo
                .read(&fixture_reads(&provider, 101), &target, "ATOKEN_REVISION()")
                .await;
            assert!(
                miss.is_err(),
                "an unrecorded key is a loud miss, never a memo hit"
            );
            assert_eq!(
                transport.served_snapshot().served,
                1,
                "the miss served no ledger entry"
            );
        });
    }

    #[test]
    fn batched_calls_single_call_keeps_the_direct_wire_shape() {
        let target = Address::repeat_byte(0x22);
        // A 36-byte selector+address calldata (the recorded getDiscountPercent
        // shape) stays verbatim under canonicalization — the exact form the
        // committed corpus's single eth_call entry carries.
        let user = Address::repeat_byte(0x33);
        let input = encode_single_address_call("getDiscountPercent(address)", &user);
        let key = eth_call_key(
            &address_arg_input("getDiscountPercent(address)", &user),
            &format!("0x{}", alloy::hex::encode(target)),
            100,
        );
        let transport =
            CassetteReplayTransport::new(test_cassette(vec![(key, word_result_hex(9))]));
        let provider = transport.as_alloy_provider();
        degenbot_core::runtime::get_runtime().block_on(async {
            let calls = vec![(target, input)];
            let rets = eth_calls_batched_or_direct(&fixture_reads(&provider, 100), &calls)
                .await
                .unwrap();
            assert_eq!(word0_to_u256(&rets[0]), Some(U256::from(9)));
            let snap = transport.served_snapshot();
            assert_eq!(
                snap.requests, 1,
                "a single pending call must stay the exact direct eth_call —                  no aggregate3 wrapper attempt"
            );
            assert_eq!(snap.served, 1);
        });
    }

    #[test]
    fn batched_calls_two_calls_fold_into_one_aggregate3_entry() {
        let a = Address::repeat_byte(0xaa);
        let b = Address::repeat_byte(0xbb);
        let calls = vec![
            (a, encode_no_arg_call("ATOKEN_REVISION()")),
            (b, encode_no_arg_call("DEBT_TOKEN_REVISION()")),
        ];
        let encoded = encode_aggregate3(&calls).unwrap();
        let key = eth_call_key(
            &format!("0x{}", alloy::hex::encode(encoded.as_ref())),
            &format!("0x{}", alloy::hex::encode(MULTICALL3_ADDRESS)),
            100,
        );
        let transport = CassetteReplayTransport::new(test_cassette(vec![(
            key,
            format!("0x{AGGREGATE3_RETURN_2_SUCCESSES}"),
        )]));
        let provider = transport.as_alloy_provider();
        degenbot_core::runtime::get_runtime().block_on(async {
            let rets = eth_calls_batched_or_direct(&fixture_reads(&provider, 100), &calls)
                .await
                .unwrap();
            assert_eq!(rets.len(), 2);
            assert_eq!(word0_to_u256(&rets[0]), Some(U256::from(42)));
            assert_eq!(word0_to_u256(&rets[1]), Some(U256::from(43)));
            let snap = transport.served_snapshot();
            assert_eq!(
                snap.requests, 1,
                "2+ same-block independent calls fold into ONE aggregate3 request"
            );
            assert_eq!(snap.served, 1, "the batch serves exactly one ledger entry");
        });
    }

    #[test]
    fn batched_calls_fall_back_to_sequential_when_the_batch_is_unrecorded() {
        // The degradation contract: on a chain (or against a ledger) without
        // the aggregate3 entry, the batch request misses and the per-call
        // fallback serves the DIRECT entries — values correct, but the
        // request set carries the failed wrapper (requests 3, served 2).
        // This is why the batch only fires where 2+ calls are pending: the
        // recorded shapes of single-call dispatches never change.
        let a = Address::repeat_byte(0xaa);
        let b = Address::repeat_byte(0xbb);
        let calls = vec![
            (a, encode_no_arg_call("ATOKEN_REVISION()")),
            (b, encode_no_arg_call("DEBT_TOKEN_REVISION()")),
        ];
        // Each direct entry's key carries the selector's CANONICAL form (the
        // short-hex precision rule: `ATOKEN_REVISION()`'s leading-zero
        // selector stays verbatim, `DEBT_TOKEN_REVISION()`'s decimalizes).
        let sigs = ["ATOKEN_REVISION()", "DEBT_TOKEN_REVISION()"];
        let direct_keys: Vec<(String, String)> = calls
            .iter()
            .zip(sigs)
            .map(|((t, _), sig)| {
                (
                    eth_call_key(
                        &canonical_selector_input(sig),
                        &format!("0x{}", alloy::hex::encode(*t)),
                        100,
                    ),
                    word_result_hex(5),
                )
            })
            .collect();
        let transport = CassetteReplayTransport::new(test_cassette(direct_keys));
        let provider = transport.as_alloy_provider();
        degenbot_core::runtime::get_runtime().block_on(async {
            let rets = eth_calls_batched_or_direct(&fixture_reads(&provider, 100), &calls)
                .await
                .unwrap();
            assert_eq!(rets.len(), 2);
            assert_eq!(word0_to_u256(&rets[0]), Some(U256::from(5)));
            assert_eq!(word0_to_u256(&rets[1]), Some(U256::from(5)));
            let snap = transport.served_snapshot();
            assert_eq!(
                snap.requests, 3,
                "the failed aggregate3 attempt + the two fallback eth_calls"
            );
            assert_eq!(snap.served, 2, "both direct entries served");
        });
    }

    /// A revision read whose successful response carries a short return word
    /// is malformed data for a `uint256` read — it must abort naming the read
    /// + target, never decode as zero.
    #[test]
    fn read_revision_short_return_aborts_naming_read_and_target() {
        let (db, _) = db_seeded();
        let conn = db.lock();
        let target = Address::repeat_byte(0x11);
        let key = eth_call_key(
            &canonical_selector_input("ATOKEN_REVISION()"),
            &format!("0x{}", alloy::hex::encode(target)),
            100,
        );
        let transport =
            CassetteReplayTransport::new(test_cassette(vec![(key, "0x01".to_string())]));
        let mut substrate = seed(&conn, &[]);
        let mut ctx = ChunkContext::for_chunk(
            super::context::whole_range_span(),
            transport.as_alloy_provider(),
            1,
            1,
            Address::ZERO,
            &mut substrate,
        );
        ctx.begin_transaction_at(100);
        let err = degenbot_core::runtime::get_runtime()
            .block_on(ctx.read_revision(&target, "ATOKEN_REVISION()"))
            .expect_err("a short revision return must abort, never decode as zero");
        match err {
            ConfigDispatchError::DecodeShape(msg) => {
                assert!(msg.contains("ATOKEN_REVISION()"), "names the read: {msg}");
                assert!(msg.contains(&checksum(&target)), "names the target: {msg}");
            }
            other => panic!("expected DecodeShape, got {other:?}"),
        }
    }

    /// A chain answer the `i64` column cannot hold is refused, naming the read
    /// and its target: truncating to the low eight bytes would store a `2^64 +
    /// 3` revision as revision 3, and saturating the sign bit would store a
    /// `2^63` revision as a negative one.
    #[test]
    fn discount_to_i64_refuses_a_word_outside_the_column_domain() {
        let target = checksum(&Address::repeat_byte(0x33));
        for over in [
            U256::from(u64::MAX) + U256::from(3u8),
            U256::from(1u8) << 63,
            U256::MAX,
        ] {
            let err = discount_to_i64(over, "ATOKEN_REVISION()", &target)
                .expect_err("a word past the signed column domain is a refusal");
            let ConfigDispatchError::OutOfColumn {
                read,
                target: named_target,
                value,
            } = &err
            else {
                panic!("{over} does not fit the column, got {err:?}");
            };
            assert_eq!(read, "ATOKEN_REVISION()", "names the read");
            assert_eq!(named_target, &target, "names the target");
            assert_eq!(*value, over);
        }
        assert_eq!(
            discount_to_i64(U256::from(7u8), "ATOKEN_REVISION()", &target)
                .expect("a revision the column holds narrows unchanged"),
            7
        );
    }

    /// A revision read answering `U256::from(u64::MAX) + 5` refuses with a typed
    /// error naming the read and the target: the truncated low word (revision 5)
    /// would select the wrong rounding row for the market.
    #[test]
    fn revision_read_past_the_column_domain_refuses_naming_read_and_target() {
        let (db, _) = db_seeded();
        let conn = db.lock();
        let target = Address::repeat_byte(0x22);
        let key = eth_call_key(
            &canonical_selector_input("POOL_REVISION()"),
            &format!("0x{}", alloy::hex::encode(target)),
            100,
        );
        let over = U256::from(u64::MAX) + U256::from(5u8);
        let transport =
            CassetteReplayTransport::new(test_cassette(vec![(key, word_result_hex_u256(over))]));
        let mut substrate = seed(&conn, &[]);
        let mut ctx = ChunkContext::for_chunk(
            super::context::whole_range_span(),
            transport.as_alloy_provider(),
            1,
            1,
            Address::ZERO,
            &mut substrate,
        );
        ctx.begin_transaction_at(100);
        let err = degenbot_core::runtime::get_runtime()
            .block_on(resolve_contract_revision_updated(
                &mut ctx,
                target,
                "POOL",
                "POOL_REVISION()",
            ))
            .expect_err("a revision past the column domain is a refusal");
        let ConfigDispatchError::OutOfColumn {
            read,
            target: named_target,
            value,
        } = err
        else {
            panic!("expected OutOfColumn, got {err:?}");
        };
        assert_eq!(read, "POOL_REVISION()");
        assert_eq!(named_target, checksum(&target));
        assert_eq!(value, over);
    }

    // ── the `ReserveInitialized` token-metadata burst (row 9's erc20 rows) ──
    //
    // The metadata step rides the ctx's injected provider (ADR-068 D5): an
    // in-memory cassette ledger answers the three tokens' name/symbol/decimals
    // reads, so the resolver runs offline exactly as it does against a live
    // node. The aggregate3 attempt misses the ledger and degrades to the
    // direct per-call reads these entries record.

    /// The 3 test tokens in the asset/aToken/vToken order the resolver
    /// consumes, with the metadata each fetch must land.
    fn reserve_init_tokens() -> [(Address, &'static str, &'static str, u64); 3] {
        [
            (Address::repeat_byte(0xa1), "Wrapped Asset", "WASSET", 18),
            (
                Address::repeat_byte(0xa2),
                "Aave Wrapped Asset",
                "aWASSET",
                18,
            ),
            (Address::repeat_byte(0xa3), "Aave Debt Asset", "vWASSET", 6),
        ]
    }

    /// The decoded `ReserveInitialized` payload over [`reserve_init_tokens`].
    fn reserve_initialized_event() -> AaveV3ReserveInitializedEvent {
        let t = reserve_init_tokens();
        AaveV3ReserveInitializedEvent {
            pool_configurator_address: Address::ZERO,
            asset: t[0].0,
            a_token: t[1].0,
            stable_debt_token: Address::repeat_byte(0xa4),
            variable_debt_token: t[2].0,
            interest_rate_strategy_address: Address::repeat_byte(0xa5),
        }
    }

    /// The oracle contract every resolution reads `getSourceOfAsset` through
    /// (the seed's PRICE_ORACLE address).
    fn reserve_init_oracle() -> Address {
        Address::repeat_byte(0x99)
    }

    /// A 32-byte word with `addr` in its low 20 bytes — the EIP-1967 storage
    /// read's shape and any address-valued `eth_call` return.
    fn address_word_hex(addr: &Address) -> String {
        let mut word = [0u8; 32];
        word[12..].copy_from_slice(addr.as_slice());
        format!("0x{}", alloy::hex::encode(word))
    }

    /// The canonical ledger key for the EIP-1967 `eth_getStorageAt` read: the
    /// target lowercase, the slot a verbatim 64-digit word, the block its own
    /// pinned hash.
    fn storage_key(addr: &Address, block: u64) -> String {
        let slot = alloy::hex::encode(EIP_1967_IMPLEMENTATION_SLOT.to_be_bytes::<32>());
        format!(
            "[\"eth_getStorageAt\",[\"0x{}\",\"0x{slot}\",{{\"blockHash\":\"{}\",\"requireCanonical\":true}}]]",
            alloy::hex::encode(addr),
            fixture_anchor(block).hash()
        )
    }

    /// The metadata ledger entries for one token — the three LOWER-spelling
    /// selector reads only. The sequential fallback order never consults the
    /// upper spelling once the lower answer decodes.
    fn metadata_entries(
        token: &Address,
        name: &str,
        symbol: &str,
        decimals: u64,
    ) -> Vec<(String, String)> {
        let to = format!("0x{}", alloy::hex::encode(token));
        vec![
            (
                eth_call_key(&canonical_selector_input("name()"), &to, 100),
                format!("0x{}", alloy::hex::encode(dynamic_string_return(name))),
            ),
            (
                eth_call_key(&canonical_selector_input("symbol()"), &to, 100),
                format!("0x{}", alloy::hex::encode(dynamic_string_return(symbol))),
            ),
            (
                eth_call_key(&canonical_selector_input("decimals()"), &to, 100),
                word_result_hex(decimals),
            ),
        ]
    }

    /// The ledger entries one resolution needs BESIDES the metadata reads: the
    /// EIP-1967 slot pair, the two implementation revisions, and the source.
    fn reserve_init_aux_entries(
        a_token: &Address,
        v_token: &Address,
        oracle: &Address,
        source_answer_hex: &str,
    ) -> Vec<(String, String)> {
        let a_impl = Address::repeat_byte(0xb2);
        let v_impl = Address::repeat_byte(0xb3);
        let asset = reserve_init_tokens()[0].0;
        vec![
            (storage_key(a_token, 100), address_word_hex(&a_impl)),
            (storage_key(v_token, 100), address_word_hex(&v_impl)),
            (
                eth_call_key(
                    &canonical_selector_input("ATOKEN_REVISION()"),
                    &format!("0x{}", alloy::hex::encode(a_impl)),
                    100,
                ),
                word_result_hex(3),
            ),
            (
                eth_call_key(
                    &canonical_selector_input("DEBT_TOKEN_REVISION()"),
                    &format!("0x{}", alloy::hex::encode(v_impl)),
                    100,
                ),
                word_result_hex(2),
            ),
            (
                eth_call_key(
                    &address_arg_input("getSourceOfAsset(address)", &asset),
                    &format!("0x{}", alloy::hex::encode(oracle)),
                    100,
                ),
                source_answer_hex.to_string(),
            ),
        ]
    }

    /// One resolution's ledger entries: the three tokens' metadata (the
    /// `with_metadata` arm) plus the auxiliary reads.
    fn reserve_facts() -> crate::updater::run::seed::ReserveFacts {
        let t = reserve_init_tokens();
        crate::updater::run::seed::ReserveFacts {
            underlying: t[0].0,
            a_token: t[1].0,
            v_token: t[2].0,
            a_token_revision: 3,
            v_token_revision: 2,
            metadata: [
                (
                    Some(t[0].1.to_string()),
                    Some(t[0].2.to_string()),
                    Some(t[0].3.cast_signed()),
                ),
                (
                    Some(t[1].1.to_string()),
                    Some(t[1].2.to_string()),
                    Some(t[1].3.cast_signed()),
                ),
                (
                    Some(t[2].1.to_string()),
                    Some(t[2].2.to_string()),
                    Some(t[2].3.cast_signed()),
                ),
            ],
        }
    }

    fn seed_with_reserve(conn: &Connection, users: &[Address]) -> ChunkSubstrate {
        let substrate =
            crate::updater::run::seed::ChunkSeed::for_tests_reserve(conn, 1, 1, &[reserve_facts()])
                .into_substrate();
        let _ = users;
        substrate
    }

    fn reserve_init_entries(with_metadata: bool) -> Vec<(String, String)> {
        reserve_init_entries_oracle(with_metadata, &reserve_init_oracle())
    }

    /// The sibling with the `getSourceOfAsset` call keyed at a caller-chosen
    /// oracle — the `Some(A) -> Some(B)` replacement regression answers only
    /// the replacement address, so a stale-cache resolution is a loud miss.
    fn reserve_init_entries_oracle(with_metadata: bool, oracle: &Address) -> Vec<(String, String)> {
        reserve_init_entries_oracle_source(
            with_metadata,
            oracle,
            &address_word_hex(&Address::repeat_byte(0xc1)),
        )
    }

    /// The same builder with the `getSourceOfAsset` answer chosen by the caller:
    /// the malformed word and the zero word are the two facts the answer
    /// codec's decisions are pinned on.
    fn reserve_init_entries_oracle_source(
        with_metadata: bool,
        oracle: &Address,
        source_answer_hex: &str,
    ) -> Vec<(String, String)> {
        let t = reserve_init_tokens();
        let mut entries = Vec::new();
        if with_metadata {
            for (addr, name, symbol, decimals) in t {
                entries.extend(metadata_entries(&addr, name, symbol, decimals));
            }
        }
        entries.extend(reserve_init_aux_entries(
            &t[1].0,
            &t[2].0,
            oracle,
            source_answer_hex,
        ));
        entries
    }

    /// Assert one `erc20_tokens` row's identity + metadata cells.
    fn assert_erc20_row(
        conn: &Connection,
        id: i64,
        address: &Address,
        name: Option<&str>,
        symbol: Option<&str>,
        decimals: Option<i64>,
    ) {
        let (addr, n, s, d): (String, Option<String>, Option<String>, Option<i64>) = conn
            .query_row(
                "SELECT address, name, symbol, decimals FROM erc20_tokens WHERE id = ?1",
                params![id],
                |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?, r.get(3)?)),
            )
            .unwrap();
        assert_eq!(addr, checksum(address));
        assert_eq!(n.as_deref(), name);
        assert_eq!(s.as_deref(), symbol);
        assert_eq!(d, decimals);
    }

    /// The `(underlying, a_token, v_token)` ids one emitted event carries.
    fn reserve_init_ids(ev: &ConfigurationEffect) -> (i64, i64, i64) {
        match ev {
            ConfigurationEffect::ReserveInitialized {
                underlying_asset_id,
                a_token_id,
                v_token_id,
                ..
            } => (*underlying_asset_id, *a_token_id, *v_token_id),
            other => panic!("expected ReserveInitialized, got {other:?}"),
        }
    }

    #[test]
    fn reserve_initialized_fetches_the_token_metadata_into_the_erc20_rows() {
        let (db, _) = db_seeded();
        let conn = db.lock();
        let t = reserve_init_tokens();
        let transport = CassetteReplayTransport::new(test_cassette(reserve_init_entries(true)));
        let mut substrate = seed_with_reserve(&conn, &[reserve_init_tokens()[0].0]);
        let mut ctx = ChunkContext::for_chunk(
            super::context::whole_range_span(),
            transport.as_alloy_provider(),
            1,
            1,
            Address::ZERO,
            &mut substrate,
        );
        ctx.begin_transaction_at(100);
        let ev = degenbot_core::runtime::get_runtime()
            .block_on(resolve_reserve_initialized(
                &mut ctx,
                &reserve_initialized_event(),
                reserve_init_oracle(),
            ))
            .unwrap();
        match &ev {
            ConfigurationEffect::ReserveInitialized {
                underlying_asset_id,
                a_token_id,
                a_token_revision,
                v_token_id,
                v_token_revision,
                price_source,
                ..
            } => {
                assert_eq!(*a_token_revision, 3, "ATOKEN_REVISION() on the impl");
                assert_eq!(*v_token_revision, 2, "DEBT_TOKEN_REVISION() on the impl");
                assert_eq!(
                    price_source.as_deref(),
                    Some(checksum(&Address::repeat_byte(0xc1)).as_str())
                );
                assert_erc20_row(
                    &conn,
                    *underlying_asset_id,
                    &t[0].0,
                    Some(t[0].1),
                    Some(t[0].2),
                    Some(t[0].3.cast_signed()),
                );
                assert_erc20_row(
                    &conn,
                    *a_token_id,
                    &t[1].0,
                    Some(t[1].1),
                    Some(t[1].2),
                    Some(t[1].3.cast_signed()),
                );
                assert_erc20_row(
                    &conn,
                    *v_token_id,
                    &t[2].0,
                    Some(t[2].1),
                    Some(t[2].2),
                    Some(t[2].3.cast_signed()),
                );
            }
            other => panic!("expected ReserveInitialized, got {other:?}"),
        }
    }

    /// An `EModeCategoryAdded` carrying the zero oracle — the same "no source"
    /// fact the reserve arm reads off `getSourceOfAsset`.
    fn zero_oracle_category() -> degenbot_decoders::aave_event_decoder::AaveV3EModeCategoryAddedEvent
    {
        degenbot_decoders::aave_event_decoder::AaveV3EModeCategoryAddedEvent {
            pool_configurator_address: Address::ZERO,
            category_id: 1,
            ltv: U256::ZERO,
            liquidation_threshold: U256::ZERO,
            liquidation_bonus: U256::ZERO,
            oracle: Address::ZERO,
            label: "No Oracle".to_string(),
        }
    }

    /// One context over `reserve_init_tokens`' seed + the caller's cassette
    /// entries, positioned at the fixture read block.
    fn reserve_init_context<'a>(
        transport: &'a CassetteReplayTransport,
        substrate: &'a mut ChunkSubstrate,
    ) -> ChunkContext<'a> {
        let mut ctx = ChunkContext::for_chunk(
            super::context::whole_range_span(),
            transport.as_alloy_provider(),
            1,
            1,
            Address::ZERO,
            substrate,
        );
        ctx.begin_transaction_at(100);
        ctx
    }

    /// A `getSourceOfAsset` answer that is not a canonical address word refuses
    /// the chunk: the failure names the read and the oracle it was issued to.
    /// The column is not written at all — an unreadable answer is neither the
    /// zero source nor a NULL.
    #[test]
    fn reserve_initialized_malformed_source_answer_refuses_the_chunk() {
        let (db, _) = db_seeded();
        let conn = db.lock();
        let transport = CassetteReplayTransport::new(test_cassette(
            reserve_init_entries_oracle_source(true, &reserve_init_oracle(), "0x01"),
        ));
        let mut substrate = seed_with_reserve(&conn, &[reserve_init_tokens()[0].0]);
        let mut ctx = reserve_init_context(&transport, &mut substrate);
        let result = degenbot_core::runtime::get_runtime().block_on(resolve_reserve_initialized(
            &mut ctx,
            &reserve_initialized_event(),
            reserve_init_oracle(),
        ));
        let err = match result {
            Ok(ev) => {
                panic!("a malformed getSourceOfAsset answer must refuse the chunk, got {ev:?}")
            }
            Err(err) => err,
        };
        let reason = err.to_string();
        assert!(
            reason.contains("getSourceOfAsset"),
            "the refusal names the read: {reason}"
        );
        assert!(
            reason.contains(&checksum(&reserve_init_oracle())),
            "the refusal names the oracle it read: {reason}"
        );
    }

    /// The zero-address source is a VALUE the column states, encoded exactly as
    /// the e-mode arm encodes the same fact: the zero-address checksum. NULL is
    /// reserved for "this resolution stated no source", so the two facts never
    /// share one encoding.
    #[test]
    fn reserve_initialized_zero_source_answer_is_the_zero_address_value() {
        let (db, _) = db_seeded();
        let conn = db.lock();
        let transport =
            CassetteReplayTransport::new(test_cassette(reserve_init_entries_oracle_source(
                true,
                &reserve_init_oracle(),
                &address_word_hex(&Address::ZERO),
            )));
        let mut substrate = seed_with_reserve(&conn, &[reserve_init_tokens()[0].0]);
        let mut ctx = reserve_init_context(&transport, &mut substrate);
        let ev = degenbot_core::runtime::get_runtime()
            .block_on(resolve_reserve_initialized(
                &mut ctx,
                &reserve_initialized_event(),
                reserve_init_oracle(),
            ))
            .unwrap();
        let ConfigurationEffect::ReserveInitialized { price_source, .. } = ev else {
            panic!("expected ReserveInitialized, got {ev:?}");
        };
        let e_mode = dispatch_e_mode_category_added(&mut ctx, &zero_oracle_category()).unwrap();
        let ConfigurationEffect::EModeCategoryAdded {
            price_source: e_mode_source,
            ..
        } = e_mode
        else {
            panic!("expected EModeCategoryAdded, got {e_mode:?}");
        };
        assert_eq!(
            price_source,
            Some(checksum(&Address::ZERO)),
            "the zero-address source is stored as the zero address, never NULL"
        );
        assert_eq!(
            price_source, e_mode_source,
            "one address fact, one encoding — the reserve and e-mode arms agree"
        );
    }

    /// The idempotency contract: a re-dispatch over rows that already carry
    /// metadata resolves the SAME rows and leaves every populated cell alone
    /// (the `get_or_create` null-only backfill), never a duplicate row.
    #[test]
    fn reserve_initialized_metadata_second_pass_keeps_the_populated_rows() {
        let (db, _) = db_seeded();
        let conn = db.lock();
        let t = reserve_init_tokens();
        let transport = CassetteReplayTransport::new(test_cassette(reserve_init_entries(true)));
        let mut substrate = seed_with_reserve(&conn, &[reserve_init_tokens()[0].0]);
        let mut ctx = ChunkContext::for_chunk(
            super::context::whole_range_span(),
            transport.as_alloy_provider(),
            1,
            1,
            Address::ZERO,
            &mut substrate,
        );
        ctx.begin_transaction_at(100);
        let runtime = degenbot_core::runtime::get_runtime();
        let first = runtime
            .block_on(resolve_reserve_initialized(
                &mut ctx,
                &reserve_initialized_event(),
                reserve_init_oracle(),
            ))
            .unwrap();
        let ids = reserve_init_ids(&first);
        let second = runtime
            .block_on(resolve_reserve_initialized(
                &mut ctx,
                &reserve_initialized_event(),
                reserve_init_oracle(),
            ))
            .unwrap();
        assert_eq!(reserve_init_ids(&second), ids, "the same rows resolve");
        assert_erc20_row(
            &conn,
            ids.0,
            &t[0].0,
            Some(t[0].1),
            Some(t[0].2),
            Some(t[0].3.cast_signed()),
        );
        assert_erc20_row(
            &conn,
            ids.1,
            &t[1].0,
            Some(t[1].1),
            Some(t[1].2),
            Some(t[1].3.cast_signed()),
        );
        assert_erc20_row(
            &conn,
            ids.2,
            &t[2].0,
            Some(t[2].1),
            Some(t[2].2),
            Some(t[2].3.cast_signed()),
        );
        let rows: i64 = conn
            .query_row("SELECT COUNT(*) FROM erc20_tokens", [], |r| r.get(0))
            .unwrap();
        assert_eq!(rows, 6, "the 3 seeded + the 3 resolved, never a duplicate");
    }

    /// The committed config-era corpus carries NO metadata entries for these
    /// tokens, so every metadata read misses the ledger. That is an outage, not
    /// token identity: the dispatch aborts before it can persist three
    /// null-metadata rows that nothing would ever backfill (the chunk rolls
    /// back rather than writing nulls forever).
    #[test]
    fn reserve_initialized_all_absent_metadata_aborts_the_acquisition() {
        let transport = CassetteReplayTransport::new(test_cassette(reserve_init_entries(false)));
        let provider = transport.as_alloy_provider();
        let initialization = crate::updater::run::seed::ReserveInitialization {
            tx: fixture_tx(100),
            event: reserve_initialized_event(),
        };
        let mut memo = RevisionMemo::new();
        let result = degenbot_core::runtime::get_runtime().block_on(
            crate::updater::run::seed::acquire_reserve_facts(
                &provider,
                &mut memo,
                &[initialization],
            ),
        );
        match result {
            Err(ConfigDispatchError::DecodeShape(reason)) => assert!(
                reason.contains("metadata"),
                "the abort must name the metadata burst, got: {reason}"
            ),
            Err(other) => panic!("expected the metadata shape error, got {other:?}"),
            Ok(_) => panic!("an all-absent metadata burst must abort the acquisition"),
        }
    }

    // ── the same-tx GHO ReserveInitialized → Mint transition ────────────
    //
    // A tx carrying the GHO reserve's `ReserveInitialized` followed by a
    // GHO vToken `Mint` — the mainnet precedent tx 0xae8e542d… at block
    // 17699249 (ReserveInitialized logIdx 85, GHO config events logIdx 91)
    // that the discount-channel fresh-resolution test above pins. The
    // operation parser resolves the GHO addresses POST-config (the later
    // operation executed on initialized chain state); the discount
    // pre-pass reads the transaction-start row.

    /// The GHO side of the fixture: the GHO underlying erc20 row exists
    /// (id 10) with `aave_gho_tokens.v_token_id` NULL — the
    /// pre-initialization state whose tx-start read the pre-pass pins.
    fn seed_linkless_gho_row(conn: &Connection) {
        let addr_str = |a: Address| degenbot_core::address_utils::address_to_checksum_string(&a);
        conn.execute(
            "INSERT INTO erc20_tokens (id, chain, address) VALUES (10, 1, ?1)",
            params![addr_str(reserve_init_tokens()[0].0)],
        )
        .unwrap();
        conn.execute(
            "INSERT INTO aave_gho_tokens (id, token_id, v_token_id) VALUES (1, 10, NULL)",
            [],
        )
        .unwrap();
    }

    /// The `ReserveInitialized` log for [`reserve_init_tokens`] (the
    /// underlying IS the GHO token, so the apply links the GHO row).
    fn reserve_initialized_log(log_index: u64) -> Log {
        use degenbot_decoders::aave_event_decoder::AAVE_RESERVE_INITIALIZED_TOPIC;
        let t = reserve_init_tokens();
        let mut data = Vec::with_capacity(96);
        data.extend_from_slice(Address::repeat_byte(0xa4).into_word().as_slice());
        data.extend_from_slice(t[2].0.into_word().as_slice());
        data.extend_from_slice(Address::repeat_byte(0xa5).into_word().as_slice());
        Log {
            inner: AlloyLog::new_unchecked(
                Address::repeat_byte(0x77), // the PoolConfigurator emitter
                vec![
                    AAVE_RESERVE_INITIALIZED_TOPIC,
                    t[0].0.into_word(),
                    t[1].0.into_word(),
                ],
                Bytes::from(data),
            ),
            block_hash: None,
            block_number: Some(100),
            block_timestamp: None,
            transaction_hash: Some(B256::from([0xaa; 32])),
            transaction_index: None,
            log_index: Some(log_index),
            removed: false,
        }
    }

    /// The GHO vToken `Mint` log (the later operation in the same tx):
    /// `value == balance_increase` — the pure interest-accrual mint shape.
    fn gho_vtoken_mint_log(log_index: u64, v_token: Address, user: Address) -> Log {
        use degenbot_decoders::aave_event_decoder::AAVE_MINT_TOPIC;
        let mut data = Vec::with_capacity(96);
        data.extend_from_slice(&U256::from(1_000u64).to_be_bytes::<32>());
        data.extend_from_slice(&U256::from(1_000u64).to_be_bytes::<32>());
        data.extend_from_slice(&U256::from(1_000_000_000u64).to_be_bytes::<32>());
        Log {
            inner: AlloyLog::new_unchecked(
                v_token,
                vec![
                    AAVE_MINT_TOPIC,
                    pad_address(&Address::repeat_byte(0x11)), // caller (the Pool)
                    pad_address(&user),
                ],
                Bytes::from(data),
            ),
            block_hash: None,
            block_number: Some(100),
            block_timestamp: None,
            transaction_hash: Some(B256::from([0xaa; 32])),
            transaction_index: None,
            log_index: Some(log_index),
            removed: false,
        }
    }

    /// A seeded market + a POOL contract row (the parser's pool-revision
    /// read) over [`seed_linkless_gho_row`].
    fn same_tx_transition_db() -> FixtureDb {
        let (db, _state) = FixtureDb::open_for_writes(Path::new(":memory:")).unwrap();
        {
            let conn = db.lock();
            conn.execute(
                "INSERT INTO aave_v3_markets (id, chain_id, name, active, last_update_block) \
                 VALUES (1, 1, 'm', 1, NULL)",
                [],
            )
            .unwrap();
            seed_linkless_gho_row(&conn);
            conn.execute(
                "INSERT INTO aave_v3_contracts (id, market_id, name, address, revision) \
                 VALUES (2, 1, 'POOL', ?1, 1)",
                params![checksum(&Address::repeat_byte(0x88))],
            )
            .unwrap();
            // The `ReserveInitialized` dispatch resolves the oracle FRESH
            // from `conn` — seed the row the tests' cassette answers assume.
            conn.execute(
                "INSERT INTO aave_v3_contracts (id, market_id, name, address, revision) \
                 VALUES (3, 1, 'PRICE_ORACLE', ?1, NULL)",
                params![checksum(&reserve_init_oracle())],
            )
            .unwrap();
        }
        db
    }

    /// The transition case: a GHO `ReserveInitialized` (logIdx 85) followed
    /// by a GHO vToken `Mint` (logIdx 91) in ONE transaction. The dispatch's
    /// post-config resolution must hand the parser the linked vToken, so the
    /// mint classifies `GhoDebtMint` (the GHO processor path) — never the
    /// ordinary debt path the stale pre-dispatch `None` selects.
    #[test]
    fn same_tx_gho_reserve_initialized_then_mint_is_classified_gho() {
        use crate::operations::ScaledTokenEventType;
        use crate::operations_parser::TransactionOperationsParser;

        let db = same_tx_transition_db();
        let conn = db.lock();
        let t = reserve_init_tokens();
        let transport = CassetteReplayTransport::new(test_cassette(reserve_init_entries(true)));
        let mut substrate = seed_with_reserve(&conn, &[Address::repeat_byte(0x42)]);
        let mut ctx = ChunkContext::for_chunk(
            super::context::whole_range_span(),
            transport.as_alloy_provider(),
            1,
            1,
            Address::ZERO,
            &mut substrate,
        );
        ctx.begin_transaction_at(100);
        let ri_log = reserve_initialized_log(85);
        let mint_log = gho_vtoken_mint_log(91, t[2].0, Address::repeat_byte(0x42));
        let logs = vec![&ri_log, &mint_log];
        let prelude = degenbot_core::runtime::get_runtime()
            .block_on(ctx.begin_dispatch(&logs))
            .unwrap();
        let mut view = crate::projection::ProjectionView::new();
        let mut resolution =
            crate::updater::run::resolution::TransactionResolution::for_transaction(
                &mut ctx,
                &mut view,
                1,
                1,
                fixture_tx(100),
            );
        degenbot_core::runtime::get_runtime()
            .block_on(resolution.apply_configuration(&logs))
            .unwrap();
        drop(resolution);
        let identity = ctx.resolve_operation_identity();
        assert_eq!(
            identity.gho_vtoken_address,
            Some(t[2].0),
            "the operation parser's vToken address resolves POST-config (the link is visible)"
        );
        assert_eq!(
            identity.gho_underlying_address,
            Some(t[0].0),
            "the operation parser's underlying address resolves POST-config"
        );
        assert!(
            prelude.discounts.is_empty(),
            "the discount pre-pass kept its transaction-start snapshot (no vToken yet)"
        );

        let mut parser = TransactionOperationsParser::new(
            1,
            1,
            Address::repeat_byte(0x88),
            identity.gho_underlying_address,
            identity.gho_vtoken_address,
            ctx.substrate_mut(),
        )
        .unwrap();
        let parsed = parser.parse(&logs, [0xaa; 32]).unwrap();
        let mint_op = parsed
            .operations
            .iter()
            .find(|op| op.scaled_events.iter().any(|e| e.log_index == 91))
            .expect("the same-tx mint forms an operation");
        assert_eq!(
            mint_op.scaled_events[0].event_type,
            ScaledTokenEventType::GhoDebtMint,
            "the same-tx mint classifies GHO — the ordinary debt path is the stale-resolution bug"
        );
    }

    /// A tx with NO GHO-affecting config event: the linked vToken address is
    /// resolved identically for the operation parser (the post-config
    /// re-resolve is a substrate cache hit), and the whole dispatch issues
    /// ZERO wire reads — the snapshot's deprecation path (revision 4) needs
    /// no RPC, so the linkless tx keeps the linkless tx's wire shape.
    #[test]
    fn same_tx_linkless_tx_preserves_tx_start_addresses() {
        let (db, _state) = FixtureDb::open_for_writes(Path::new(":memory:")).unwrap();
        let t = reserve_init_tokens();
        let addr_str = |a: Address| degenbot_core::address_utils::address_to_checksum_string(&a);
        {
            let conn = db.lock();
            conn.execute(
                "INSERT INTO aave_v3_markets (id, chain_id, name, active, last_update_block) \
                 VALUES (1, 1, 'm', 1, NULL)",
                [],
            )
            .unwrap();
            conn.execute(
                "INSERT INTO erc20_tokens (id, chain, address) VALUES (10, 1, ?1), (11, 1, ?2)",
                params![addr_str(t[0].0), addr_str(t[2].0)],
            )
            .unwrap();
            // The GHO row already linked — the tx-start state equals post-config.
            conn.execute(
                "INSERT INTO aave_gho_tokens (id, token_id, v_token_id) VALUES (1, 10, 11)",
                [],
            )
            .unwrap();
            // The asset row backing the vToken revision read; revision 4 →
            // the deprecation snapshot path (no RPC).
            conn.execute(
                "INSERT INTO aave_v3_assets \
                    (id, market_id, underlying_asset_id, a_token_id, a_token_revision, \
                     v_token_id, v_token_revision, liquidity_index, liquidity_rate, \
                     borrow_index, borrow_rate) \
                 VALUES (1, 1, 10, 10, 1, 11, 4, '0', '0', '0', '0')",
                [],
            )
            .unwrap();
        }
        let conn = db.lock();
        // An EMPTY cassette: any wire read would be a loud miss.
        let transport = CassetteReplayTransport::new(test_cassette(vec![]));
        let mut substrate = seed_with_reserve(&conn, &[Address::repeat_byte(0x42)]);
        let mut ctx = ChunkContext::for_chunk(
            super::context::whole_range_span(),
            transport.as_alloy_provider(),
            1,
            1,
            Address::ZERO,
            &mut substrate,
        );
        ctx.begin_transaction_at(100);
        let mint_log = gho_vtoken_mint_log(5, t[2].0, Address::repeat_byte(0x42));
        let logs = vec![&mint_log];
        let prelude = degenbot_core::runtime::get_runtime()
            .block_on(ctx.begin_dispatch(&logs))
            .unwrap();
        let mut view = crate::projection::ProjectionView::new();
        let mut resolution =
            crate::updater::run::resolution::TransactionResolution::for_transaction(
                &mut ctx,
                &mut view,
                1,
                1,
                fixture_tx(100),
            );
        let deltas = degenbot_core::runtime::get_runtime()
            .block_on(resolution.apply_configuration(&logs))
            .unwrap();
        drop(resolution);
        assert!(
            deltas.is_empty(),
            "the mint is an operation event: the configuration stage resolves nothing"
        );
        let identity = ctx.resolve_operation_identity();
        assert_eq!(
            identity.gho_vtoken_address,
            Some(t[2].0),
            "no link event → the tx-start address stands"
        );
        assert_eq!(
            identity.gho_underlying_address,
            Some(t[0].0),
            "no link event → the tx-start underlying stands"
        );
        assert_eq!(
            prelude.discounts.get(&Address::repeat_byte(0x42)),
            Some(&U256::ZERO),
            "the linked-vToken mint takes the deprecation snapshot path"
        );
        let snap = transport.served_snapshot();
        assert_eq!(snap.served, 0, "a linkless tx issues zero wire reads");
        assert_eq!(snap.requests, 0, "no request left the transport");
    }

    /// The pre-pass pin: the SAME transition tx as
    /// [`same_tx_gho_reserve_initialized_then_mint_is_classified_gho`], but
    /// asserting the discount snapshot stage — it must run against the
    /// TRANSACTION-START GHO row (v_token unlinked → an empty snapshot),
    /// never the post-config state the operation parser resolves.
    #[test]
    fn pre_config_discount_snapshot_stays_tx_start() {
        let db = same_tx_transition_db();
        let conn = db.lock();
        let t = reserve_init_tokens();
        let transport = CassetteReplayTransport::new(test_cassette(reserve_init_entries(true)));
        let mut substrate = seed_with_reserve(&conn, &[Address::repeat_byte(0x42)]);
        let mut ctx = ChunkContext::for_chunk(
            super::context::whole_range_span(),
            transport.as_alloy_provider(),
            1,
            1,
            Address::ZERO,
            &mut substrate,
        );
        ctx.begin_transaction_at(100);
        let ri_log = reserve_initialized_log(85);
        let mint_log = gho_vtoken_mint_log(91, t[2].0, Address::repeat_byte(0x42));
        let logs = vec![&ri_log, &mint_log];
        let prelude = degenbot_core::runtime::get_runtime()
            .block_on(ctx.begin_dispatch(&logs))
            .unwrap();
        assert!(
            prelude.discounts.is_empty(),
            "the pre-pass saw no vToken at tx start — the same-tx link is invisible to it"
        );
        let mut view = crate::projection::ProjectionView::new();
        let mut resolution =
            crate::updater::run::resolution::TransactionResolution::for_transaction(
                &mut ctx,
                &mut view,
                1,
                1,
                fixture_tx(100),
            );
        degenbot_core::runtime::get_runtime()
            .block_on(resolution.apply_configuration(&logs))
            .unwrap();
        drop(resolution);
        assert_eq!(
            ctx.resolve_operation_identity().gho_vtoken_address,
            Some(t[2].0),
            "the operation parser still resolves POST-config after the sequencer's configuration stage"
        );
    }

    /// The transaction sequencer's configuration stage — not the resolution
    /// loop — projects each effect onto the chunk substrate and repoints the
    /// POOL: resolving a rotation alone leaves both at their pre-event state,
    /// and the stage applies both before the rotation's delta is reduced.
    #[test]
    fn the_sequencer_configuration_stage_projects_and_repoints() {
        let (db, _) = db_seeded();
        let conn = db.lock();
        let old_addr = Address::repeat_byte(0x51);
        let new_addr = Address::repeat_byte(0x52);
        conn.execute(
            "INSERT INTO aave_v3_contracts (market_id, name, address, revision) \
             VALUES (1, 'POOL', ?1, 7)",
            params![checksum(&old_addr)],
        )
        .unwrap();
        let mut substrate = seed(&conn, &[]);
        let mut ctx = ctx_for(&mut substrate);
        ctx.begin_transaction_at(100);
        let rotation = Log {
            inner: AlloyLog::new_unchecked(
                Address::repeat_byte(0x77),
                vec![
                    degenbot_decoders::aave_event_decoder::AAVE_ADDRESS_SET_TOPIC,
                    ascii_id("POOL"),
                    old_addr.into_word(),
                    new_addr.into_word(),
                ],
                Bytes::new(),
            ),
            block_hash: None,
            block_number: Some(100),
            block_timestamp: None,
            transaction_hash: Some(B256::from([0xaa; 32])),
            transaction_index: None,
            log_index: Some(3),
            removed: false,
        };
        let resolved = degenbot_core::runtime::get_runtime()
            .block_on(resolve_config_log(&mut ctx, &rotation))
            .unwrap()
            .expect("a rotation resolves a configuration event");
        assert!(
            matches!(
                &resolved.effect,
                ConfigurationEffect::ContractAddressChanged { .. }
            ),
            "the fixture is the POOL rotation"
        );
        assert_eq!(
            ctx.pool_address(),
            Address::ZERO,
            "resolution alone does not repoint the POOL endpoint: the context still reads its construction address"
        );
        assert_eq!(
            ctx.substrate_mut().contract_address("POOL").unwrap(),
            Some(checksum(&old_addr)),
            "resolution alone does not project the rotation onto the substrate"
        );

        let mut view = crate::projection::ProjectionView::new();
        let mut resolution =
            crate::updater::run::resolution::TransactionResolution::for_transaction(
                &mut ctx,
                &mut view,
                1,
                1,
                fixture_tx(100),
            );
        let deltas = degenbot_core::runtime::get_runtime()
            .block_on(resolution.apply_configuration(&[&rotation]))
            .unwrap();
        drop(resolution);
        assert_eq!(
            ctx.pool_address(),
            new_addr,
            "the configuration stage repoints the POOL at the event that rotates it"
        );
        assert_eq!(
            ctx.substrate_mut().contract_address("POOL").unwrap(),
            Some(checksum(&new_addr)),
            "the configuration stage projects the rotation onto the substrate"
        );
        assert_eq!(deltas.len(), 1, "one rotation, one configuration delta");
    }

    /// A same-entity multi-upgrade seals EVERY revision it replaces, in order:
    /// the second replacement seals the revision the first one installed, not the
    /// chunk-start one. Both families are covered (a scaled-token leg and a
    /// contract role).
    #[test]
    fn a_second_upgrade_in_one_chunk_seals_the_revision_the_first_installed() {
        use crate::projection::{
            ConfigurationEffect, ContractRole, GenerationEntity, GenerationRef, ProjectionView,
            ScaledTokenPosition,
        };

        let (db, _) = db_seeded();
        let conn = db.lock();
        let mut substrate = seed(&conn, &[]);
        let mut view = ProjectionView::new();
        let leg = GenerationEntity::ScaledToken {
            asset_id: 1,
            position: ScaledTokenPosition::Collateral,
        };
        let role = GenerationEntity::Contract {
            market_id: 1,
            role: ContractRole::PriceOracle,
        };
        substrate.observe_seed_generations(&mut view, 1, 1);
        assert_eq!(view.generation(leg), Some(GenerationRef::new(leg, 1)));
        assert_eq!(view.generation(role), Some(GenerationRef::new(role, 1)));

        for (asset_revision, contract_revision) in [(2_i64, 2_i64), (3, 3)] {
            let upgraded = ConfigurationEffect::Upgraded {
                asset_id: 1,
                market_id: 1,
                is_a_token: true,
                new_revision: asset_revision,
                deprecated_gho_token_id: None,
            };
            let sealed = substrate
                .superseded_generation(&upgraded)
                .expect("the upgrade replaces the revision the leg reads under");
            upgraded.project(&mut substrate).unwrap();
            view.seal_generation(sealed);

            let bumped = ConfigurationEffect::ContractRevisionUpdated {
                market_id: 1,
                contract_name: "PRICE_ORACLE".to_string(),
                new_revision: contract_revision,
            };
            let sealed = substrate
                .superseded_generation(&bumped)
                .expect("the update replaces the revision the role reads under");
            bumped.project(&mut substrate).unwrap();
            view.seal_generation(sealed);
        }

        let mut leg_sealed: Vec<Option<u32>> = view
            .sealed_generations()
            .filter(|generation| generation.entity() == leg)
            .map(|generation| generation.revision())
            .collect();
        leg_sealed.sort_unstable();
        assert_eq!(
            leg_sealed,
            vec![Some(1), Some(2)],
            "rev1 then rev2 are sealed; the second upgrade does not re-seal rev1"
        );
        let mut role_sealed: Vec<Option<u32>> = view
            .sealed_generations()
            .filter(|generation| generation.entity() == role)
            .map(|generation| generation.revision())
            .collect();
        role_sealed.sort_unstable();
        assert_eq!(
            role_sealed,
            vec![Some(1), Some(2)],
            "the contract role seals each revision it was replaced under"
        );
        assert_eq!(
            substrate.superseded_generation(&ConfigurationEffect::Upgraded {
                asset_id: 1,
                market_id: 1,
                is_a_token: true,
                new_revision: 3,
                deprecated_gho_token_id: None,
            }),
            None,
            "a repeat of the installed revision replaces nothing"
        );
    }
}
