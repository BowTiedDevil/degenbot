//! Pool construction orchestration.
//!
//! Part 2 of the builder port: the probe-dispatch-assemble turn a bare
//! on-chain `(chain_id, address)` into a core structural pool
//! identity+state, reading every construction-tier contract value through the
//! one call step ([`ContractRead`]) over a [`ConstructionIo`]. This module is
//! the single source for constructing V2
//! pools end-to-end with zero Python; the DEX-variant/fees/deployer/init_hash
//! come from the built-in [`degenbot_uniswap::dex_identity`] presets (keyed by
//! factory, with a per-pool `stableSwap()`/`stable()` read call to disambiguate
//! the shared Camelot/Aerodrome volatile-vs-stable factory).
//!
//! No `pyo3` in this module (the no-pyo3-in-cores invariant). A standalone
//! `cargo add degenbot` consumer reaches [`build_v2`] via the `degenbot`
//! umbrella (Tier-0 slice in `examples/standalone_consumer.rs`).

use hashbrown::HashMap;
use std::fmt;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::Arc;

use alloy::primitives::aliases::{I24, U24};
use alloy::primitives::{Address, Bytes, B256, I256, U256};
use degenbot_core::address_utils::address_to_checksum_string;
use degenbot_core::errors::ProviderError;
use degenbot_core::fee::{FeeRatio, FeeSpec, V2Fee, V2FeeRefusal};
use degenbot_core::op_warn;
use degenbot_db::error::DbError;
use degenbot_db::rows::Erc20TokenRow;
use degenbot_db::snapshot::TickMapDb;
use degenbot_pools::resolve_curve_strategy_discriminants;
use degenbot_pools::state::spec_bounds;
use degenbot_pools::CurveDataProvider;
use degenbot_pools::RegisterAerodromeV2PoolParams;
use degenbot_pools::RegisterBalancerStablePoolParams;
use degenbot_pools::RegisterBalancerWeightedPoolParams;
use degenbot_pools::RegisterCurvePoolParams;
use degenbot_pools::RegisterV2PoolParams;
use degenbot_pools::SpecRefusal;
use degenbot_pools::TickWordKey;
use degenbot_pools::NATIVE_SENTINEL_ALL_ES;
use degenbot_pools::{ConcentratedLiquiditySlotLayout, RegisterV3PoolParams};
use degenbot_pools::{RegisterV4PoolParams, V4PoolKey};
use degenbot_rpc::abi::{
    self, BalancerPoolId, ContractRead, IAerodromeFactory, IBalancerPool, IBalancerVault,
    ICurvePool, ICurvePoolInt128, IPoolIdentity, IUniswapV3Pool, IUniswapV4StateView, Slot0Prefix,
    V2Reserves, V4Slot0,
};
use degenbot_rpc::erc20;
use degenbot_rpc::tick_bootstrap::fetch_tick_word_via;
use degenbot_uniswap::deployments;
use degenbot_uniswap::dex_identity::{self, DexIdentity, DexVariant};

use super::curve_choreography;
use super::parity;
use super::parity::IdentityStanding;
use super::pool_identity::chain_id_as_i64;
use crate::bot_core::construction_io::{ConstructionIo, DbPresence, PacedRead};
use crate::bot_core::curve_data_provider_impl::RpcCurveDataProvider;
use crate::bot_core::registration_ledger::BuildFailure;
use degenbot_pools::PoolTickCoverage;
use degenbot_pools::TickInfo;
use degenbot_substrate::planning::{TickMapPoolIdentity, TickMapSeed};
use degenbot_substrate::tick_assembly::{
    chain_arm, reconcile_tracked_seed_from_source, resolve_tick_map_arm, TickMapAssemblyError,
    TickWordReconcileSource,
};

/// One family build's answer: the registration params it assembled plus the
/// standing its identity guard minted.
///
/// The guard runs inside the build, so this is where its verdict can be kept;
/// the construction route carries it onto the construction answer instead of
/// dropping it at the builder boundary.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Built<P> {
    /// The registration params the family's build assembled.
    pub params: P,
    /// The standing the build's address guard minted.
    pub standing: IdentityStanding,
}

/// Typed builder failure.
#[derive(Debug, thiserror::Error)]
pub enum PoolBuilderError {
    #[error("RPC/decode error: {0}")]
    Rpc(#[from] ProviderError),
    #[error("unknown factory {factory} — no built-in DEX variant preset")]
    UnknownVariant { factory: Address },
    #[error("unknown pool identity at {address}: no identity selector answered")]
    UnknownPoolIdentity { address: Address },
    #[error("out of spec ({0})")]
    Spec(SpecRefusal),
    #[error("decode failure: {message}")]
    Decoding { message: String },
    #[error("{0}")]
    Identity(Box<parity::IdentityDivergence>),
    #[error("DB read failed: {0}")]
    Db(#[from] DbError),
    #[error("V4 identity incomplete: {message}")]
    MissingIdentity { message: String },
    /// The chain id does not fit the DB seam's `i64` pool-manager key, so no
    /// manager row can be asked for: refused rather than narrowed to a sentinel
    /// that a later reader takes for a real chain.
    #[error("chain id {chain_id} does not fit the pool-manager key")]
    ChainIdUnrepresentable {
        /// The chain id that does not fit.
        chain_id: u64,
    },
    /// A V2 deployment's preset declares NO fee (the per-pool marker): its fee
    /// is read by that deployment's own door, so a constant-product
    /// registration has nothing truthful to register here.
    #[error("{variant:?} pool {address} declares no preset fee — its fee is read per-pool")]
    PerPoolFee {
        /// The pool that asked.
        address: Address,
        /// The preset whose fee is per-pool.
        variant: DexVariant,
    },
    /// An Aerodrome pool's on-chain `getFee` answer is not a usable fraction:
    /// the read reported a charge at or above its denominator, which prices
    /// every swap at zero output.
    #[error("Aerodrome pool {address} answered an unusable getFee: {refusal}")]
    AerodromeFee {
        /// The pool that answered.
        address: Address,
        /// Why the answer is not a fee.
        refusal: V2FeeRefusal,
    },
    /// A Camelot solidly-stable pool answered a fee configuration that cannot
    /// price a swap: a zero `FEE_DENOMINATOR()`, a per-token percent above it,
    /// or a percent that leaves no retained gamma. The pool is refused by
    /// address — registering it with the preset's gamma-0 pair would quote
    /// zero for every input.
    #[error("Camelot stable pool {address} has an unusable fee configuration: {detail}")]
    CamelotStableFee { address: Address, detail: String },
    /// A Tracked Db snapshot failed the intake reconciliation against CHAIN
    /// truth: its tick rows disagree with the word bitmaps read from chain.
    /// Registration is rejected with a typed error; the message names the
    /// conflict.
    #[error("tick map assembly failure: {0}")]
    TickAssembly(#[from] degenbot_substrate::tick_assembly::TickMapAssemblyError),
    /// The `(chain, factory)` has no measured CREATE2 init hash and the chain is
    /// neither mainnet nor the chain-0 placeholder: there is no truthful value
    /// to store on the identity, so the build refuses rather than carrying the
    /// Uniswap mainnet default.
    #[error("{0}")]
    UnverifiedInitHash(#[from] degenbot_uniswap::deployments::UnverifiedInitHash),
}

/// The one classification of a [`PoolBuilderError`] into the registration
/// ledger's build-refusal taxonomy: every door (the construction route and the
/// ledger's `from_builder_error`) projects this value instead of matching the
/// error arm-by-arm itself.
pub(crate) enum BuilderErrorClass<'a> {
    /// The identity verdict's divergence (loud, carried as itself).
    Identity(&'a parity::IdentityDivergence),
    /// The factory has no built-in DEX variant preset (loud).
    UnsupportedFactory { factory: Address },
    /// No identity selector answered at this address (loud).
    UnsupportedIdentity { address: Address },
    /// The `(chain, factory)` has no measured CREATE2 init hash (loud).
    UnverifiedInitHash(&'a degenbot_uniswap::deployments::UnverifiedInitHash),
    /// A skip classified on the ledger's build-refusal taxonomy.
    Failure(BuildFailure),
}

impl PoolBuilderError {
    /// Classify this builder failure into the shared taxonomy class.
    #[must_use]
    pub(crate) fn class(&self) -> BuilderErrorClass<'_> {
        use crate::bot_core::registration_ledger::tick_assembly_failure;
        match self {
            Self::Identity(divergence) => BuilderErrorClass::Identity(divergence),
            Self::UnknownVariant { factory } => {
                BuilderErrorClass::UnsupportedFactory { factory: *factory }
            }
            Self::UnknownPoolIdentity { address } => {
                BuilderErrorClass::UnsupportedIdentity { address: *address }
            }
            Self::UnverifiedInitHash(refusal) => BuilderErrorClass::UnverifiedInitHash(refusal),
            Self::Rpc(inner) => BuilderErrorClass::Failure(BuildFailure::Rpc(inner.to_string())),
            Self::Spec(reason) => BuilderErrorClass::Failure(BuildFailure::Spec(*reason)),
            Self::CamelotStableFee { .. } => {
                BuilderErrorClass::Failure(BuildFailure::Spec(SpecRefusal::StableSwapZeroGamma))
            }
            Self::Decoding { message } => {
                BuilderErrorClass::Failure(BuildFailure::Decoding(message.clone()))
            }
            Self::Db(inner) => BuilderErrorClass::Failure(BuildFailure::Db(inner.to_string())),
            Self::MissingIdentity { message } => {
                BuilderErrorClass::Failure(BuildFailure::MissingIdentity(message.clone()))
            }
            Self::ChainIdUnrepresentable { .. } => {
                BuilderErrorClass::Failure(BuildFailure::MissingIdentity(self.to_string()))
            }
            Self::TickAssembly(inner) => BuilderErrorClass::Failure(tick_assembly_failure(inner)),
            Self::PerPoolFee { .. } | Self::AerodromeFee { .. } => {
                BuilderErrorClass::Failure(BuildFailure::Fee(self.to_string()))
            }
        }
    }
}

/// The registration stamp for a read resolved at `block`: the block the reads
/// actually used, typed at the write door — never a fabricated `0`.
fn update_block_stamp(block: u64) -> u64 {
    crate::bot_core::refresh::UpdateBlock::read_at(block).stamp()
}

/// The DISPLAY placeholders an unanswered `name()` / `symbol()` renders as,
/// mirroring `erc20.py::UNKNOWN_NAME/UNKNOWN_SYMBOL` (the canonical Python
/// display constants). They announce an absence; they are not measurements.
///
/// There is deliberately NO decimals twin: `decimals` is not display metadata
/// but the scale factor a pool's amounts are converted with, so an unread
/// value has no truthful stand-in and no read may mint one.
const UNKNOWN_NAME: &str = "Unknown Token";
const UNKNOWN_SYMBOL: &str = "UNKNOWN";

/// Fetch ERC-20 `name()` / `symbol()` / `decimals()` for MANY tokens in ONE
/// Multicall3 `aggregate3` call — the shared read (`degenbot_rpc::erc20`)
/// folded to this seam's all-or-nothing per-token tuple: a token whose
/// metadata is not wholly present is `None`, matching the single-token
/// fallback contract the Python builder seam carries. The selector, decode,
/// fallback, and per-token degradation mechanics live in the shared read;
/// what a `None` becomes is the caller's policy.
#[expect(clippy::missing_errors_doc)]
pub async fn fetch_erc20_metadata_batch(
    read: &impl ContractRead,
    addresses: &[Address],
) -> Result<Vec<Option<(String, String, u64)>>, degenbot_core::errors::ProviderError> {
    let metas = erc20::read_batch(read, addresses, erc20::MetadataShape::LowerOnly, None).await?;
    Ok(metas.into_iter().map(complete).collect())
}

/// One token's metadata exactly as its reads ANSWERED it: each field is
/// `Some` only where a DB row, the eager batched read, or the
/// alternate-prototype fallback answered, and `None` where nothing did.
///
/// This carrier is the fix for the fabricated triple it replaced
/// (`name.unwrap_or_else(UNKNOWN_NAME)`, `decimals.unwrap_or(18)`): a failed
/// read no longer renders as a placeholder that later readers take for a
/// measurement. What a `None` becomes is the caller's policy, applied at the
/// registry door that owns it.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct ResolvedMetadata {
    /// The `name()` answer, when a read answered.
    pub name: Option<String>,
    /// The `symbol()` answer, when a read answered.
    pub symbol: Option<String>,
    /// The `decimals()` answer, when a read answered.
    pub decimals: Option<u8>,
}

impl ResolvedMetadata {
    /// The `(name, symbol, decimals)` triple the token registry of record may
    /// hold: the read's name and symbol (an unanswered one renders as the
    /// announced display placeholder) and the READ decimals.
    ///
    /// `None` when `decimals` was never read. A registered token's decimals is
    /// consumed as a measurement — it is the scale factor a stable pool's
    /// invariant multiplies by and a swap's amounts are converted with — so
    /// "the usual 18" would make a failed read indistinguishable from a real
    /// 18-decimal token for every later reader. The caller refuses instead.
    #[must_use]
    pub fn registry_triple(self) -> Option<(String, String, u8)> {
        let decimals = self.decimals?;
        // fact-fallback: an unanswered name renders as the announced display placeholder
        let name = self.name.unwrap_or_else(|| UNKNOWN_NAME.to_owned());
        // fact-fallback: an unanswered symbol renders as the announced display placeholder
        let symbol = self.symbol.unwrap_or_else(|| UNKNOWN_SYMBOL.to_owned());
        Some((name, symbol, decimals))
    }
}

impl From<(String, String, u8)> for ResolvedMetadata {
    /// A wholly answered triple (the complete DB row, or the complete eager
    /// read): every field is a reading.
    fn from((name, symbol, decimals): (String, String, u8)) -> Self {
        Self {
            name: Some(name),
            symbol: Some(symbol),
            decimals: Some(decimals),
        }
    }
}

/// One token's built metadata, or the typed failure for that token alone.
pub type MetadataOutcome = Result<ResolvedMetadata, PoolBuilderError>;

/// Resolve ERC-20 token metadata DB-first, then on-chain, with the
/// alternate-prototype + UNKNOWN fallbacks — the core twin of
/// `Erc20Builder.build` steps 3–5.
///
/// Order:
/// 1. `io.fetch_erc20_token(chain_id, address)` — prefer the persisted row's
///    `name`/`symbol`/`decimals` when present.
/// 2. If any field is missing, guard that a contract is deployed
///    (`get_code` non-empty), then run the all-or-nothing lower-spelling read
///    (`degenbot_rpc::erc20`, `LowerOnly`) and backfill missing fields.
/// 3. Any field still missing falls back to the alternate prototype reads
///    (`name()/NAME()`, `symbol()/SYMBOL()`, `decimals()/DECIMALS()`); a field
///    no read answered stays ABSENT (`None`), never a fabricated value.
/// 4. When the DB row existed but was fully blank, write the resolved values
///    back best-effort.
///
/// Returns the [`ResolvedMetadata`] its reads answered. This is a pure read fn over
/// [`ConstructionIo`] (no `BotState`) so a standalone `cargo add degenbot`
/// consumer can reach it via the umbrella; it does NOT itself register the
/// token — the `PyBot.build_erc20_token` seam calls this then
/// `BotState::register_token`.
///
/// # Errors
///
/// Returns [`PoolBuilderError::Rpc`] on an RPC failure, [`PoolBuilderError::Db`]
/// on a DB read failure, and [`PoolBuilderError::Decoding`] when no contract is
/// deployed at `address`. A refused metadata write-back does NOT fail the
/// resolution: the resolved values are returned and the refusal is counted by
/// name ([`metadata_write_back_refusals`]) and logged.
///
/// # Panics
///
/// Never panics.
pub async fn build_erc20_metadata(
    io: &ConstructionIo,
    chain_id: i64,
    address: Address,
    block: Option<u64>,
) -> Result<ResolvedMetadata, PoolBuilderError> {
    // 1. DB-first: a fully populated row answers without any network read. A
    //    handle with NO database explicitly takes the network-only path rather
    //    than reading an absent row from an erased missing dependency.
    let db_row = match io.db_presence() {
        DbPresence::Absent => None,
        DbPresence::Present => io.fetch_erc20_token(chain_id, address).await?,
    };
    if let Some(triple) = db_row.as_ref().and_then(complete_row) {
        return Ok(ResolvedMetadata::from(triple));
    }

    // 2. Contract-present guard, then the eager lower-spelling read (the
    //    shared read's exact single-token shape), then the one per-token tail
    //    both construction shapes share.
    let code = io.get_code(address, block).await?;
    if code.is_empty() {
        return Err(PoolBuilderError::Decoding {
            message: "No contract deployed at this address".to_owned(),
        });
    }
    let meta = erc20::read(
        io,
        address,
        erc20::MetadataShape::LowerOnly,
        erc20::FieldMask::ALL,
        None,
    )
    .await
    .map_err(PoolBuilderError::Rpc)?;
    fill_missing_metadata(io, chain_id, address, db_row.as_ref(), complete(meta)).await
}

/// Build MANY tokens' metadata: the batch call shape over the same per-token
/// choreography [`build_erc20_metadata`] runs — one result per input address,
/// in input order, with each token resolved and written back independently so
/// one broken token is a failure OF THAT TOKEN and never an all-or-nothing
/// abort of the batch.
///
/// Order (per token, identical to [`build_erc20_metadata`]):
/// 1. DB-first: prefer the persisted row's fields when all present.
/// 2. Any token still missing fields needs network metadata: those tokens'
///    eager lower-spelling reads ride ONE `aggregate3`
///    ([`erc20::read_batch`], [`erc20::MetadataShape::LowerOnly`]) instead of
///    one round trip each.
/// 3. Per-token alternate-prototype fallback; a field no read answered stays
///    absent.
/// 4. Per-token write-back of a fully blank DB row.
///
/// # Errors
///
/// Per token: [`PoolBuilderError::Rpc`] / [`PoolBuilderError::Db`] /
/// [`PoolBuilderError::Decoding`] (no contract deployed). A failure in one
/// entry does not stop the others.
pub async fn build_erc20_metadata_batch(
    io: &ConstructionIo,
    chain_id: i64,
    addresses: &[Address],
    block: Option<u64>,
) -> Vec<MetadataOutcome> {
    // 1. DB-first, in input order. `None` = the token needs network metadata.
    let mut db_rows: Vec<Option<Erc20TokenRow>> = Vec::with_capacity(addresses.len());
    let mut out: Vec<Option<MetadataOutcome>> = Vec::with_capacity(addresses.len());
    for &address in addresses {
        if io.db_presence() == DbPresence::Absent {
            out.push(None);
            db_rows.push(None);
            continue;
        }
        match io.fetch_erc20_token(chain_id, address).await {
            Ok(row) => {
                let complete_row = row.as_ref().and_then(complete_row);
                out.push(complete_row.map(|triple| Ok(ResolvedMetadata::from(triple))));
                db_rows.push(row);
            }
            Err(err) => {
                out.push(Some(Err(PoolBuilderError::from(err))));
                db_rows.push(None);
            }
        }
    }

    // 2. ONE eager batch for every token that still needs network metadata.
    let needs_network: Vec<usize> = (0..addresses.len())
        .filter(|&index| out[index].is_none())
        .collect();
    let mut eager: Vec<Option<(String, String, u64)>> = vec![None; addresses.len()];
    if !needs_network.is_empty() {
        let wanted: Vec<Address> = needs_network
            .iter()
            .map(|&index| addresses[index])
            .collect();
        match fetch_erc20_metadata_batch(io, &wanted).await {
            Ok(metas) => {
                for (index, meta) in needs_network.iter().copied().zip(metas) {
                    eager[index] = meta;
                }
            }
            Err(error) => {
                for index in needs_network {
                    out[index] = Some(Err(PoolBuilderError::Rpc(error.clone())));
                }
            }
        }
    }

    // 3-4. The shared per-token tail: the contract guard, the fallback, and
    //      the write-back — one token at a time, so a failure lands on that
    //      token's slot alone.
    for (index, &address) in addresses.iter().enumerate() {
        if out[index].is_some() {
            continue;
        }
        let built = match io.get_code(address, block).await {
            Ok(code) if code.is_empty() => Err(PoolBuilderError::Decoding {
                message: "No contract deployed at this address".to_owned(),
            }),
            Err(err) => Err(PoolBuilderError::from(err)),
            Ok(_) => {
                fill_missing_metadata(
                    io,
                    chain_id,
                    address,
                    db_rows[index].as_ref(),
                    eager[index].take(),
                )
                .await
            }
        };
        out[index] = Some(built);
    }

    // Every slot is resolved above; the defensive arm is unreachable shape,
    // not a policy.
    out.into_iter()
        .map(|slot| {
            // fact-fallback: every slot is resolved above; this arm is unreachable shape, and it refuses
            slot.unwrap_or(Err(PoolBuilderError::Decoding {
                message: "metadata resolution produced no result".to_owned(),
            }))
        })
        .collect()
}

/// The complete metadata triple the eager read answered, or `None`: the eager
/// leg contributes only when it answered WHOLE (its own all-or-nothing
/// contract), so a partial answer falls to the fallback per field.
fn complete(meta: erc20::TokenMetadata) -> Option<(String, String, u64)> {
    match (meta.name, meta.symbol, meta.decimals) {
        (Some(name), Some(symbol), Some(decimals)) => Some((name, symbol, decimals)),
        _ => None,
    }
}

#[cfg(test)]
mod metadata_tests {
    use super::{complete_row, Erc20TokenRow};
    use alloy::primitives::Address;

    fn row(name: Option<&str>, symbol: Option<&str>, decimals: Option<i64>) -> Erc20TokenRow {
        Erc20TokenRow {
            id: 1,
            chain: 1,
            address: Address::from([0x11u8; 20]),
            name: name.map(str::to_owned),
            symbol: symbol.map(str::to_owned),
            decimals,
        }
    }

    /// A row answers the triple only when every field is a READING. A decimals
    /// value the `u8` width cannot hold is ABSENT — it used to narrow to the
    /// display sentinel `18`, which is the scale factor a stable pool's
    /// invariant multiplies by and then persists as a measurement.
    #[test]
    fn a_db_row_whose_decimals_do_not_fit_is_absent_not_eighteen() {
        assert_eq!(
            complete_row(&row(Some("Dai"), Some("DAI"), Some(18))),
            Some(("Dai".to_owned(), "DAI".to_owned(), 18))
        );
        assert_eq!(
            complete_row(&row(Some("Dai"), Some("DAI"), Some(1_000))),
            None,
            "an unrepresentable decimals value is absent, never the sentinel 18"
        );
        assert_eq!(
            complete_row(&row(Some("Dai"), Some("DAI"), None)),
            None,
            "a missing field sends the token to the network leg"
        );
    }
}

/// A fully populated DB row as the same triple, or `None` when any field is
/// missing (which is what sends the token to the network leg).
fn complete_row(row: &Erc20TokenRow) -> Option<(String, String, u8)> {
    match (&row.name, &row.symbol, row.decimals) {
        (Some(name), Some(symbol), Some(decimals)) => {
            Some((name.clone(), symbol.clone(), u8::try_from(decimals).ok()?))
        }
        _ => None,
    }
}

/// ERC-20 metadata write-backs the DB has refused.
///
/// The write-back persists a resolved triple for a blank DB row; a refusal
/// leaves the row blank (the caller still gets the resolved values), so the
/// counter is the only observation an operator or a caller can see. A dropped
/// result made "persisted" and "refused" one answer.
static METADATA_WRITE_BACK_REFUSALS: AtomicU64 = AtomicU64::new(0);

/// How many ERC-20 metadata write-backs the DB has refused this process — the
/// name [`fill_missing_metadata`]'s refusal lands under.
#[must_use]
pub fn metadata_write_back_refusals() -> u64 {
    METADATA_WRITE_BACK_REFUSALS.load(Ordering::Relaxed)
}

/// The per-token tail both construction shapes share: apply the eager triple
/// (when the shape's eager leg answered whole) to the fields the DB row left
/// missing, then the alternate-prototype fallback over whatever is still
/// missing, then the blank-row write-back. A field no read answered comes back
/// ABSENT — this tail fabricates no value for it.
async fn fill_missing_metadata(
    io: &ConstructionIo,
    chain_id: i64,
    address: Address,
    db_row: Option<&Erc20TokenRow>,
    eager: Option<(String, String, u64)>,
) -> Result<ResolvedMetadata, PoolBuilderError> {
    let mut name = db_row.and_then(|r| r.name.clone());
    let mut symbol = db_row.and_then(|r| r.symbol.clone());
    let mut decimals = db_row
        .and_then(|r| r.decimals)
        .and_then(|dec| u8::try_from(dec).ok());

    if let Some((n, s, d)) = eager {
        if name.is_none() {
            name = Some(n);
        }
        if symbol.is_none() {
            symbol = Some(s);
        }
        if decimals.is_none() {
            decimals = u8::try_from(d).ok();
        }
    }

    // Per-field alternate-prototype fallback for anything still missing — one
    // masked fall-through read over the missing fields, in field order.
    let missing = erc20::FieldMask {
        name: name.is_none(),
        symbol: symbol.is_none(),
        decimals: decimals.is_none(),
    };
    let fallback = erc20::read(
        io,
        address,
        erc20::MetadataShape::LowerUpperFallThrough,
        missing,
        None,
    )
    .await
    .map_err(PoolBuilderError::Rpc)?;
    // The fallback's answers land where it answered; the fields it also could
    // not answer stay `None`.
    if name.is_none() {
        name = fallback.name;
    }
    if symbol.is_none() {
        symbol = fallback.symbol;
    }
    if decimals.is_none() {
        decimals = fallback.decimals.and_then(|d| u8::try_from(d).ok());
    }

    // Write back when the DB row existed but was fully blank — and only the
    // fields a read ANSWERED: persisting an absence would mint it as a measured
    // fact for every later reader (the decimals also scale a stable pool's
    // invariant), so unanswered fields stay blank.
    if db_row.is_some_and(|r| r.name.is_none() && r.symbol.is_none() && r.decimals.is_none())
        && (name.is_some() || symbol.is_some() || decimals.is_some())
    {
        let addr_hex = address_to_checksum_string(&address);
        if let Err(error) = io
            .update_erc20_token_metadata(
                chain_id,
                &addr_hex,
                name.as_deref(),
                symbol.as_deref(),
                decimals.map(i64::from),
            )
            .await
        {
            METADATA_WRITE_BACK_REFUSALS.fetch_add(1, Ordering::Relaxed);
            op_warn!(
                domain = state,
                chain = chain_id,
                token = %addr_hex,
                refusals = metadata_write_back_refusals(),
                %error,
                "ERC-20 metadata write-back refused; the resolved values are used but the DB row stays blank"
            );
        }
    }

    Ok(ResolvedMetadata {
        name,
        symbol,
        decimals,
    })
}

// ---------------------------------------------------------------------------
// Pool-identity and fee reads
//
// The multi-read assemblies a builder runs before it can name a pool. Each is a
// fixed sequence of single reads over the one call step — no fallback, no
// swallow: a pool that cannot answer fails its build instead of degrading into
// a shape the state machine would have to defend against.
// ---------------------------------------------------------------------------

/// A V2-style pool's immutable identity, read from the pool itself.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct V2Immutable {
    /// The factory that deployed the pool.
    pub factory: Address,
    /// The pool's first token.
    pub token0: Address,
    /// The pool's second token.
    pub token1: Address,
}

/// A V3-style pool's immutable identity plus its fee tier.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct V3Immutable {
    /// The factory that deployed the pool.
    pub factory: Address,
    /// The pool's first token.
    pub token0: Address,
    /// The pool's second token.
    pub token1: Address,
    /// The pool's fee in hundredths of a bip.
    pub fee: u32,
    /// The pool's tick spacing.
    pub tick_spacing: i32,
}

/// Fetch a V2-style pool's `factory()` / `token0()` / `token1()`.
///
/// A RESOLVED factory is consumed instead of re-read (`resolved_factory =
/// None` reads it) — the identity module's one `factory()` read is never
/// issued twice for one construction.
///
/// # Errors
///
/// Returns a [`ProviderError`] when any of the reads fails.
pub(crate) async fn fetch_v2_immutable_data(
    read: &impl ContractRead,
    address: &Address,
    resolved_factory: Option<Address>,
    block: Option<u64>,
) -> Result<V2Immutable, ProviderError> {
    let factory = match resolved_factory {
        Some(factory) => factory,
        None => {
            read.read(*address, IPoolIdentity::factoryCall {}, block)
                .await?
        }
    };
    Ok(V2Immutable {
        factory,
        token0: read
            .read(*address, IPoolIdentity::token0Call {}, block)
            .await?,
        token1: read
            .read(*address, IPoolIdentity::token1Call {}, block)
            .await?,
    })
}

/// Fetch a V3-style pool's `factory()` / `token0()` / `token1()` / `fee()` /
/// `tickSpacing()`.
///
/// A RESOLVED factory is consumed instead of re-read (`resolved_factory =
/// None` reads it) — the identity module's one `factory()` read is never
/// issued twice for one construction.
///
/// # Errors
///
/// Returns a [`ProviderError`] when any of the reads fails.
pub(crate) async fn fetch_v3_immutable_data(
    read: &impl ContractRead,
    address: &Address,
    resolved_factory: Option<Address>,
    block: Option<u64>,
) -> Result<V3Immutable, ProviderError> {
    let factory = match resolved_factory {
        Some(factory) => factory,
        None => {
            read.read(*address, IPoolIdentity::factoryCall {}, block)
                .await?
        }
    };
    let token0 = read
        .read(*address, IPoolIdentity::token0Call {}, block)
        .await?;
    let token1 = read
        .read(*address, IPoolIdentity::token1Call {}, block)
        .await?;
    // Both getters are declared at their on-chain widths (`uint24` / `int24`),
    // so the decode is the range check: an out-of-width answer is a decode
    // failure here and never a fee or a spacing that was truncated to fit.
    let fee: U24 = abi::fetch_no_arg_value(read, b"fee()", address, block).await?;
    let tick_spacing: I24 = abi::fetch_no_arg_value(read, b"tickSpacing()", address, block).await?;
    Ok(V3Immutable {
        factory,
        token0,
        token1,
        fee: fee.to::<u32>(),
        tick_spacing: tick_spacing.as_i32(),
    })
}

/// A `slot0` tick wider than the `i32` the pool state stores.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) struct Slot0TickWidth {
    /// The tick the read answered.
    pub(crate) tick: I256,
}

impl fmt::Display for Slot0TickWidth {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(
            f,
            "slot0 tick {} does not fit the stored tick width",
            self.tick
        )
    }
}

/// Narrow a `slot0` tick — `int24` on the wire, carried as `I256` — to the `i32`
/// the pool state stores.
///
/// The read already validates the field's `int24` width, so every tick a pool
/// answers narrows; the checked conversion is what keeps a value that does not
/// fit (a hand-built [`Slot0Prefix`], a future width) a named refusal instead of
/// an `unwrap_or(0)` that would seed or refresh the pool at a fabricated tick.
///
/// ONE home for both readers — construction ([`build_v3`] / [`build_v4`]) and
/// refresh (`bot_core::refresh`) — so one rule decides what a tick the state
/// cannot hold means, and each caller adds only the context it owns (the
/// contract, or the pool id).
///
/// # Errors
///
/// [`Slot0TickWidth`] when `tick` does not fit the stored `i32` width.
pub(crate) fn narrow_slot0_tick(tick: I256) -> Result<i32, Slot0TickWidth> {
    i32::try_from(tick).map_err(|_| Slot0TickWidth { tick })
}

/// Camelot V2 pool fee configuration read from the pool (ADR-005).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct CamelotState {
    /// The pool's `stableSwap()` flag.
    pub stable: bool,
    /// `FEE_DENOMINATOR()` return (a `uint256`).
    pub fee_denominator: U256,
    /// `token0FeePercent()` return.
    pub token0_fee_percent: u64,
    /// `token1FeePercent()` return.
    pub token1_fee_percent: u64,
}

/// Fetch a Camelot V2 pool's `stableSwap()` flag and fee configuration
/// (ADR-005). The four probes are independent reads over the one call step.
///
/// This is the only read that answers a stable pool's `< 100`% fee: the fee
/// is per-pool state (`token0FeePercent` / `token1FeePercent` over the pool's
/// own `FEE_DENOMINATOR()`), not a deployment constant, so [`build_v2`] reads
/// it here rather than trusting the preset's pair.
///
/// # Errors
///
/// Returns a [`ProviderError`] when any of the four reads fails.
pub async fn fetch_camelot_state(
    read: &impl ContractRead,
    address: &Address,
    block: Option<u64>,
) -> Result<CamelotState, ProviderError> {
    Ok(CamelotState {
        stable: abi::fetch_no_arg_value(read, b"stableSwap()", address, block).await?,
        fee_denominator: abi::fetch_no_arg_value(read, b"FEE_DENOMINATOR()", address, block)
            .await?,
        token0_fee_percent: abi::fetch_no_arg_value::<U256>(
            read,
            b"token0FeePercent()",
            address,
            block,
        )
        .await?
        .to::<u64>(),
        token1_fee_percent: abi::fetch_no_arg_value::<U256>(
            read,
            b"token1FeePercent()",
            address,
            block,
        )
        .await?
        .to::<u64>(),
    })
}

/// Aerodrome V2 common data: the `stable()` flag (read on the pool, which
/// disambiguates the shared volatile/stable factory) and the
/// `getFee(address,bool)` unidirectional fee (read on the factory).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct AerodromeV2Common {
    /// The pool's `stable()` flag.
    pub stable: bool,
    /// Unidirectional fee in basis points (Aerodrome fee denominator `10_000`).
    pub fee_bps: u64,
}

/// Fetch an Aerodrome V2 pool's `stable()` flag + `getFee()` fee.
///
/// # Errors
///
/// Returns a [`ProviderError`] when either read fails.
pub async fn fetch_aerodrome_stable_and_fee(
    read: &impl ContractRead,
    address: &Address,
    factory: &Address,
    block: Option<u64>,
) -> Result<AerodromeV2Common, ProviderError> {
    let stable: bool = abi::fetch_no_arg_value(read, b"stable()", address, block).await?;
    // The fee read takes the pool's own `stable()` answer, so the stable flag
    // must be known before it — the one data dependency in this assembly.
    let fee_bps = read
        .read(
            *factory,
            IAerodromeFactory::getFeeCall {
                pool: *address,
                stable,
            },
            block,
        )
        .await?
        .to::<u64>();
    Ok(AerodromeV2Common { stable, fee_bps })
}

/// Resolve the [`DexIdentity`] preset (variant + factory + deployer + `init_hash`
/// + default fees) for a pool whose `factory()` has been read.
///
/// Matches the factory against the built-in [`DexIdentity`] presets. The
/// volatile-vs-stable variants share a factory (Camelot, Aerodrome), so for
/// those the pool's own `stableSwap()` / `stable()` read call disambiguates —
/// the built-in "read the contract to pick the DEX variant" mechanism.
///
/// Returns `None` for an unknown factory (ad-hoc / unregistered deployment); the
/// caller decides whether to error or fall back.
///
/// # Errors
///
/// Returns a [`ProviderError`] only if the disambiguating stable flag read
/// reverts (the pool is a degenerate/partial contract).
pub async fn resolve_v2_dex(
    io: &ConstructionIo,
    address: Address,
    factory: Address,
    block: Option<u64>,
) -> Result<Option<DexIdentity>, ProviderError> {
    if factory == dex_identity::CAMELOT_V2_STABLE.factory {
        let stable: bool = abi::fetch_no_arg_value(io, b"stableSwap()", &address, block).await?;
        Ok(Some(if stable {
            dex_identity::CAMELOT_V2_STABLE
        } else {
            dex_identity::CAMELOT_V2_VOLATILE
        }))
    } else if factory == dex_identity::AERODROME_V2_STABLE.factory {
        let stable: bool = abi::fetch_no_arg_value(io, b"stable()", &address, block).await?;
        Ok(Some(if stable {
            dex_identity::AERODROME_V2_STABLE
        } else {
            dex_identity::AERODROME_V2_VOLATILE
        }))
    } else if factory == dex_identity::UNISWAP_V2.factory {
        Ok(Some(dex_identity::UNISWAP_V2))
    } else if factory == dex_identity::SUSHISWAP_V2.factory {
        Ok(Some(dex_identity::SUSHISWAP_V2))
    } else if factory == dex_identity::PANCAKESWAP_V2.factory {
        Ok(Some(dex_identity::PANCAKESWAP_V2))
    } else if factory == dex_identity::SWAPBASED_V2.factory {
        Ok(Some(dex_identity::SWAPBASED_V2))
    } else {
        Ok(None)
    }
}

/// The retained-gamma numerator for one direction of a Camelot solidly-stable
/// pool: `FEE_DENOMINATOR() - tokenFeePercent()`.
///
/// The V2 identity stores the post-fee RETAINED fraction `(gamma, denom)`; the
/// solidly math takes the complement as the fee, so a gamma of zero is a 100%
/// fee and prices every swap at zero output. That is exactly the shape of the
/// `CAMELOT_V2_STABLE` preset's `(0, denom)` "read the pool" marker, so a
/// percent that retains nothing — or a denominator that cannot carry the
/// percent — refuses the build by address instead of registering a pool that
/// cannot quote.
///
/// # Errors
///
/// [`PoolBuilderError::CamelotStableFee`] naming the pool when the denominator
/// is zero, the percent exceeds it, or the percent leaves no gamma.
fn retained_gamma(
    address: Address,
    denominator: u64,
    fee_percent: u64,
) -> Result<FeeRatio, PoolBuilderError> {
    let refuse = |detail: String| PoolBuilderError::CamelotStableFee { address, detail };
    let gamma = denominator.checked_sub(fee_percent).ok_or_else(|| {
        refuse(format!(
            "token fee percent {fee_percent} exceeds FEE_DENOMINATOR() {denominator}"
        ))
    })?;
    // The address-carrying refusal is the surface: the ratio's own bound is
    // what decides, and the door re-states its reason with the pool's address.
    FeeRatio::new(gamma, denominator).map_err(|refusal| {
        refuse(format!(
            "token fee percent {fee_percent} over FEE_DENOMINATOR() {denominator} \
             is not a priceable retained ratio: {refusal}"
        ))
    })
}

/// A Camelot solidly-stable pool's fee configuration in the V2 identity's
/// retained-gamma convention: one pair per direction over the denominator they
/// share.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
struct CamelotFees {
    /// The RETAINED ratio for token0 → token1.
    token0: FeeRatio,
    /// The RETAINED ratio for token1 → token0.
    token1: FeeRatio,
}

/// Build a Camelot solidly-stable pool's fee configuration from the pool's own
/// per-token percents.
///
/// # Errors
///
/// [`PoolBuilderError::CamelotStableFee`] naming the pool when
/// `FEE_DENOMINATOR()` does not fit `u64` or a token percent leaves no
/// retained gamma (see [`retained_gamma`]).
fn camelot_stable_fee(
    address: Address,
    state: &CamelotState,
) -> Result<CamelotFees, PoolBuilderError> {
    let denominator =
        u64::try_from(state.fee_denominator).map_err(|_| PoolBuilderError::CamelotStableFee {
            address,
            detail: format!(
                "FEE_DENOMINATOR() {} does not fit u64",
                state.fee_denominator
            ),
        })?;
    Ok(CamelotFees {
        token0: retained_gamma(address, denominator, state.token0_fee_percent)?,
        token1: retained_gamma(address, denominator, state.token1_fee_percent)?,
    })
}

/// Assemble `build_v2` params for a V2-style constant-product pool.
///
/// Reads immutable data (`factory()`/`token0()`/`token1()`), `getReserves()`,
/// resolves the [`DexIdentity`] preset via the built-in factory match + stable
/// read, verifies the CREATE2 address, and resolves deployment
/// deployer/`init_hash` through the deployment table's admission policy —
/// producing a [`RegisterV2PoolParams`] ready for `BotState::register_v2_pool`
/// with no Python round-trip.
///
/// A Camelot solidly-stable pool's fee is per-pool state, so this reads the
/// pool's own `token0FeePercent()` / `token1FeePercent()` over its
/// `FEE_DENOMINATOR()` ([`fetch_camelot_state`]) and never the preset's
/// `(0, denom)` marker: the preset pair is a "read the pool" signal, and a
/// registered pool carrying it would price every swap at zero output.
///
/// # Errors
///
/// Returns [`PoolBuilderError::UnknownVariant`] for an unregistered factory,
/// [`PoolBuilderError::Identity`] on a CREATE2 mismatch (when the factory ships
/// in the JSON), [`PoolBuilderError::UnverifiedInitHash`] when the
/// `(chain, factory)` has no measured init hash on a real other network,
/// [`PoolBuilderError::CamelotStableFee`] when a stable pool's fee
/// configuration cannot be read into a non-zero retained gamma, or an RPC/spec
/// error.
pub async fn build_v2(
    chain_id: u64,
    address: Address,
    io: &ConstructionIo,
    block: Option<u64>,
) -> Result<RegisterV2PoolParams, PoolBuilderError> {
    build_v2_with_factory(chain_id, address, None, io, block)
        .await
        .map(|built| built.params)
}

/// [`build_v2`] over a RESOLVED factory — the construction route's arm: the
/// identity module's one `factory()` read is consumed here instead of re-read
/// (`resolved_factory = None` reads it).
pub(crate) async fn build_v2_with_factory(
    chain_id: u64,
    address: Address,
    resolved_factory: Option<Address>,
    io: &ConstructionIo,
    block: Option<u64>,
) -> Result<Built<RegisterV2PoolParams>, PoolBuilderError> {
    // Resolve ONCE: every read below and the registration stamp name the same
    // block, and a caller who resolved none reads at the head it is stamped
    // with — never the `0` every reader treats as never-advanced.
    let block = crate::bot_core::refresh::resolve_block(io, block).await?;
    let imm = fetch_v2_immutable_data(io, &address, resolved_factory, Some(block)).await?;
    let v2 = V2Reserves::read(io, address, Some(block)).await?;
    let (r0, r1) = (v2.reserve0, v2.reserve1);
    let id = resolve_v2_dex(io, address, imm.factory, Some(block))
        .await?
        .ok_or(PoolBuilderError::UnknownVariant {
            factory: imm.factory,
        })?;

    let reserve0 = spec_bounds::narrow_v2_reserve(r0, "reserve0")
        .map_err(|_| PoolBuilderError::Spec(SpecRefusal::V2Reserve))?;
    let reserve1 = spec_bounds::narrow_v2_reserve(r1, "reserve1")
        .map_err(|_| PoolBuilderError::Spec(SpecRefusal::V2Reserve))?;

    let standing =
        parity::verify_v2_create2(chain_id, imm.factory, address, imm.token0, imm.token1)
            .map_err(|divergence| PoolBuilderError::Identity(Box::new(divergence)))?;

    let deployer = deployments::resolve_deployer(chain_id, imm.factory);
    let init_hash: B256 = deployments::admit_init_hash(
        chain_id,
        imm.factory,
        deployments::resolve_v2_init_hash(chain_id, imm.factory),
    )?
    .hash();

    let stable_swap = matches!(id.variant, DexVariant::CamelotV2Stable);
    // `stableSwap()` rides the fee read: the species and the fee configuration
    // are one fact about a Camelot pool, and the construction read memo serves
    // the resolver's identical read for free.
    let (fee_token0, fee_token1) = if stable_swap {
        let camelot = fetch_camelot_state(io, &address, Some(block)).await?;
        let fees = camelot_stable_fee(address, &camelot)?;
        (fees.token0, fees.token1)
    } else {
        // The preset -> params boundary: a declared ratio converts, a
        // per-pool marker refuses (that deployment's own door reads the fee).
        let declared = |fee: FeeSpec| {
            fee.ratio().ok_or(PoolBuilderError::PerPoolFee {
                address,
                variant: id.variant,
            })
        };
        (declared(id.fee_token0)?, declared(id.fee_token1)?)
    };

    Ok(Built {
        params: RegisterV2PoolParams {
            address,
            token0: imm.token0,
            token1: imm.token1,
            reserve0,
            reserve1,
            fee_token0,
            fee_token1,
            factory: imm.factory,
            deployer,
            init_hash,
            update_block: update_block_stamp(block),
            variant: id.variant,
            stable_swap,
        },
        standing,
    })
}

/// Build an Aerodrome V2 (constant-product, unidirectional-fee) pool: a bare
/// `(chain_id, address)` becomes
/// a [`RegisterAerodromeV2PoolParams`] ready for `BotState::register_aerodrome_pool`.
///
/// The Aerodrome volatile/stable pair shares one factory, so the two reads the
/// `getReserves` probe can't reach are: `stable()` on the pool (picks the
/// variant) and `getFee(address,bool)` on the factory (the unidirectional fee;
/// `10_000` = 100%). CREATE2 identity is verified against the JSON-sourced
/// EIP-1167 deployer + implementation (the Aerodrome parity gap).
///
/// # Errors
///
/// Returns [`PoolBuilderError::Rpc`] on an RPC/decode failure,
/// [`PoolBuilderError::Spec`] with [`SpecRefusal::V2Reserve`] on an out-of-u112
/// bounds reserve, or [`PoolBuilderError::Identity`] on an EIP-1167 address
/// mismatch or on a `(chain, factory)` no shipped row names: the clone
/// derivation has no assumed stand-in off the offline placeholder.
pub async fn build_aerodrome_v2(
    chain_id: u64,
    address: Address,
    io: &ConstructionIo,
    block: Option<u64>,
) -> Result<RegisterAerodromeV2PoolParams, PoolBuilderError> {
    build_aerodrome_v2_with_factory(chain_id, address, None, io, block)
        .await
        .map(|built| built.params)
}

/// [`build_aerodrome_v2`] over a RESOLVED factory — the construction route's
/// arm: the identity module's one `factory()` read is consumed here instead of
/// re-read (`resolved_factory = None` reads it).
pub(crate) async fn build_aerodrome_v2_with_factory(
    chain_id: u64,
    address: Address,
    resolved_factory: Option<Address>,
    io: &ConstructionIo,
    block: Option<u64>,
) -> Result<Built<RegisterAerodromeV2PoolParams>, PoolBuilderError> {
    let block = crate::bot_core::refresh::resolve_block(io, block).await?;
    let imm = fetch_v2_immutable_data(io, &address, resolved_factory, Some(block)).await?;
    let v2 = V2Reserves::read(io, address, Some(block)).await?;
    let (r0, r1) = (v2.reserve0, v2.reserve1);
    let common = fetch_aerodrome_stable_and_fee(io, &address, &imm.factory, Some(block)).await?;

    let id = if common.stable {
        dex_identity::AERODROME_V2_STABLE
    } else {
        dex_identity::AERODROME_V2_VOLATILE
    };

    let standing = parity::verify_aerodrome_v2_create2(
        chain_id,
        imm.factory,
        address,
        imm.token0,
        imm.token1,
        common.stable,
    )
    .map_err(|divergence| PoolBuilderError::Identity(Box::new(divergence)))?;

    let reserve0 = spec_bounds::narrow_v2_reserve(r0, "reserve0")
        .map_err(|_| PoolBuilderError::Spec(SpecRefusal::V2Reserve))?;
    let reserve1 = spec_bounds::narrow_v2_reserve(r1, "reserve1")
        .map_err(|_| PoolBuilderError::Spec(SpecRefusal::V2Reserve))?;

    // The Solidly stable invariant needs the `10**decimals` scale factors;
    // fetch the ERC-20 decimal counts for both tokens (unused by volatile
    // pools but always carried on the identity).
    let decimals0 = decimals_of(io, imm.token0, Some(block))
        .await?
        .try_into()
        .map_err(|_| PoolBuilderError::Decoding {
            message: "token0 decimals overflow u8 while building Aerodrome V2 pool".into(),
        })?;
    let decimals1 = decimals_of(io, imm.token1, Some(block))
        .await?
        .try_into()
        .map_err(|_| PoolBuilderError::Decoding {
            message: "token1 decimals overflow u8 while building Aerodrome V2 pool".into(),
        })?;

    // The read's `getFee` is a fraction over Aerodrome's `FEE_DENOMINATOR`
    // (`10_000`); the door refuses an answer at or above it.
    let fee = V2Fee::new(common.fee_bps, 10_000)
        .map_err(|refusal| PoolBuilderError::AerodromeFee { address, refusal })?;

    Ok(Built {
        params: RegisterAerodromeV2PoolParams {
            address,
            token0: imm.token0,
            token1: imm.token1,
            factory: imm.factory,
            variant: id.variant,
            stable: common.stable,
            fee,
            token0_decimals: decimals0,
            token1_decimals: decimals1,
            reserve0,
            reserve1,
            update_block: update_block_stamp(block),
        },
        standing,
    })
}

// ---------------------------------------------------------------------------
// Balancer V2 constructors (builder follow-up: weighted + stable)
// ---------------------------------------------------------------------------

/// Balancer V2 pool-ID decoding (mirrors
/// `balancer_builder_base.py::decode_pool_id`). The 32-byte identifier packs
/// the pool contract address (bytes 0..20), `specialization` (uint16, 20..22)
/// and `nonce` (bytes 22..32).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
#[expect(dead_code)]
pub struct DecodedBalancerPoolId {
    /// The pool contract address (low 20 bytes of the identifier).
    pub pool_address: Address,
    /// Vault specialization (`0` General, `1` `MinimalSwapInfo`, `2` `TwoToken`).
    pub specialization: u16,
    /// Registration nonce.
    pub nonce: u64,
}

/// Decode a 32-byte Balancer V2 pool identifier.
#[must_use]
#[expect(dead_code)]
pub fn decode_balancer_pool_id(raw: &[u8; 32]) -> DecodedBalancerPoolId {
    DecodedBalancerPoolId {
        pool_address: Address::from_slice(&raw[0..20]),
        specialization: u16::from_be_bytes([raw[20], raw[21]]),
        nonce: u64::from_be_bytes([
            raw[22], raw[23], raw[24], raw[25], raw[26], raw[27], raw[28], raw[29],
        ]),
    }
}

/// Resolve a Balancer V2 stable pool's `StableMath` invariant version from the
/// pool's *shape*: a pool that lists its own address among the Vault tokens is a
/// `ComposableStablePool` (`bpt` present) and ships the monorepo `StableMath`
/// (always-roundDown `D_P`) — `1` (`INVARIANT_V1`); every non-composable stable
/// pool (`MetaStablePool`, the 2021 `StablePool`) ships the 2021 deployed
/// `StableMath` (roundUp `P_D`) — `2` (`INVARIANT_V2`).
///
/// The Vault specialization is NOT a family signal: it is derived from the
/// token count (`TwoToken` for 2-token pools), so the wstETH/WETH `MetaStablePool`
/// (`0x32296969…`, `specialization = 0x0002`) reads exactly like a 2-token
/// composable. Rate providers do not discriminate either — both families answer
/// `getRateProviders()` on mainnet. The BPT-in-tokens shape is the one signal
/// that is both family-exact (composable pools are the only pools registering
/// their own BPT as a Vault token) and already fetched by the builder, so it
/// costs no extra RPC.
#[must_use]
pub const fn derive_invariant_version(bpt_present: bool) -> u8 {
    if bpt_present {
        1
    } else {
        2
    }
}

/// The `2e18` constant (`0x1BC16D674EC80000`) that only appears in the
/// deployed bytecode of **V2** `WeightedPool` contracts (the `y == TWO`
/// fast-path in `powDown`/`powUp`). Absent from V1 `WeightedPool2Tokens`.
const POW_V2_TWO: [u8; 8] = [0x1B, 0xC1, 0x6D, 0x67, 0x4E, 0xC8, 0x00, 0x00];

/// Detect which `FixedPoint` library version a pool contract uses from its
/// deployed bytecode: V2 (`2`) if the `2e18` constant is present, else V1
/// (`1`). Returns the opaque `u8` discriminator `PowVersion` Rust stores.
#[must_use]
pub fn detect_pow_version(bytecode: &[u8]) -> u8 {
    if bytecode.windows(8).any(|w| w == POW_V2_TWO) {
        2
    } else {
        1
    }
}

/// Compute a single token's Balancer scaling factor `ONE * 10^(18 - decimals)`
/// (`ONE = 1e18`).
///
/// # Errors
///
/// Returns [`PoolBuilderError::Decoding`] when the token reports more than 18
/// decimals (the `10^(18 - decimals)` scale cannot be represented), or
/// [`PoolBuilderError::Rpc`] on an RPC/decode failure.
#[expect(clippy::cast_possible_truncation)]
async fn compute_scaling_factor(
    io: &ConstructionIo,
    token: Address,
    block: Option<u64>,
) -> Result<U256, PoolBuilderError> {
    let decimals = decimals_of(io, token, block).await?;
    if decimals > 18 {
        return Err(PoolBuilderError::Decoding {
            message: format!("token {token} has {decimals} decimals (> 18, unsupported)"),
        });
    }
    let one = U256::from(1_000_000_000_000_000_000u128); // 1e18
    let pow = U256::from(10u64.pow(18 - decimals as u32));
    Ok(one * pow)
}

/// Read an ERC-20 token's `decimals()` (`uint8`, right-aligned in its ABI
/// word) over the one call step.
///
/// # Errors
///
/// Returns [`PoolBuilderError::Rpc`] on an `eth_call`/decode failure.
async fn decimals_of(
    read: &impl ContractRead,
    token: Address,
    block: Option<u64>,
) -> Result<u64, PoolBuilderError> {
    abi::fetch_uint256_field(read, b"decimals()", &token, block)
        .await
        .map(|decimals| decimals.to::<u64>())
        .map_err(PoolBuilderError::Rpc)
}

/// A Balancer token's scaling factor, with an unreadable `decimals()` classified
/// as the pool fact it is.
///
/// A token that answers `decimals()` with nothing (no runtime code — a token
/// self-destructed after its pool was registered — or an empty return) cannot be
/// scaled, so the pool cannot be built. That is [`SpecRefusal::NoCodeCoin`], not
/// an RPC fault, which keeps a broken pool out of the retry class.
///
/// # Errors
///
/// Returns [`PoolBuilderError::Spec`] with [`SpecRefusal::NoCodeCoin`] when the
/// `decimals()` answer does not decode, or whatever
/// [`compute_scaling_factor`] returns for a transport fault.
async fn balancer_scaling_factor(
    io: &ConstructionIo,
    token: Address,
    block: Option<u64>,
) -> Result<U256, PoolBuilderError> {
    compute_scaling_factor(io, token, block)
        .await
        .map_err(|error| match error {
            PoolBuilderError::Rpc(degenbot_core::errors::ProviderError::DecodingError {
                ..
            }) => PoolBuilderError::Spec(SpecRefusal::NoCodeCoin),
            other => other,
        })
}

/// Assemble `build_balancer_weighted` params for a Balancer V2 weighted pool
/// (the Python builder's Rust twin): reads the 32-byte `poolId`,
/// the Vault `getPoolTokens`, `getSwapFeePercentage`, `getNormalizedWeights`,
/// detects the `PowVersion` from the deployed bytecode, and computes the token
/// scaling factors from on-chain `decimals()` — producing a
/// [`RegisterBalancerWeightedPoolParams`] ready for
/// `BotState::register_balancer_weighted_pool` with no Python round-trip.
///
/// Mirrors `balancer_builder.py::_build_weighted` step-for-step (the token
/// ERC-20 companion objects are built Python-side off the handle, as with
/// `build_v2`).
///
/// # Errors
///
/// Returns [`PoolBuilderError::Rpc`] on an RPC/decode failure,
/// [`PoolBuilderError::Spec`] with [`SpecRefusal::BalancerBrokenPool`] for a
/// pool whose own `getSwapEnabled()` reports swaps disabled, or
/// [`SpecRefusal::BalancerComposableWeighted`] for a pool whose own BPT is
/// among the Vault tokens, or [`PoolBuilderError::Decoding`] for a token
/// reporting more than 18 decimals.
pub async fn build_balancer_weighted(
    vault: Address,
    address: Address,
    io: &ConstructionIo,
    block: Option<u64>,
) -> Result<RegisterBalancerWeightedPoolParams, PoolBuilderError> {
    let block = crate::bot_core::refresh::resolve_block(io, block).await?;
    if !balancer_swap_enabled(io, address, Some(block)).await? {
        return Err(PoolBuilderError::Spec(SpecRefusal::BalancerBrokenPool));
    }

    let pool_id = BalancerPoolId::read(io, address, Some(block)).await?;
    let vault_tokens = io
        .read(
            vault,
            IBalancerVault::getPoolTokensCall {
                poolId: pool_id.0.into(),
            },
            Some(block),
        )
        .await?;
    let (tokens, balances) = (vault_tokens.tokens, vault_tokens.balances);

    // A composable weighted pool (`ManagedPool`) registers its own BPT as a
    // Vault token and reports weights only for the underlying tokens, so the
    // weight vector is one short of the Vault token vector — the arity the
    // weighted state requires. Refuse the shape by name here, before the fee /
    // weight / decimals reads and before the registration arity check.
    if tokens.contains(&address) {
        return Err(PoolBuilderError::Spec(
            SpecRefusal::BalancerComposableWeighted,
        ));
    }

    let fee = io
        .read(
            address,
            IBalancerPool::getSwapFeePercentageCall {},
            Some(block),
        )
        .await?;
    let weights = io
        .read(
            address,
            IBalancerPool::getNormalizedWeightsCall {},
            Some(block),
        )
        .await?;

    let bytecode = io.get_code(address, Some(block)).await?;
    let pow_version = detect_pow_version(&bytecode);

    let mut scaling_factors = Vec::with_capacity(tokens.len());
    for token in &tokens {
        scaling_factors.push(balancer_scaling_factor(io, *token, Some(block)).await?);
    }

    Ok(RegisterBalancerWeightedPoolParams {
        address,
        vault,
        pool_id: pool_id.0,
        tokens,
        weights,
        scaling_factors,
        swap_fee: fee.to::<u128>(),
        pow_version,
        balances,
        update_block: update_block_stamp(block),
    })
}

/// Assemble `build_balancer_stable` params for a Balancer V2 stable pool (the
/// Python builder's Rust twin): reads the `poolId`, Vault
/// `getPoolTokens`, `getSwapFeePercentage`, `getAmplificationParameter`; detects
/// the BPT index (token whose address matches the pool — `None` for
/// `MetaStablePools`); reads `getRateProviders` + per-provider `getRate()`
/// (empty when the pool doesn't expose them); computes rate-multiplied scaling
/// factors; and resolves the `invariant_version` from the pool's shape (BPT
/// among the Vault tokens → composable → V1, else V2; see
/// [`derive_invariant_version`]) with an optional override that always wins.
/// Returns a [`RegisterBalancerStablePoolParams`] for
/// `BotState::register_balancer_stable_pool`.
///
/// Mirrors `balancer_builder.py::_build_stable` step-for-step.
///
/// # Errors
///
/// Returns [`PoolBuilderError::Rpc`] on an RPC/decode failure,
/// [`PoolBuilderError::Spec`] with [`SpecRefusal::BalancerBrokenPool`] for a
/// pool whose own `getSwapEnabled()` reports swaps disabled, or
/// [`SpecRefusal::BalancerRateProviderUnreadable`] for a pool whose rate
/// provider reverts, or [`PoolBuilderError::Decoding`] for a token reporting
/// more than 18 decimals.
pub async fn build_balancer_stable(
    vault: Address,
    address: Address,
    io: &ConstructionIo,
    block: Option<u64>,
    invariant_version_override: Option<u8>,
) -> Result<RegisterBalancerStablePoolParams, PoolBuilderError> {
    let block = crate::bot_core::refresh::resolve_block(io, block).await?;
    if !balancer_swap_enabled(io, address, Some(block)).await? {
        return Err(PoolBuilderError::Spec(SpecRefusal::BalancerBrokenPool));
    }

    let pool_id = BalancerPoolId::read(io, address, Some(block)).await?;
    let vault_tokens = io
        .read(
            vault,
            IBalancerVault::getPoolTokensCall {
                poolId: pool_id.0.into(),
            },
            Some(block),
        )
        .await?;
    let (tokens, balances) = (vault_tokens.tokens, vault_tokens.balances);
    let fee = io
        .read(
            address,
            IBalancerPool::getSwapFeePercentageCall {},
            Some(block),
        )
        .await?;
    let amp = io
        .read(
            address,
            IBalancerPool::getAmplificationParameterCall {},
            Some(block),
        )
        .await?
        .value;

    let bpt_idx = tokens.iter().position(|t| *t == address);
    // fact-fallback: an absent override derives the version from the pool's own token set
    let invariant_version =
        invariant_version_override.unwrap_or(derive_invariant_version(bpt_idx.is_some()));
    let mut base_sf = Vec::with_capacity(tokens.len());
    for token in &tokens {
        base_sf.push(balancer_scaling_factor(io, *token, Some(block)).await?);
    }

    // A non-composable pool (WeightedPool2Tokens / MetaStablePools) answers
    // `getRateProviders` with a revert and is a static-rate pool; a COMPOSABLE
    // stable pool (its own BPT is in the vault token list) that reverts, or any
    // pool whose answer fails to decode, has an unreadable rate-provider set and
    // must refuse rather than silently price with `base_sf`.
    let providers = match io
        .read(address, IBalancerPool::getRateProvidersCall {}, Some(block))
        .await
    {
        Ok(p) => p,
        Err(ProviderError::ExecutionReverted { .. }) if bpt_idx.is_none() => Vec::new(),
        Err(ProviderError::ExecutionReverted { .. } | ProviderError::DecodingError { .. }) => {
            return Err(PoolBuilderError::Spec(
                SpecRefusal::BalancerRateProviderUnreadable,
            ));
        }
        Err(e) => return Err(PoolBuilderError::Rpc(e)),
    };

    let one = U256::from(1_000_000_000_000_000_000u128); // 1e18
    let scaling_factors = if providers.is_empty() {
        base_sf
    } else {
        let mut scaled = Vec::with_capacity(tokens.len());
        for (bsf, provider) in base_sf.iter().zip(&providers) {
            let rate = if *provider == Address::ZERO {
                // Zero-address sentinel → rate of `ONE`.
                one
            } else {
                // A provider that reverts (a nested pool killed or in recovery
                // mode) or answers data that does not decode leaves the pool
                // unable to price its own tokens: a pool fact, not a transport
                // fault, so it refuses by name instead of surfacing as an RPC
                // error.
                match io
                    .read(*provider, IBalancerPool::getRateCall {}, Some(block))
                    .await
                {
                    Ok(rate) => rate,
                    Err(
                        degenbot_core::errors::ProviderError::ExecutionReverted { .. }
                        | degenbot_core::errors::ProviderError::DecodingError { .. },
                    ) => {
                        return Err(PoolBuilderError::Spec(
                            SpecRefusal::BalancerRateProviderUnreadable,
                        ));
                    }
                    Err(e) => return Err(PoolBuilderError::Rpc(e)),
                }
            };
            scaled.push(bsf.saturating_mul(rate) / one);
        }
        scaled
    };

    Ok(RegisterBalancerStablePoolParams {
        address,
        vault,
        pool_id: pool_id.0,
        tokens,
        amp: amp.to::<u128>(),
        scaling_factors,
        swap_fee: fee.to::<u128>(),
        bpt_idx,
        invariant_version,
        balances,
        update_block: update_block_stamp(block),
        rate_provider: None,
    })
}

/// Assemble a V3 pool's tick map with **DB-first** coverage.
///
/// The Db arm routes through the shared
/// [`resolve_tick_map_arm`](degenbot_substrate::tick_assembly::resolve_tick_map_arm)
/// (so the `Tracked`/`Sparse` precedence, the Tracked intake reconciliation,
/// and the Db-empty semantics are identical to
/// `tick_assembly::assemble_v3_tick_map`), then runs the async-native Chain
/// transport only on a Db miss. This module's `bootstrap_tick_map` is the
/// builder's own Chain adapter: it drives the shared transport-generic loop
/// directly rather than parking a runtime worker on the synchronous
/// [`TickWordSource`] trait object. Both arms mint through the shared
/// [`chain_arm`](degenbot_substrate::tick_assembly::chain_arm) /
/// `resolve_tick_map_arm` seed vocabulary.
///
/// # Errors
///
/// Returns [`PoolBuilderError::Db`] on a DB read failure,
/// [`PoolBuilderError::TickAssembly`] on a chain/snapshot disagreement, or
/// [`PoolBuilderError::Rpc`] on a Chain-arm failure.
async fn assemble_db_or_chain_v3(
    db: Option<&dyn TickMapDb>,
    io: &ConstructionIo,
    address: Address,
    tick: i32,
    tick_spacing: i32,
    block: u64,
) -> Result<TickMapSeed, PoolBuilderError> {
    let db_arm = resolve_tick_map_arm::<PoolBuilderError, _>(
        &format!("{address}"),
        TickMapPoolIdentity::V3(address),
        tick_spacing,
        block,
        || match db {
            Some(db) => db
                .fetch_liquidity_map(address)
                .map_err(PoolBuilderError::Db),
            None => Ok(None),
        },
    )?;
    if let Some(seed) = db_arm {
        reconcile_db_seed(io, BitmapTarget::V3(address), tick_spacing, block, &seed).await?;
        return Ok(seed);
    }
    // DB miss -> Chain arm (Sparse).
    let key = TickWordKey::V3 {
        address,
        tick_spacing,
    };
    let (ticks, _bitmap) = bootstrap_tick_map(io, &key, tick, block)
        .await
        .map_err(PoolBuilderError::Rpc)?;
    Ok(chain_arm(Some(ticks)).into_seed(block, TickMapPoolIdentity::V3(address)))
}

/// V4 twin of [`assemble_db_or_chain_v3`]: the shared Db arm over
/// `TickMapDb.fetch_liquidity_map_v4`, then the async V4 Chain transport on a
/// miss. Same semantics — see [`assemble_db_or_chain_v3`].
#[expect(clippy::too_many_arguments)]
async fn assemble_db_or_chain_v4(
    db: Option<&dyn TickMapDb>,
    io: &ConstructionIo,
    pool_manager: Address,
    state_view: Address,
    pool_id: [u8; 32],
    tick: i32,
    tick_spacing: i32,
    block: u64,
) -> Result<TickMapSeed, PoolBuilderError> {
    let db_arm = resolve_tick_map_arm::<PoolBuilderError, _>(
        &alloy::hex::encode_prefixed(pool_id),
        TickMapPoolIdentity::V4 {
            manager: pool_manager,
            pool_id: B256::from(pool_id),
        },
        tick_spacing,
        block,
        || match db {
            Some(db) => db
                .fetch_liquidity_map_v4(pool_manager, B256::from(pool_id))
                .map_err(PoolBuilderError::Db),
            None => Ok(None),
        },
    )?;
    if let Some(seed) = db_arm {
        reconcile_db_seed(
            io,
            BitmapTarget::V4 {
                state_view,
                pool_id,
            },
            tick_spacing,
            block,
            &seed,
        )
        .await?;
        return Ok(seed);
    }
    // DB miss -> Chain arm (Sparse).
    let key = TickWordKey::V4 {
        state_view,
        pool_id,
        tick_spacing,
    };
    let (ticks, _bitmap) = bootstrap_tick_map(io, &key, tick, block)
        .await
        .map_err(PoolBuilderError::Rpc)?;
    Ok(chain_arm(Some(ticks)).into_seed(
        block,
        TickMapPoolIdentity::V4 {
            manager: pool_manager,
            pool_id: B256::from(pool_id),
        },
    ))
}

/// The contract target a Db-seed reconciliation reads its tick words from:
/// V3's pool contract `tickBitmap`, or V4's `StateView` `getTickBitmap` for
/// one pool id.
enum BitmapTarget {
    V3(Address),
    V4 {
        state_view: Address,
        pool_id: [u8; 32],
    },
}

/// The paced construction read as a [`TickWordReconcileSource`]: one word's
/// chain bitmap through [`PacedRead`], with the caller's error vocabulary.
struct PacedBitmapSource<'a> {
    io: &'a ConstructionIo,
    target: BitmapTarget,
    block: u64,
}

#[async_trait::async_trait]
impl TickWordReconcileSource for PacedBitmapSource<'_> {
    type Error = PoolBuilderError;

    async fn fetch_word_bitmap(&self, word: i64) -> Result<U256, Self::Error> {
        let word_position = tick_word_i16(word)?;
        let bitmap = match self.target {
            BitmapTarget::V3(address) => {
                PacedRead::new(self.io)
                    .read(
                        address,
                        IUniswapV3Pool::tickBitmapCall {
                            wordPosition: word_position,
                        },
                        Some(self.block),
                    )
                    .await?
            }
            BitmapTarget::V4 {
                state_view,
                pool_id,
            } => {
                PacedRead::new(self.io)
                    .read(
                        state_view,
                        IUniswapV4StateView::getTickBitmapCall {
                            poolId: pool_id.into(),
                            wordPosition: word_position,
                        },
                        Some(self.block),
                    )
                    .await?
            }
        };
        Ok(bitmap)
    }
}

/// Reconcile a V3/V4 Db (`Tracked`) seed against the chain word bitmaps read
/// through [`ConstructionIo`] at `block`. The guard, row-word discovery, and
/// verification contract live once in
/// [`reconcile_tracked_seed_from_source`]; this adapter only supplies the
/// paced contract read for the target family.
///
/// # Errors
///
/// [`PoolBuilderError::TickAssembly`] on a row/word disagreement, or
/// [`PoolBuilderError::Rpc`] when a word read fails.
async fn reconcile_db_seed(
    io: &ConstructionIo,
    target: BitmapTarget,
    tick_spacing: i32,
    block: u64,
    seed: &TickMapSeed,
) -> Result<(), PoolBuilderError> {
    let source = PacedBitmapSource { io, target, block };
    reconcile_tracked_seed_from_source(seed, tick_spacing, &source).await
}

/// Narrow a word position to the `int16` the bitmap ABIs take. Valid V3/V4
/// words fit; the failure arm is defensive.
fn tick_word_i16(word: i64) -> Result<i16, PoolBuilderError> {
    i16::try_from(word).map_err(|_| {
        PoolBuilderError::TickAssembly(TickMapAssemblyError::InconsistentTickMap {
            word,
            bit: 0,
            tick: i32::MIN,
            bitmap_bit: true,
            row_gross_positive: false,
        })
    })
}

/// Chain-arm single-word tick bootstrap over [`ConstructionIo`] — the Chain arm
/// of `assemble_{v3,v4}_tick_map`, addressed by the pool identity's
/// [`TickWordKey`] so the V3 (`tickBitmap`/`ticks`) and V4
/// (`getTickBitmap`/`getTickLiquidity`) arms share one bootstrap.
///
/// Coverage is always [`PoolTickCoverage::Sparse`] (only the single current
/// word is seeded), so the pool is **live immediately** (decision D4) and the
/// live-pump miss-detection backfills neighbour words during swap simulation.
/// A DECODED zero bitmap is a genuinely empty current word. A bitmap read that
/// fails — malformed return data included — refuses the bootstrap with the
/// provider's error, so a pool can never register `Sparse` over tick state its
/// provider did not serve.
pub(crate) async fn bootstrap_tick_map(
    io: &ConstructionIo,
    key: &TickWordKey,
    tick: i32,
    block: u64,
) -> Result<(HashMap<i32, TickInfo>, U256), ProviderError> {
    let (word, _) =
        degenbot_math::concentrated_liquidity::liquidity_mapping::get_tick_word_and_bit_position(
            tick,
            key.tick_spacing(),
        );
    #[expect(clippy::expect_used)] // invariant-guarded (documented)
    let word_i16 = i16::try_from(word).expect("a concentrated-liquidity tick word fits in int16");
    // Registration and the live-miss backfill share one refusal contract: an
    // unreadable word is a fetch failure, and only a DECODED zero bitmap is an
    // empty word. Treating a decode failure as empty would register a Sparse
    // pool whose current word the provider never actually served.
    match fetch_tick_word_via(io, key, word_i16, block).await? {
        Some(fetched) => {
            let bitmap =
                fetched
                    .bitmap_provenance()
                    .ok_or_else(|| ProviderError::DecodingError {
                        message: "fetched tick word lacks bitmap provenance".into(),
                    })?;
            Ok((fetched.ticks, bitmap))
        }
        None => Ok((HashMap::new(), U256::ZERO)),
    }
}

/// The `get_dy` probe's minimum amount, in coin-0 wei.
///
/// One whole coin 0 (`10**decimals`) is the semantic probe amount, but a
/// zero-decimal coin makes that a single wei, where the pools' own rounded
/// `get_dy` arithmetic can underflow on a working pool (measured: a live pool
/// reverts at one wei and answers from a thousand).
const QUOTE_PROBE_MINIMUM: u64 = 1_000;

/// Whether a funded Curve deployment answers a swap quote at all.
///
/// A pool that holds balances yet answers no `get_dy` under either ABI vintage
/// has no swap path — a wedged invariant cache, a decommissioned deployment —
/// so every simulated swap against it would revert; the build refuses it with
/// [`SpecRefusal::CurveBrokenPool`]. Both prototypes are tried because a pool's
/// execute-side vintage is independent of its coin getter's: mainnet pools that
/// answer `coins(uint256)` quote through `get_dy(int128,int128,uint256)`.
///
/// The caller derives the probe amount as one whole coin 0 from its decimals;
/// [`QUOTE_PROBE_MINIMUM`] floors it, so a zero-decimal coin is still judged by
/// the pool's swap path rather than by rounding.
///
/// # Errors
///
/// Returns [`PoolBuilderError::Rpc`] for a transport fault, which is not a fact
/// about the pool.
async fn curve_quotes(
    io: &ConstructionIo,
    address: Address,
    amount: U256,
    block: Option<u64>,
) -> Result<bool, PoolBuilderError> {
    let amount = amount.max(U256::from(QUOTE_PROBE_MINIMUM));

    match io
        .read(
            address,
            ICurvePoolInt128::get_dyCall {
                i: 0i128,
                j: 1i128,
                dx: amount,
            },
            block,
        )
        .await
    {
        Ok(_) => return Ok(true),
        Err(ProviderError::ExecutionReverted { .. } | ProviderError::DecodingError { .. }) => {}
        Err(error) => return Err(PoolBuilderError::Rpc(error)),
    }

    match io
        .read(
            address,
            ICurvePool::get_dyCall {
                i: U256::ZERO,
                j: U256::from(1u64),
                dx: amount,
            },
            block,
        )
        .await
    {
        Ok(_) => Ok(true),
        Err(ProviderError::ExecutionReverted { .. } | ProviderError::DecodingError { .. }) => {
            Ok(false)
        }
        Err(error) => Err(PoolBuilderError::Rpc(error)),
    }
}

/// Whether a Balancer V2 pool's own `getSwapEnabled()` flag reports swaps on.
///
/// A decoded `false` is the pool's verdict that swaps are disabled at the
/// contract (`BAL#327`): it would register and then revert on every swap
/// simulation, so both arms refuse it with [`SpecRefusal::BalancerBrokenPool`]
/// before assembling params — a capability the chain reports, never a
/// remembered address.
///
/// The flag is probed, not required: vintages older than `ComposableStablePool`
/// (`WeightedPool2Tokens`, `MetaStablePool`) do not expose the getter at all, so
/// a revert or an undecodable answer says nothing about swaps and the pool keeps
/// its `true` verdict.
///
/// # Errors
///
/// Returns [`PoolBuilderError::Rpc`] for a transport fault, which is not a fact
/// about the pool.
async fn balancer_swap_enabled(
    io: &ConstructionIo,
    address: Address,
    block: Option<u64>,
) -> Result<bool, PoolBuilderError> {
    match io
        .read(address, IBalancerPool::getSwapEnabledCall {}, block)
        .await
    {
        Ok(enabled) => Ok(enabled),
        Err(ProviderError::ExecutionReverted { .. } | ProviderError::DecodingError { .. }) => {
            Ok(true)
        }
        Err(error) => Err(PoolBuilderError::Rpc(error)),
    }
}

/// A revert on a REQUIRED read is the contract's own verdict that it does
/// not implement the call (a decommissioned V1 pool whose `A()`/`fee()`
/// reverts, a coin whose `decimals()` reverts) — a broken pool, refused with
/// the `Spec` taxonomy rather than masked as a transport `Rpc`.
fn required_read(err: ProviderError) -> PoolBuilderError {
    match err {
        ProviderError::ExecutionReverted { .. } => {
            PoolBuilderError::Spec(SpecRefusal::CurveRequiredReadReverted)
        }
        other => PoolBuilderError::Rpc(other),
    }
}

/// Assemble `build_curve_pool` params for a Curve `StableSwap` pool (the task
/// assembly twin of `CurvePoolBuilder.build`):
/// discovers coins/balances, fetches `A`/`fee`/`admin_fee`, detects A-ramping,
/// lending, crypto, `lp_token` + metapool (base pool + underlying coins),
/// resolves the strategy discriminants, computes rate/precision multipliers,
/// and constructs the [`RpcCurveDataProvider`] — producing a
/// [`RegisterCurvePoolParams`] ready for `BotState::register_curve_pool` with
/// no Python round-trip.
///
/// ERC-20 / LP-token companion objects are built Python-side off the handle by
/// the driver (as with `build_v2`/`build_balancer_*`).
///
/// # Errors
///
/// Returns [`PoolBuilderError::Rpc`] on an RPC/decode failure, or
/// [`PoolBuilderError::Spec`] naming why the pool is unbuildable: a zero `A()`
/// or a funded pool that answers no swap quote
/// ([`SpecRefusal::CurveBrokenPool`]), fewer than 2 coins
/// ([`SpecRefusal::CurveTooFewCoins`]), a `coins()`/`balances()` length
/// disagreement ([`SpecRefusal::CurveCoinsBalancesMismatch`]), a required getter
/// revert ([`SpecRefusal::CurveRequiredReadReverted`]), or a coin that cannot
/// serve an ERC-20 read ([`SpecRefusal::NoCodeCoin`] /
/// [`SpecRefusal::CurveCoinDecimalsReverted`]).
#[expect(clippy::too_many_lines)]
pub async fn build_curve_pool(
    chain_id: u64,
    address: Address,
    registry_addresses: &[Address],
    io: &ConstructionIo,
    block: Option<u64>,
) -> Result<RegisterCurvePoolParams, PoolBuilderError> {
    // Resolve ONCE: every read below and the registration stamp name the same
    // block, and a caller who resolved none reads at the head it is stamped
    // with — never the `0` every reader treats as never-advanced.
    let block = crate::bot_core::refresh::resolve_block(io, block).await?;
    let coins = curve_choreography::discover_curve_coins(io, address, Some(block)).await;
    if coins.truncated {
        return Err(PoolBuilderError::Decoding {
            message: format!(
                "Curve pool {address} coin enumeration was truncated by an unreadable answer"
            ),
        });
    }
    let params = curve_choreography::fetch_curve_pool_params(io, address, Some(block))
        .await
        .map_err(required_read)?;

    // A zero `A()` is the pool's own answer that its amplified invariant cannot
    // price anything: a dead deployment, refused by a read every pool must
    // serve, never by a remembered address.
    if params.a_coefficient == 0 {
        return Err(PoolBuilderError::Spec(SpecRefusal::CurveBrokenPool));
    }
    let ramping = curve_choreography::detect_curve_a_ramping(io, address, Some(block)).await;
    let crypto = curve_choreography::detect_curve_crypto_params(io, address, Some(block)).await;
    let lp_token =
        curve_choreography::find_curve_lp_token(io, address, registry_addresses, Some(block)).await;
    let metapool = curve_choreography::detect_curve_metapool(
        io,
        address,
        &coins.token_addresses,
        registry_addresses,
        Some(block),
    )
    .await;

    // Minimum-tokens guard (mirrors `BrokenPool`).
    if coins.token_addresses.len() < 2 {
        return Err(PoolBuilderError::Spec(SpecRefusal::CurveTooFewCoins));
    }

    // A pool that answers `coins(i)` but reverts on `balances(i)` leaves the
    // vectors mismatched, and `register_curve_pool` asserts N-consistency —
    // refuse with the same taxonomy rather than assembling params that panic
    // downstream.
    if coins.balances.len() != coins.token_addresses.len() {
        return Err(PoolBuilderError::Spec(
            SpecRefusal::CurveCoinsBalancesMismatch,
        ));
    }

    // Per-coin ERC20 decimals — needed for the rate/precision multipliers and
    // the lending detection (the driver owns the companions, so we fetch here).
    // A discovered coin with no runtime code (an old vyper pool's ETH
    // sentinel, or a junk `coins()` return) will never answer an ERC20 read —
    // refuse with the same `Spec` taxonomy instead of dying on the decode.
    let mut token_decimals = Vec::with_capacity(coins.token_addresses.len());
    for token in &coins.token_addresses {
        // The all-Es coin is the Curve protocol's own spelling of the native
        // asset (ADR-097 D3): translated here — no ERC-20 read, the intrinsic
        // chain-facts decimals — while every other codeless coin stays the
        // `NoCodeCoin` refusal below. Zero is the coin-enumeration terminator
        // and never arrives here.
        if *token == NATIVE_SENTINEL_ALL_ES {
            let facts = degenbot_core::chain_facts::native_facts(chain_id).map_err(|refusal| {
                PoolBuilderError::Decoding {
                    message: refusal.to_string(),
                }
            })?;
            token_decimals.push(facts.decimals);
            continue;
        }
        match fetch_erc20_decimals(io, *token, Some(block)).await {
            Ok(decimals) => token_decimals.push(decimals),
            Err(PoolBuilderError::Rpc(ProviderError::ExecutionReverted { .. })) => {
                return Err(PoolBuilderError::Spec(
                    SpecRefusal::CurveCoinDecimalsReverted,
                ));
            }
            Err(err) => return Err(err),
        }
    }

    // A pool that still reports balances but answers no swap quote has no swap
    // path — the wedge the archive's broken-deployment list stood for — so it is
    // refused by its own behaviour rather than remembered by address. An
    // unfunded pool has no swap to price and stays buildable: liquidity is not
    // the builder's gate. The probe asks for one whole coin 0, floored at
    // `QUOTE_PROBE_MINIMUM` inside `curve_quotes`.
    if coins.balances.iter().any(|balance| !balance.is_zero())
        && !curve_quotes(
            io,
            address,
            U256::from(10u64).pow(U256::from(token_decimals[0])),
            Some(block),
        )
        .await?
    {
        return Err(PoolBuilderError::Spec(SpecRefusal::CurveBrokenPool));
    }

    let lending = curve_choreography::detect_curve_lending_tokens(
        io,
        &coins.token_addresses,
        &token_decimals,
        Some(block),
    )
    .await;

    let strategies = resolve_curve_strategy_discriminants(address);

    // A block whose timestamp no read answers stays ABSENT: the `unwrap_or(0)`
    // that stood here minted the unix epoch, a real timestamp the A-ramp
    // interpolation then computed a ramp position from. `None` reaches the swap
    // math as "no ramp start" and resolves the pool's fixed A.
    let create_timestamp = io.get_block_timestamp(block).await?;

    let one_e18 = U256::from(10u64).pow(U256::from(18u64));
    // Rust-owned derivation : the single source of truth shared
    // with the `degenbot._ffi.curve_math` surface. Lending overrides →
    // `pm * 10**PRECISION_DECIMALS`; else from token decimals.
    let (rate_multipliers, precision_multipliers) =
        degenbot_math::curve::derive_rate_and_precision_multipliers(
            &token_decimals,
            lending.precision_multipliers.as_deref(),
            degenbot_math::curve::PRECISION_DECIMALS,
        );

    // The provider's own rate/precision config (from the lending overrides, or
    // `[1]*n` / `[1e18]*n` defaults) — consumed by the oracle/yToken/cToken
    // styles.
    let default_pms = vec![U256::from(1u64); coins.token_addresses.len()];
    let provider_pms = lending
        .precision_multipliers
        .clone()
        // fact-fallback: an absent lending config is the documented all-ones precision table
        .unwrap_or_else(|| default_pms.clone());
    let provider_rate_multipliers: Vec<U256> =
        provider_pms.iter().map(|pm| *pm * one_e18).collect();
    let provider = RpcCurveDataProvider::new(
        io.rpc.clone(),
        address,
        metapool.base_pool_address,
        coins.token_addresses.len(),
        strategies.lending_rate_style as u8,
        coins.token_addresses.clone(),
        lending.use_lending.clone(),
        provider_pms,
        provider_rate_multipliers,
    );

    Ok(RegisterCurvePoolParams {
        address,
        tokens: coins.token_addresses.clone(),
        a_coefficient: params.a_coefficient,
        a_precision: 100,
        fee: params.fee,
        admin_fee: params.admin_fee,
        rate_multipliers,
        balances: coins.balances,
        update_block: update_block_stamp(block),
        // The address resolution already answered typed axes, and the params
        // carry those same types: no byte round trip between the resolver and
        // the identity.
        swap_style: strategies.swap_style,
        lending_rate_style: strategies.lending_rate_style,
        d_variant: strategies.d_variant,
        y_variant: strategies.y_variant,
        yd_variant: strategies.yd_variant,
        base_pool: metapool.base_pool_address,
        initial_a_coefficient: ramping.initial_a,
        future_a_coefficient: ramping.future_a,
        initial_a_coefficient_time: ramping.initial_a_time,
        future_a_coefficient_time: ramping.future_a_time,
        create_timestamp,
        fee_gamma: crypto.fee_gamma,
        mid_fee: crypto.mid_fee,
        offpeg_fee_multiplier: crypto.offpeg_fee_multiplier,
        out_fee: crypto.out_fee,
        gamma: crypto.gamma,
        lp_token,
        use_lending: lending.use_lending,
        precision_multipliers,
        tokens_underlying: metapool.tokens_underlying,
        metapool_rate_style: strategies.metapool_rate_style,
        metapool_underlying_style: strategies.metapool_underlying_style,
        data_provider: Some(Arc::new(provider) as Arc<dyn CurveDataProvider>),
    })
}

/// Fetch a Curve pool coin's ERC20 `decimals()` as a `u8`.
///
/// # Errors
///
/// Returns [`PoolBuilderError::Rpc`] on an RPC/decode failure.
async fn fetch_erc20_decimals(
    read: &impl ContractRead,
    token: Address,
    block: Option<u64>,
) -> Result<u8, PoolBuilderError> {
    let calldata = Bytes::from(abi::selector(b"decimals()").to_vec());
    let bytes = read.call(token, calldata, block).await?;
    // An empty return is a coin that cannot serve an ERC20 read at all (an
    // old vyper pool's ETH sentinel has no code; a junk `coins()` return is
    // the same shape): the pool is refused, not decoded.
    if bytes.is_empty() {
        return Err(PoolBuilderError::Spec(SpecRefusal::NoCodeCoin));
    }
    if bytes.len() < 32 {
        return Err(PoolBuilderError::Rpc(ProviderError::DecodingError {
            message: format!(
                "decimals() returned {} bytes, shorter than one word",
                bytes.len()
            ),
        }));
    }
    Ok(U256::from_be_slice(&bytes[..32]).to::<u8>())
}

/// Assemble `build_v3` params for a concentrated-liquidity (V3-style) pool.
///
/// Reads immutable data (`factory()`/`token0()`/`token1()`/`fee()`/
/// `tickSpacing()`), `slot0()` + `liquidity()`, seeds a Sparse tick map via the
/// Chain-arm bootstrap, verifies the CREATE2 address, and resolves deployment
/// deployer/`init_hash` through the deployment table's admission policy —
/// producing a [`RegisterV3PoolParams`] ready for
/// `BotState::register_v3_pool` with no Python round-trip.
///
/// # Errors
///
/// Returns [`PoolBuilderError::Identity`] on a CREATE2 mismatch (when the
/// factory ships in the JSON), [`PoolBuilderError::UnverifiedInitHash`] when the
/// `(chain, factory)` has no measured init hash on a real other network, or an
/// RPC/decode error.
pub async fn build_v3(
    chain_id: u64,
    address: Address,
    db: Option<&dyn TickMapDb>,
    io: &ConstructionIo,
    block: Option<u64>,
) -> Result<RegisterV3PoolParams, PoolBuilderError> {
    build_v3_with_factory(chain_id, address, None, db, io, block)
        .await
        .map(|built| built.params)
}

/// [`build_v3`] over a RESOLVED factory — the construction route's arm: the
/// identity module's one `factory()` read is consumed here instead of re-read
/// (`resolved_factory = None` reads it).
pub(crate) async fn build_v3_with_factory(
    chain_id: u64,
    address: Address,
    resolved_factory: Option<Address>,
    db: Option<&dyn TickMapDb>,
    io: &ConstructionIo,
    block: Option<u64>,
) -> Result<Built<RegisterV3PoolParams>, PoolBuilderError> {
    // Resolve ONCE, and read at the resolved block: the price clock this build
    // stamps is the block its slot0/liquidity reads actually used, never the
    // `0` every reader treats as never-advanced.
    let block = crate::bot_core::refresh::resolve_block(io, block).await?;
    let imm = fetch_v3_immutable_data(io, &address, resolved_factory, Some(block)).await?;
    let slot0 = Slot0Prefix::read(io, address, Some(block)).await?;
    let liquidity = io
        .read(address, IUniswapV3Pool::liquidityCall {}, Some(block))
        .await?;
    let (sqrt_price_x96, tick_i, liquidity) =
        (slot0.sqrt_price_x96, slot0.tick, U256::from(liquidity));
    let tick = narrow_slot0_tick(tick_i).map_err(|err| PoolBuilderError::Decoding {
        message: format!("{address} {err}"),
    })?;
    let update_block = update_block_stamp(block);

    let seed =
        assemble_db_or_chain_v3(db, io, address, tick, imm.tick_spacing, update_block).await?;
    let coverage = seed.coverage;
    let tick_data = seed.ticks;
    // Two-stamp rule (regression 8c50e0cd): the PRICE clock
    // (`update_block`) stays at the fresh caller-supplied head read, but the
    // LIQUIDITY clock (`tick_data_block`) of a DB-seeded (`Tracked`) pool must
    // be the block its DB liquidity map is EXACT at (`liquidity_update_block`),
    // not the head — otherwise the seed/post-drain verify compares stale seed
    // data against on-chain at head and false-positives on every tick that
    // moved in the `(liquidity_update_block, head]` window. Sparse (Chain-
    // seeded) pools keep the head clock. Falls back to `update_block` when the
    // DB block is unavailable/zero.
    let tick_data_block = if coverage == PoolTickCoverage::Tracked {
        db.and_then(|d| d.fetch_liquidity_update_block(address).ok().flatten())
            .and_then(|b| u64::try_from(b).ok())
            .filter(|b| *b > 0)
            // fact-fallback: an absent DB liquidity clock falls back to the fresh head block, not a fake one
            .unwrap_or(update_block)
    } else {
        update_block
    };

    let standing = parity::verify_v3_or_clone_create2(
        chain_id,
        imm.factory,
        address,
        imm.token0,
        imm.token1,
        imm.fee,
        imm.tick_spacing,
    )
    .map_err(|divergence| PoolBuilderError::Identity(Box::new(divergence)))?;

    let deployer = deployments::resolve_deployer(chain_id, imm.factory);
    let init_hash: B256 = deployments::admit_init_hash(
        chain_id,
        imm.factory,
        deployments::resolve_v3_init_hash(chain_id, imm.factory),
    )?
    .hash();
    // Family-aware slot layout: the Pancake V3 fork's
    // divergent storage layout (liquidity@5, ticks@6) — resolved from the
    // deployment table; the FFI layer can override for non-JSON pools.
    let slot_layout = if deployments::is_pancakeswap_v3_factory(chain_id, imm.factory) {
        ConcentratedLiquiditySlotLayout::PancakeV3
    } else {
        ConcentratedLiquiditySlotLayout::UniswapV3
    };

    Ok(Built {
        params: RegisterV3PoolParams {
            address,
            token0: imm.token0,
            token1: imm.token1,
            fee: imm.fee,
            tick_spacing: imm.tick_spacing,
            factory: imm.factory,
            sqrt_price_x96,
            liquidity: liquidity.to::<u128>(),
            tick,
            tick_data,
            update_block,
            tick_data_block: Some(tick_data_block),
            coverage,
            fetcher: None,
            deployer,
            init_hash,
            slot_layout,
            known_bitmap_words: Vec::new(),
        },
        standing,
    })
}

/// Caller-supplied V4 pool identity (mirrors the `register_v4_pool` argument
/// set — the core never reads these on-chain; hook flags are carried through
/// for caveat tagging, not for rejection). Bundled so `build_v4`
/// stays under `clippy::too_many_arguments`
/// (same convention as `RegisterV4PoolParams`).
#[derive(Debug, Clone, Copy)]
pub struct V4PoolBuildIdentity {
    /// The V4 `PoolManager` contract (DB key for the chain-arm tick-map read).
    pub pool_manager: Address,
    /// The `StateView` contract that exposes `getSlot0(bytes32)` /
    /// `getLiquidity(bytes32)` / `getTickBitmap` / `getTickLiquidity` for
    /// `pool_manager`'s pools (the live-scalar read target — distinct from
    /// `pool_manager`; `PoolManager` itself does NOT expose the state-view
    /// getters).
    pub state_view: Address,
    /// The pool's 32-byte key hash.
    pub pool_id: [u8; 32],
    /// `pool_key.currency0`.
    pub currency0: Address,
    /// `pool_key.currency1`.
    pub currency1: Address,
    /// `pool_key.fee` (`0x0080_0000` = dynamic-fee flag, rejected at admission).
    pub fee: u32,
    /// `pool_key.tick_spacing`.
    pub tick_spacing: i32,
    /// `pool_key.hooks` — the REAL hook contract address. Carried in full (not
    /// reduced to its 16-bit flag mask) so the registered identity round-trips
    /// `pool_id = keccak(abi.encode(pool_key))` and the ADR-037 hook guards
    /// (`has_amount_modifying_hook`) read the true permissions. The flag mask
    /// is derived on demand via [`derive_hook_flags`].
    pub hook_address: Address,
}

/// The complete result of a V4 pool build: the registration params plus the
/// LP-fee pip decoded from the same head-stamped slot0 read.
///
/// ``lp_fee`` is exposed here (rather than bloat
/// [`RegisterV4PoolParams`] with a field the engine/solver does not consume)
/// so the Python companion can set its ``lp_fee`` override from the builder's
/// own slot0 read instead of issuing a second, redundant ``fetch_v4_slot0_liquidity``
/// round-trip. ``protocol_fee`` already rides inside
/// [`RegisterV4PoolParams::protocol_fee`] (the raw 24-bit word; the companion
/// splits it into zero-for-one / one-for-zero). Same head stamp, no second read.
#[derive(Debug)]
pub struct V4BuildResult {
    /// Registration params (incl. ``protocol_fee``) fed to the shared `BotState`.
    pub params: RegisterV4PoolParams,
    /// The LP-fee pip (``lp_fee``/1e6) decoded from the head-stamped slot0 word.
    pub lp_fee: u32,
}

/// Assemble `build_v4` params for a V4 pool identified by
/// [`V4PoolBuildIdentity`].
///
/// V4 pool identity is **caller-supplied** — the core never reads
/// `getToken0`/`getHooks`/`getHookFlags` on-chain (mirroring the existing
/// `register_v4_pool`, which takes `currency0`/`currency1`/`fee`/`tick_spacing`/
/// `hooks` as arguments; the permission mask is derived from the hook
/// address). This reads only the live scalars (`getSlot0` +
/// `getLiquidity` on the `pool_manager`) and seeds a Sparse tick map via the
/// Chain-arm bootstrap — reusing the existing StateView-backed choreography
/// with no new ABI.
///
/// # Errors
///
/// Returns a [`ProviderError`] on an RPC/decode failure.
pub async fn build_v4(
    id: V4PoolBuildIdentity,
    db: Option<&dyn TickMapDb>,
    io: &ConstructionIo,
    block: Option<u64>,
) -> Result<V4BuildResult, PoolBuilderError> {
    // Resolve ONCE and read at the resolved block (the V3 builder's twin).
    let block = crate::bot_core::refresh::resolve_block(io, block).await?;
    let slot0 = V4Slot0::read(io, id.state_view, id.pool_id, Some(block)).await?;
    let liquidity_u = io
        .read(
            id.state_view,
            IUniswapV4StateView::getLiquidityCall {
                poolId: id.pool_id.into(),
            },
            Some(block),
        )
        .await?;
    let (sqrt_price_x96, tick_i, protocol_fee_u, lp_fee_u) = (
        slot0.sqrt_price_x96,
        slot0.tick,
        slot0.protocol_fee,
        slot0.lp_fee,
    );
    let liquidity_u = U256::from(liquidity_u);
    let protocol_fee = protocol_fee_u.to::<u32>();
    let lp_fee = lp_fee_u.to::<u32>();
    let tick = narrow_slot0_tick(tick_i).map_err(|err| PoolBuilderError::Decoding {
        message: format!("{} {err}", id.state_view),
    })?;
    let update_block = update_block_stamp(block);

    let seed = assemble_db_or_chain_v4(
        db,
        io,
        id.pool_manager,
        id.state_view,
        id.pool_id,
        tick,
        id.tick_spacing,
        update_block,
    )
    .await?;
    let coverage = seed.coverage;
    let tick_data = seed.ticks;
    // Two-stamp rule (V4 twin of build_v3): a DB-seeded (`Tracked`) pool's
    // liquidity clock is its DB `liquidity_update_block`, not the head price
    // clock (regression 8c50e0cd).
    let tick_data_block = if coverage == PoolTickCoverage::Tracked {
        db.and_then(|d| {
            d.fetch_liquidity_update_block_v4(id.pool_manager, B256::from(id.pool_id))
                .ok()
                .flatten()
        })
        .and_then(|b| u64::try_from(b).ok())
        .filter(|b| *b > 0)
        // fact-fallback: an absent DB liquidity clock falls back to the fresh head block, not a fake one
        .unwrap_or(update_block)
    } else {
        update_block
    };

    Ok(V4BuildResult {
        params: RegisterV4PoolParams {
            pool_manager: id.pool_manager,
            pool_id: id.pool_id,
            pool_key: V4PoolKey {
                currency0: id.currency0,
                currency1: id.currency1,
                fee: id.fee,
                tick_spacing: id.tick_spacing,
                // The REAL hook address (pool-ID mismatch regression:
                // a zeroed hooks breaks the keccak(pool_key) round-trip the
                // Python companion asserts and disables the ADR-037
                // has_amount_modifying_hook guards (both read the identity).
                hooks: id.hook_address,
            },
            state_view: id.state_view,
            protocol_fee,
            sqrt_price_x96,
            liquidity: liquidity_u.to::<u128>(),
            tick,
            tick_data,
            update_block,
            tick_data_block: Some(tick_data_block),
            coverage,
            fetcher: None,
            known_bitmap_words: Vec::new(),
        },
        lp_fee,
    })
}

/// Caller-supplied V4 identity **overrides** (the DB-resolution fallback).
/// Every field is optional because the core prefers the DB two-step
/// (manager → V4 row → per-FK tokens); when that is incomplete these fill the
/// gaps (all required for a pool not in the database). The word "overrides"
/// distinguishes this raw caller surface from the fully-resolved
/// [`V4PoolBuildIdentity`] that [`build_v4`] consumes.
#[derive(Debug, Clone, Copy, Default)]
pub struct V4PoolBuildOverrides {
    /// `pool_key.currency0` (unused when the DB two-step resolves it).
    pub currency0: Option<Address>,
    /// `pool_key.currency1` (unused when the DB two-step resolves it).
    pub currency1: Option<Address>,
    /// `pool_key.fee` (unused when the DB two-step resolves it).
    pub fee: Option<u32>,
    /// `pool_key.tick_spacing` (unused when the DB two-step resolves it).
    pub tick_spacing: Option<i32>,
    /// The hook contract address; its low 16 bits are the permission mask (the
    /// practical value is `ZERO` for the no-hook pools the solver admits).
    pub hook_address: Option<Address>,
    /// The `StateView` contract exposing the V4 getters for `pool_manager`
    /// (unused when the DB two-step resolves it from the manager row).
    pub state_view: Option<Address>,
}

/// Resolve the V4 identity **core-side**: the DB two-step
/// (manager → V4 row → per-FK token rows) first, else the caller-supplied
/// [`V4PoolBuildOverrides`]. Returns the resolved [`V4PoolBuildIdentity`].
///
/// (The Rust `build_v4` reads `liquidity_update_block` itself via
/// `TickMapDb::fetch_liquidity_update_block_v4` to stamp the liquidity
/// clock; the driver no longer needs it.)
///
/// DB errors and partial rows are treated as "no DB identity" (matching the
/// retired Python driver's `contextlib.suppress(Exception)`), falling through
/// to the overrides path. A [`PoolBuilderError::MissingIdentity`] is returned
/// when neither the DB two-step nor the overrides yield a complete identity.
///
/// # Errors
///
/// Returns [`PoolBuilderError::ChainIdUnrepresentable`] when `chain_id` does not
/// fit the DB seam's `i64` key (there is no manager row to ask for), and
/// [`PoolBuilderError::MissingIdentity`] when no DB identity is found and one
/// or more required overrides are absent.
///
/// # Panics
///
/// The `expect(\"checked present\")` calls on the override path are
/// unreachable-by-construction: the `missing` completeness check above returns
/// [`PoolBuilderError::MissingIdentity`] before any field is read.
#[expect(clippy::expect_used)] // all overrides verified present by the `missing` check (see # Panics)
pub async fn resolve_v4_identity(
    chain_id: u64,
    pool_manager: Address,
    pool_id: [u8; 32],
    overrides: &V4PoolBuildOverrides,
    io: &ConstructionIo,
) -> Result<V4PoolBuildIdentity, PoolBuilderError> {
    // DB two-step: manager → V4 row → per-FK token rows. A DB read ERROR is a
    // typed `PoolBuilderError::Db` (never folded into "the pool is absent" and
    // silently answered from overrides); only an actually absent row or an
    // explicitly absent database falls through to the override path. The
    // manager row is keyed by `(chain, address)`. An id the key cannot hold has
    // no row to ask for: narrowing it to a sentinel minted a REAL-LOOKING key,
    // so an unrepresentable chain read as a chain with no persisted row and
    // could select a wrong-chain manager.
    let Some(chain_key) = chain_id_as_i64(chain_id) else {
        return Err(PoolBuilderError::ChainIdUnrepresentable { chain_id });
    };
    let pool_hash_hex = format!("0x{}", alloy::hex::encode(pool_id));
    let db_identity: Option<V4PoolBuildIdentity> = if io.db_presence() == DbPresence::Absent {
        None
    } else {
        let fetched: Result<Option<V4PoolBuildIdentity>, PoolBuilderError> = (async {
            let Some(manager_row) = io.fetch_pool_manager(chain_key, pool_manager).await? else {
                return Ok(None);
            };
            let Some(v4_row) = io.fetch_v4_pool_by_pool_hash(&pool_hash_hex).await? else {
                return Ok(None);
            };
            let Some(token0) = io.fetch_token_by_id(v4_row.currency0_id).await? else {
                return Ok(None);
            };
            let Some(token1) = io.fetch_token_by_id(v4_row.currency1_id).await? else {
                return Ok(None);
            };
            let Some(state_view) = manager_row.state_view.or(overrides.state_view) else {
                return Ok(None);
            };
            let fee = u32::try_from(v4_row.fee_currency0).map_err(|error| {
                PoolBuilderError::Decoding {
                    message: format!(
                        "v4 pool fee {} does not fit u32: {error}",
                        v4_row.fee_currency0
                    ),
                }
            })?;
            let tick_spacing =
                i32::try_from(v4_row.tick_spacing).map_err(|error| PoolBuilderError::Decoding {
                    message: format!(
                        "v4 pool tick_spacing {} does not fit i32: {error}",
                        v4_row.tick_spacing
                    ),
                })?;
            Ok(Some(V4PoolBuildIdentity {
                pool_manager,
                state_view,
                pool_id,
                currency0: token0.address,
                currency1: token1.address,
                fee,
                tick_spacing,
                // The DB row carries the real hook contract address — keep it in
                // full so the registered pool key round-trips the pool_id hash
                // (pool-ID mismatch regression.
                hook_address: v4_row.hooks,
            }))
        })
        .await;
        fetched?
    };

    if let Some(identity) = db_identity {
        return Ok(identity);
    }

    // Override (kwargs) path — all required for a pool not in the database.
    let missing = [
        ("currency0", overrides.currency0.is_some()),
        ("currency1", overrides.currency1.is_some()),
        ("fee", overrides.fee.is_some()),
        ("tick_spacing", overrides.tick_spacing.is_some()),
        ("state_view", overrides.state_view.is_some()),
    ]
    .into_iter()
    .filter(|(_, present)| !present)
    .map(|(name, _)| name)
    .collect::<Vec<_>>()
    .join(", ");
    if !missing.is_empty() {
        return Err(PoolBuilderError::MissingIdentity {
            message: format!("pool not in the database; missing required overrides: {missing}"),
        });
    }

    #[expect(clippy::expect_used)] // overrides validated present above (documented)
    let (currency0, currency1) = order_currencies(
        overrides.currency0.expect("checked present"),
        overrides.currency1.expect("checked present"),
    );
    Ok(V4PoolBuildIdentity {
        pool_manager,
        state_view: overrides.state_view.expect("checked present"),
        pool_id,
        currency0,
        currency1,
        fee: overrides.fee.expect("checked present"),
        tick_spacing: overrides.tick_spacing.expect("checked present"),
        // fact-fallback: the override path's absent hook is the no-hook key; the DB path carries it
        hook_address: overrides.hook_address.unwrap_or_default(),
    })
}

/// The V4 `hook_flags` derivation lives with the permission table it decodes
/// (`degenbot_pools::derive_hook_flags`); this re-export keeps its historical
/// path for the callers that already name it here.
pub use degenbot_pools::derive_hook_flags;

/// Order two currency addresses into `(currency0, currency1)` by ascending
/// byte value (the `sorted(..., key=lambda t: t.lower())` the retired Python
/// driver applied to the caller-supplied token pair).
fn order_currencies(a: Address, b: Address) -> (Address, Address) {
    if a <= b {
        (a, b)
    } else {
        (b, a)
    }
}
