//! Pool ingress: the single home for pool-state admission into a planning
//! [`Workspace`].
//!
//! One entry, [`PoolIngress::admit`], carries every family: a [`PoolAdmission`]
//! names the pool's identity and the state its registration needs, and the
//! ingress dispatches on the family tag. A V2 request resolves its fees and
//! reserves and registers — no staging, no sample. A concentrated-liquidity
//! request stages the tick map with `Db → Chain` precedence, reads the chain
//! scalars when the request asks for them, merges a replayed overlay when it
//! carries one, samples the staged map under the caller's stance, and
//! registers. Callers never read a tick word themselves, and the
//! family × origin verb matrix does not exist.
//!
//! This facade composes the existing internals behind one `Db → Chain`
//! interface (ADR-124 records why the precedence has one home): the Db arm is
//! `TickMapDb::fetch_liquidity_map` converted by
//! [`tick_assembly::liquidity_map_to_tick_info`], the Chain arm is
//! `tick_assembly`'s sparse single-word bootstrap. Callers never read tick
//! words; the chain-truth gate is the policy-sampled on-chain verifier.
//!
//! # Layout honesty
//!
//! The ingress does NOT own the fork slot layout. [`TickMapDb::fetch_liquidity_map`]
//! returns raw tick data — `tick → liquidity_net/gross`, the ABI-decoded
//! `ticks(int24)` cells and `tickBitmap` words — not slot math, so it is
//! layout-agnostic and correct for every V3 fork. The layout that produced
//! the staged `slot0`/`liquidity` scalars (read by the caller through the
//! connector edge's [`ConcentratedLiquiditySlotLayout`]) rides into
//! [`ExplicitPoolState::V3::slot_layout`] unchanged; the ingress never drops
//! or defaults it.
//!
//! # Error posture
//!
//! Db and Chain read failures propagate loudly: a transient Db error must not
//! silently degrade to a solver-unsafe sparse state. [`IngressDecline`] carries
//! the refused arm so the per-hop JSONL trace can name the stage.

use std::sync::Arc;

use alloy::primitives::aliases::U112;
use alloy::primitives::{Address, B256, U128, U256};
use degenbot_db::snapshot::{LiquidityAtTick as DbLiquidityAtTick, LiquidityMap, TickMapDb};
use degenbot_db::LiquidityDelta;
use degenbot_math::concentrated_liquidity::liquidity_map::{
    Feeder as MapFeeder, LiquidityMap as Map,
};
use degenbot_math::concentrated_liquidity::liquidity_mapping::LiquidityAtTick as ApplyLiquidityAtTick;
pub use degenbot_pool_updater::fetch::{AlloyLiquidityLogSource, LiquidityLogSource};
use degenbot_pools::ConcentratedLiquiditySlotLayout;
use degenbot_pools::TickInfo;
use degenbot_pools::{TickWordKey, TickWordSource};
use degenbot_rpc::abi::{ContractRead, IUniswapV3Pool, Slot0Prefix};
use degenbot_rpc::liquidity_verifier::{
    bitmap_word_domain, verify_liquidity_map, LiquidityMap as RpcLiquidityMap, LiquidityMapTarget,
};
use degenbot_rpc::provider::AlloyProvider;
use degenbot_uniswap::dex_identity::DexVariant;
use hashbrown::HashMap;
use parking_lot::Mutex;

use crate::planning::{ExplicitPoolState, PlanningPoolParams, Workspace};
use crate::tick_assembly::{chain_arm, resolve_tick_map_arm, TickMapAssemblyError};

// The seed's provenance tag + value ride at the planning boundary; re-export
// here so ingress consumers reach them through the provisioning module. Db and
// Chain provenance constructors stay crate-private (minted only by this
// module); the Journal constructor is crate-private for capability tests.
pub use crate::planning::{TickMapPoolIdentity, TickMapSeed, TickMapSource};

/// The chain-sample verification policy for ingress V3 admission.
///
/// Sampling is DISTINCT from integrity: [`VerifyLevel::Off`] disables the
/// chain sample only — the unconditional Tracked self-contradiction abort and
/// the two-stamp liquidity clock still run.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum VerifyLevel {
    /// Chain-sample-verify every Tracked-map admission (new-lane development
    /// stance). A Tracked map staged without an attached verifier declines
    /// (`IngressDecline::VerifierUnconfigured`) rather than claiming a pass.
    Strict,
    /// Verify the first admission per pool per process, then memoize the
    /// result (the pump's verified-once discipline inherited by the per-frame
    /// stance). Production default. On an RPC-less ingress with no verifier
    /// attached, sampling is skipped.
    #[default]
    Bootstrap,
    /// No chain-sample verification; the operator has declared confidence.
    /// Integrity checks are unaffected.
    Off,
}

impl VerifyLevel {
    /// The stable label (`strict`/`bootstrap`/`off`).
    #[must_use]
    pub const fn label(self) -> &'static str {
        match self {
            Self::Strict => "strict",
            Self::Bootstrap => "bootstrap",
            Self::Off => "off",
        }
    }
}

/// The ingress's backfill witness sink: the strategy layer's per-hop JSONL
/// capture, behind a trait so the ingress stays free of any capture
/// implementation.
pub trait IngressWitness: Send + Sync {
    /// A Db-staged map was advanced from `from_block` to `to_block` by
    /// `events` decoded liquidity events.
    fn db_backfill(
        &self,
        identity: TickMapPoolIdentity,
        from_block: u64,
        to_block: u64,
        events: usize,
    );
}

/// A Db staging arm: the snapshot handle plus the transport that closes its
/// lag to head.
///
/// The pairing is mandatory. A Db-staged map whose ledger sits behind `head`
/// is ALWAYS advanced by the pool's decoded Mint/Burn events before
/// admission; there is no window cap and no transport-less deferral, so a Db
/// arm that cannot backfill is unrepresentable rather than a silent fall to
/// the sparse Chain arm.
pub struct DbArm {
    db: Arc<dyn TickMapDb>,
    backfill_source: Arc<dyn LiquidityLogSource>,
}

impl DbArm {
    /// Pair a Db snapshot handle with the transport that backfills its lag.
    #[must_use]
    pub fn new(db: Arc<dyn TickMapDb>, backfill_source: Arc<dyn LiquidityLogSource>) -> Self {
        Self {
            db,
            backfill_source,
        }
    }
}

/// The contract identity sampled for one complete tick map.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum TickMapSampleTarget {
    /// A V3 pool contract.
    V3(Address),
    /// A V4 pool's full-map storage owner and pool id.
    V4 { manager: Address, pool_id: B256 },
}

/// A chain-sample verifier for a staged concentrated liquidity tick map. The concrete
/// [`AlloySampleVerifier`] delegates both families to the shared full-map
/// verifier; this seam exists only for ingress policy and test doubles.
#[async_trait::async_trait]
pub trait TickMapSampleVerifier: Send + Sync {
    /// Verify one complete map against its contract target at `block`.
    ///
    /// # Errors
    ///
    /// A genuine mismatch or a transport failure, as a loud string.
    async fn verify(
        &self,
        target: TickMapSampleTarget,
        map: &RpcLiquidityMap,
        block: u64,
    ) -> Result<(), String>;
}

/// The `AlloyProvider`-backed sample verifier: delegates to the shared
/// contract-facing map verifier (`degenbot_rpc::liquidity_verifier`) so the
/// ingress and the settlement pump share one verification implementation.
pub struct AlloySampleVerifier {
    provider: Arc<AlloyProvider>,
}

impl AlloySampleVerifier {
    #[must_use]
    pub fn new(provider: Arc<AlloyProvider>) -> Self {
        Self { provider }
    }
}

#[async_trait::async_trait]
impl TickMapSampleVerifier for AlloySampleVerifier {
    async fn verify(
        &self,
        target: TickMapSampleTarget,
        map: &RpcLiquidityMap,
        block: u64,
    ) -> Result<(), String> {
        let target = match target {
            TickMapSampleTarget::V3(address) => LiquidityMapTarget::V3(address),
            TickMapSampleTarget::V4 { manager, pool_id } => LiquidityMapTarget::V4 {
                pool_manager: manager,
                pool_id,
            },
        };
        let facts = verify_liquidity_map(self.provider.as_ref(), target, map, Some(block))
            .await
            .map_err(|e| e.to_string())?;
        if facts.is_empty() {
            Ok(())
        } else {
            Err(format!(
                "liquidity map verification returned {} divergences",
                facts.len()
            ))
        }
    }
}

/// Why the ingress could not admit one pool. Stages map 1:1 onto the per-hop
/// JSONL witness labels, so a refused admission names the step that stopped it
/// rather than one lumped label per family.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum IngressDecline {
    /// The `slot0`/`liquidity` `eth_call` failed.
    Slot0Fetch(String),
    /// A slot0/liquidity value did not fit its wire type.
    Slot0Width,
    /// The admission needed a chain scalar read and the ingress holds no
    /// provider (a joinless boot cannot admit at head).
    ChainUnconfigured,
    /// The admission needed a chain-sample verification but the ingress holds
    /// no verifier (a `Strict` Tracked admission cannot claim a pass).
    VerifierUnconfigured,
    /// A Sparse staged map carried no ticks at all — a pool the solver must
    /// route through cannot be admitted over an empty map.
    SparseTickMapEmpty,
    /// The Chain-arm tick-map bootstrap failed (transport/revert or a
    /// malformed return).
    TickMapFetch(String),
    /// The Db arm failed (a read error, or an intake reconciliation refusal).
    Db(String),
    /// A discovered V2 fee is unusable (the refusal's own wording).
    Fee(String),
    /// A V2 reserve did not fit the on-chain `uint112` width.
    ReserveWidth {
        /// The refused side (`reserve0` / `reserve1`).
        side: &'static str,
        /// The value that did not fit.
        value: u128,
    },
    /// The workspace refused the fetched state (spec violation,
    /// `AlreadyRegistered`, ...).
    Register(String),
    /// The chain-sample verification refused the staged map (mismatch or
    /// transport failure). A loud decline, never a silent fallback.
    Verify(String),
}

impl IngressDecline {
    /// The stable JSONL `stage` label for the refused step.
    #[must_use]
    pub fn stage(&self) -> &'static str {
        match self {
            Self::Slot0Fetch(_) => "admit-slot0-fetch",
            Self::Slot0Width => "admit-slot0-width",
            Self::ChainUnconfigured => "admit-chain-unconfigured",
            Self::VerifierUnconfigured => "admit-verify-unconfigured",
            Self::SparseTickMapEmpty => "admit-sparse-empty",
            Self::TickMapFetch(_) => "admit-tick-map-fetch",
            Self::Db(_) => "admit-db",
            Self::Fee(_) => "admit-fee",
            Self::ReserveWidth { .. } => "admit-reserve-width",
            Self::Register(_) => "admit-register",
            Self::Verify(_) => "admit-verify",
        }
    }

    /// The step's error detail (the stage itself identifies a refusal that
    /// carries no wording).
    #[must_use]
    pub fn detail(&self) -> String {
        match self {
            Self::Slot0Fetch(d)
            | Self::TickMapFetch(d)
            | Self::Db(d)
            | Self::Fee(d)
            | Self::Register(d)
            | Self::Verify(d) => d.clone(),
            Self::Slot0Width => "slot0/liquidity value out of type range".into(),
            Self::ChainUnconfigured => "no chain provider attached to the ingress".into(),
            Self::VerifierUnconfigured => "no chain-sample verifier attached to the ingress".into(),
            Self::SparseTickMapEmpty => {
                "staged Sparse tick map has no ticks; refusing an unroutable map".into()
            }
            Self::ReserveWidth { side, value } => {
                format!("{side} {value} out of the uint112 range")
            }
        }
    }
}

impl From<TickMapAssemblyError> for IngressDecline {
    fn from(e: TickMapAssemblyError) -> Self {
        match e {
            TickMapAssemblyError::Db(inner) => Self::Db(inner.to_string()),
            TickMapAssemblyError::Chain(inner) => Self::TickMapFetch(inner.to_string()),
            other @ (TickMapAssemblyError::InconsistentTickMap { .. }
            | TickMapAssemblyError::ChainUnavailable) => Self::Db(other.to_string()),
        }
    }
}

/// A V2 pair's admission identity.
///
/// The DEX identity fields are the admitting caller's resolved truth, carried
/// verbatim into registration. The ingress never supplies a default variant,
/// factory, or stable flag for a pair it did not identify.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct V2Identity {
    pub address: Address,
    pub token0: Address,
    pub token1: Address,
    /// The DEX+variant the caller resolved for this pair.
    pub variant: DexVariant,
    /// The factory the caller resolved for this pair.
    pub factory: Address,
    /// The Solidly/Camelot stable-invariant flag the caller resolved.
    pub stable_swap: bool,
}

/// A V2 pair's pricing state: the reserves the caller read plus the discovered
/// directional fees, resolved at admission so an unusable fee never reaches the
/// workspace.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct V2State {
    pub reserve0: u128,
    pub reserve1: u128,
    pub fees: degenbot_core::fee::V2FeePair,
}

/// A V3 pool's admission identity.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct V3Identity {
    pub address: Address,
    pub token0: Address,
    pub token1: Address,
    pub fee: u32,
    pub tick_spacing: i32,
}

/// The `slot0` scalars a V3 admission stages: read by the ingress, or carried by
/// the caller.
///
/// A V4 admission has no such choice — [`V4State`] is always carried, because
/// the pool manager exposes no `slot0` read.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum V3State {
    /// Read `slot0` and `liquidity` from the pool contract at `head` through the
    /// ingress's chain provider (the cold-hop door).
    Chain,
    /// The scalars the caller carries: a replayed post-state, or an explicit
    /// state the caller already read.
    Carried {
        sqrt_price_x96: U256,
        liquidity: u128,
        tick: i32,
    },
}

/// A V4 pool's admission identity. `state_view` is bootstrap-only; complete map
/// verification always targets `manager` through the shared verifier.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct V4Identity {
    pub manager: Address,
    pub state_view: Option<Address>,
    pub pool_id: B256,
    pub token0: Address,
    pub token1: Address,
    pub fee: u32,
    pub tick_spacing: i32,
    pub hooks: Address,
}

/// A V4 pool's pricing state, carried by the caller.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct V4State {
    pub sqrt_price_x96: U256,
    pub liquidity: u128,
    pub tick: i32,
}

/// Whether an admission merges replayed touched ticks into the staged map.
#[derive(Debug, Clone)]
pub enum AdmissionOrigin {
    /// No overlay: the `Db → Chain` arms stage the map as they find it.
    Explicit,
    /// The caller's crossed ticks win over the staged rows before the sample.
    Replay { overlay: HashMap<i32, TickInfo> },
}

/// One pool's admission request: the family-tagged identity plus the state that
/// family's registration needs. Everything else — staging precedence, the chain
/// scalar read, the overlay merge, the sample, registration — belongs to the
/// ingress.
///
/// The stance a concentrated-liquidity admission samples under is an argument to
/// [`PoolIngress::admit`]; a V2 request has no tick map, so its stance is inert.
#[derive(Debug, Clone)]
pub enum PoolAdmission {
    /// A V2 pair: reserves + discovered fees, registered as-is.
    V2 {
        identity: V2Identity,
        state: V2State,
    },
    /// A V3 pool. `slot_layout` is the fork the caller READ the `slot0` scalars
    /// through; the ingress passes it to [`ExplicitPoolState::V3`] verbatim.
    V3 {
        identity: V3Identity,
        state: V3State,
        slot_layout: ConcentratedLiquiditySlotLayout,
        origin: AdmissionOrigin,
    },
    /// A V4 pool; `identity` carries the manager-keyed `pool_id`, the
    /// `state_view`, and the hooks.
    V4 {
        identity: V4Identity,
        state: V4State,
        origin: AdmissionOrigin,
    },
}

/// The resolved V3 scalars one admission registers with, whichever arm supplied
/// them.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
struct V3Scalars {
    sqrt_price_x96: U256,
    liquidity: u128,
    tick: i32,
}

/// A Db-staged map plus the backfill window that brought it to head.
#[derive(Clone)]
struct StagedDbMap {
    map: LiquidityMap,
    /// The Db map's own liquidity-clock stamp, before any backfill.
    source_block: Option<u64>,
    /// `None` when the map already sat at head (window 0).
    backfill: Option<BackfillStamp>,
}

/// The backfill window applied to a staged map.
#[derive(Clone, Copy)]
struct BackfillStamp {
    from_block: u64,
    to_block: u64,
    events: usize,
}

/// The per-block memoized Db view: one frozen set of `LiquidityMap` reads plus
/// the backfill windows that brought them to head (the `BotStateDb`
/// storage-memo shape, bounded by the pools the frame touches).
struct MapMemo {
    block: u64,
    maps: HashMap<TickMapPoolIdentity, Option<StagedDbMap>>,
}

impl MapMemo {
    /// A memo with no block yet staged (every first read re-fills).
    fn empty() -> Self {
        Self {
            block: u64::MAX,
            maps: HashMap::new(),
        }
    }
}

/// The V3 pool ingress: `Db → Chain` tick-map precedence behind one interface,
/// with a per-block memo of the Db reads.
pub struct PoolIngress {
    db: Option<DbArm>,
    chain: Option<Arc<dyn TickWordSource>>,
    memo: Mutex<MapMemo>,
    /// The chain provider the explicit V3 door reads its scalars through.
    /// Absent on an RPC-less ingress: an at-head V3 admission then declines
    /// rather than inventing the state.
    provider: Option<Arc<AlloyProvider>>,
    /// Pool identity → the freshness block whose staged map was sampled.
    /// Bootstrap memoization is process-scoped but never suppresses a later
    /// admission whose seed block requires a fresh sample.
    verified: Mutex<HashMap<TickMapPoolIdentity, u64>>,
    /// The chain-sample verifier. Absent means no chain sample can run: a
    /// `Strict` admission of a Tracked map declines, while `Bootstrap` and
    /// `Off` skip sampling (an RPC-less Db-only ingress carries no verifier).
    verifier: Option<Arc<dyn TickMapSampleVerifier>>,
    /// The backfill witness sink (the strategy's JSONL capture).
    witness: Option<Arc<dyn IngressWitness>>,
}

/// The planning state one V2 admission carries — the caller's resolved DEX
/// identity and the pair's reserves/fees, carried verbatim.
fn v2_explicit_state(
    identity: &V2Identity,
    fees: degenbot_core::fee::V2Fees,
    reserve0: U112,
    reserve1: U112,
) -> ExplicitPoolState {
    ExplicitPoolState::V2 {
        reserve0,
        reserve1,
        fee_token0: fees.token0.retained_fraction(),
        fee_token1: fees.token1.retained_fraction(),
        variant: identity.variant,
        factory: identity.factory,
        stable_swap: identity.stable_swap,
    }
}

impl PoolIngress {
    /// Build an ingress over the Db and Chain arms. Either may be absent: no
    /// Db falls through to the Chain arm; no Chain yields an empty `Sparse`
    /// map on a Db miss (never a fabricated word). A [`DbArm`] carries its own
    /// backfill transport, so the Db and its window-closing source cannot
    /// drift apart.
    #[must_use]
    pub fn new(db: Option<DbArm>, chain: Option<Arc<dyn TickWordSource>>) -> Self {
        Self {
            db,
            chain,
            memo: Mutex::new(MapMemo::empty()),
            provider: None,
            verified: Mutex::new(HashMap::new()),
            verifier: None,
            witness: None,
        }
    }

    /// Attach the Chain-arm RPC after construction (the driver resolves the
    /// provider after the runtime is built).
    pub fn set_chain(&mut self, chain: Arc<dyn TickWordSource>) {
        self.chain = Some(chain);
    }

    /// Attach the chain provider the explicit V3 door reads `slot0` and
    /// `liquidity` through (the driver passes the resolved node join's
    /// provider).
    pub fn set_provider(&mut self, provider: Arc<AlloyProvider>) {
        self.provider = Some(provider);
    }

    /// Attach the chain-sample verifier (the driver wires the provider-backed
    /// adapter after the runtime is built).
    pub fn set_verifier(&mut self, verifier: Arc<dyn TickMapSampleVerifier>) {
        self.verifier = Some(verifier);
    }

    /// Attach the backfill witness sink.
    pub fn set_witness(&mut self, witness: Arc<dyn IngressWitness>) {
        self.witness = Some(witness);
    }

    /// Whether a Db handle is wired (the anchor trace reports the arm).
    #[must_use]
    pub fn has_db(&self) -> bool {
        self.db.is_some()
    }

    /// Stage a V3 tick map with `Db → Chain` precedence.
    ///
    /// The Db arm routes through the shared
    /// [`resolve_tick_map_arm`](crate::tick_assembly::resolve_tick_map_arm)
    /// over the per-block memoized `fetch_liquidity_map`, advanced to `block`
    /// by the pool's decoded Mint/Burn events when the ledger sits behind head.
    /// A pool present in the Db with an empty map is a legitimately-empty
    /// `Tracked` pool (never degraded to `Sparse`). A Db miss falls to the
    /// sync Chain arm; a Chain miss mints an empty `Sparse` map through
    /// [`chain_arm`](crate::tick_assembly::chain_arm).
    ///
    /// # Errors
    ///
    /// [`IngressDecline::Db`] on a Db read failure or an intake reconciliation
    /// refusal; [`IngressDecline::TickMapFetch`] on a Chain-arm failure.
    fn stage_v3_tick_map(
        &self,
        address: Address,
        tick: i32,
        tick_spacing: i32,
        block: u64,
    ) -> Result<TickMapSeed, IngressDecline> {
        // The Db arm is staged + backfilled to head under the per-block memo;
        // a Db miss or a corrupt map returns `None`, so the shared precedence
        // falls to the Chain arm below.
        let identity = TickMapPoolIdentity::V3(address);
        let staged = self.staged_db_arm(identity, tick_spacing, block)?;
        let source_block = staged.as_ref().and_then(|staged| staged.source_block);
        let db_arm = resolve_tick_map_arm::<IngressDecline, _>(
            &format!("{address}"),
            identity,
            tick_spacing,
            block,
            || Ok(staged.map(|staged| staged.map)),
        )?;
        if let Some(mut seed) = db_arm {
            seed.source_block = source_block;
            return Ok(seed);
        }
        // Chain arm: the Db missed (or no Db handle is wired).
        let word = degenbot_pools::word_of(tick, tick_spacing);
        let key = TickWordKey::V3 {
            address,
            tick_spacing,
        };
        let chain_hit = match self.chain.as_deref() {
            Some(chain) => chain
                .fetch_tick_word(&key, word, block)
                .map_err(TickMapAssemblyError::Chain)?
                .map(|hit| hit.ticks),
            None => None,
        };
        let ticks = chain_hit.unwrap_or_default();
        Ok(chain_arm(Some(ticks)).into_seed(block, identity))
    }

    /// Stage a V4 `(PoolManager, PoolId)` map with `Db → Chain` precedence.
    #[cfg(test)]
    fn stage_v4_tick_map(
        &self,
        manager: Address,
        pool_id: B256,
        tick: i32,
        tick_spacing: i32,
        block: u64,
    ) -> Result<TickMapSeed, IngressDecline> {
        self.stage_v4_tick_map_with_state_view(manager, pool_id, None, tick, tick_spacing, block)
    }

    fn stage_v4_tick_map_with_state_view(
        &self,
        manager: Address,
        pool_id: B256,
        state_view: Option<Address>,
        tick: i32,
        tick_spacing: i32,
        block: u64,
    ) -> Result<TickMapSeed, IngressDecline> {
        let identity = TickMapPoolIdentity::V4 { manager, pool_id };
        let staged = self.staged_db_arm(identity, tick_spacing, block)?;
        let source_block = staged.as_ref().and_then(|staged| staged.source_block);
        let db_arm = resolve_tick_map_arm::<IngressDecline, _>(
            &alloy::hex::encode_prefixed(pool_id),
            identity,
            tick_spacing,
            block,
            || Ok(staged.map(|staged| staged.map)),
        )?;
        if let Some(mut seed) = db_arm {
            seed.source_block = source_block;
            return Ok(seed);
        }
        let word = degenbot_pools::word_of(tick, tick_spacing);
        let key = state_view.map(|state_view| TickWordKey::V4 {
            state_view,
            pool_id: pool_id.0,
            tick_spacing,
        });
        let chain_hit = match (self.chain.as_deref(), key) {
            (Some(chain), Some(key)) => chain
                .fetch_tick_word(&key, word, block)
                .map_err(TickMapAssemblyError::Chain)?
                .map(|hit| hit.ticks),
            _ => None,
        };
        let ticks = chain_hit.unwrap_or_default();
        Ok(chain_arm(Some(ticks)).into_seed(block, identity))
    }

    /// Admit one pool: the single door for every family.
    ///
    /// A V2 request resolves its fees and reserves and registers — no staging,
    /// no sample, no overlay (a pair has no tick map to stage, so `stance` is
    /// inert for it). A concentrated-liquidity request stages the tick map with
    /// `Db → Chain` precedence, reads the chain scalars when its state asks for
    /// them, merges a replay overlay when its origin carries one, samples the
    /// staged map under `stance`, and only then registers.
    ///
    /// `stance` is the caller's chain-sample policy for this admission: a
    /// boot-configured stance flows in here rather than living on the ingress,
    /// so one value decides and no second copy can disagree. The sample
    /// composes the pump's snapshot-block machinery through
    /// [`TickMapSampleVerifier`]; a mismatch or transport failure is a loud
    /// [`IngressDecline::Verify`], never a silent fallback.
    ///
    /// # Errors
    ///
    /// [`IngressDecline`] naming the refused staging, scalar read,
    /// verification, or registration step.
    pub async fn admit(
        &self,
        ws: &mut Workspace,
        admission: PoolAdmission,
        stance: VerifyLevel,
        head: u64,
    ) -> Result<u64, IngressDecline> {
        match admission {
            PoolAdmission::V2 { identity, state } => {
                let fees = state
                    .fees
                    .resolve()
                    .map_err(|refusal| IngressDecline::Fee(refusal.to_string()))?;
                let reserve0 =
                    U112::try_from(state.reserve0).map_err(|_| IngressDecline::ReserveWidth {
                        side: "reserve0",
                        value: state.reserve0,
                    })?;
                let reserve1 =
                    U112::try_from(state.reserve1).map_err(|_| IngressDecline::ReserveWidth {
                        side: "reserve1",
                        value: state.reserve1,
                    })?;
                ws.register_with_state(
                    PlanningPoolParams {
                        address: identity.address,
                        token0: identity.token0,
                        token1: identity.token1,
                    },
                    v2_explicit_state(&identity, fees, reserve0, reserve1),
                    head,
                )
                .map_err(|error| IngressDecline::Register(format!("{error:?}")))
            }
            PoolAdmission::V3 {
                identity,
                state,
                slot_layout,
                origin,
            } => {
                let scalars = match state {
                    V3State::Chain => self.read_v3_scalars(identity.address).await?,
                    V3State::Carried {
                        sqrt_price_x96,
                        liquidity,
                        tick,
                    } => V3Scalars {
                        sqrt_price_x96,
                        liquidity,
                        tick,
                    },
                };
                let mut seed = self.stage_v3_tick_map(
                    identity.address,
                    scalars.tick,
                    identity.tick_spacing,
                    head,
                )?;
                if let AdmissionOrigin::Replay { overlay } = origin {
                    merge_replay_overlay(&mut seed, overlay, identity.tick_spacing, "V3")?;
                }
                Self::ensure_routable_sparse_seed(&seed)?;
                self.verify_staged(
                    TickMapPoolIdentity::V3(identity.address),
                    identity.tick_spacing,
                    &seed,
                    stance,
                )
                .await?;
                Self::register_v3(ws, identity, scalars, slot_layout, seed, head)
            }
            PoolAdmission::V4 {
                identity,
                state,
                origin,
            } => {
                let mut seed = self.stage_v4_tick_map_with_state_view(
                    identity.manager,
                    identity.pool_id,
                    identity.state_view,
                    state.tick,
                    identity.tick_spacing,
                    head,
                )?;
                if let AdmissionOrigin::Replay { overlay } = origin {
                    merge_replay_overlay(&mut seed, overlay, identity.tick_spacing, "V4")?;
                }
                Self::ensure_routable_sparse_seed(&seed)?;
                self.verify_staged(
                    TickMapPoolIdentity::V4 {
                        manager: identity.manager,
                        pool_id: identity.pool_id,
                    },
                    identity.tick_spacing,
                    &seed,
                    stance,
                )
                .await?;
                Self::register_v4(ws, identity, state, seed, head)
            }
        }
    }

    /// Refuse a Sparse staged map with no ticks: an empty sparse map is not
    /// a valid solver route (the hop would fail later as a resolve deficit).
    /// Tracked-empty maps are legitimate and unaffected.
    fn ensure_routable_sparse_seed(seed: &TickMapSeed) -> Result<(), IngressDecline> {
        if seed.coverage == degenbot_pools::PoolTickCoverage::Sparse && seed.ticks.is_empty() {
            return Err(IngressDecline::SparseTickMapEmpty);
        }
        Ok(())
    }

    /// Read a V3 pool's `slot0` + `liquidity` at head through the chain
    /// provider — the explicit door's contract read, inside the entry so no
    /// caller repeats it.
    async fn read_v3_scalars(&self, address: Address) -> Result<V3Scalars, IngressDecline> {
        let Some(provider) = self.provider.as_deref() else {
            return Err(IngressDecline::ChainUnconfigured);
        };
        let slot0 = Slot0Prefix::read(provider, address, None)
            .await
            .map_err(|error| IngressDecline::Slot0Fetch(error.to_string()))?;
        let liquidity =
            ContractRead::read(provider, address, IUniswapV3Pool::liquidityCall {}, None)
                .await
                .map_err(|error| IngressDecline::Slot0Fetch(error.to_string()))?;
        let tick = i32::try_from(slot0.tick).map_err(|_| IngressDecline::Slot0Width)?;
        Ok(V3Scalars {
            sqrt_price_x96: slot0.sqrt_price_x96,
            liquidity,
            tick,
        })
    }

    /// Register a staged V3 seed into `ws`, naming the typed rejection on
    /// refusal.
    fn register_v3(
        ws: &mut Workspace,
        identity: V3Identity,
        scalars: V3Scalars,
        slot_layout: ConcentratedLiquiditySlotLayout,
        seed: TickMapSeed,
        head: u64,
    ) -> Result<u64, IngressDecline> {
        ws.register_with_state(
            PlanningPoolParams {
                address: identity.address,
                token0: identity.token0,
                token1: identity.token1,
            },
            ExplicitPoolState::V3 {
                sqrt_price_x96: scalars.sqrt_price_x96,
                liquidity: scalars.liquidity,
                tick: scalars.tick,
                fee: identity.fee,
                tick_spacing: identity.tick_spacing,
                seed,
                slot_layout,
            },
            head,
        )
        .map_err(|error| IngressDecline::Register(format!("{error:?}")))
    }

    /// Apply the caller's [`VerifyLevel`] policy to a freshly staged seed.
    /// Integrity already ran inside staging (the Tracked self-contradiction
    /// abort is upstream of this method and unconditional); this is the chain
    /// SAMPLE only.
    ///
    /// Sparse maps are never sampled. A `Strict` sample of a Tracked map with
    /// no attached verifier declines; `Bootstrap` and `Off` skip sampling on
    /// a verifier-less (RPC-less Db-only) ingress.
    async fn verify_staged(
        &self,
        identity: TickMapPoolIdentity,
        tick_spacing: i32,
        seed: &TickMapSeed,
        stance: VerifyLevel,
    ) -> Result<(), IngressDecline> {
        if stance == VerifyLevel::Off {
            return Ok(());
        }
        if seed.coverage != degenbot_pools::PoolTickCoverage::Tracked {
            return Ok(());
        }
        if stance == VerifyLevel::Bootstrap
            && self.verified.lock().get(&identity) == Some(&seed.seed_block)
        {
            return Ok(());
        }
        let Some(verifier) = self.verifier.as_ref() else {
            if stance == VerifyLevel::Strict {
                return Err(IngressDecline::VerifierUnconfigured);
            }
            return Ok(());
        };
        let target = match identity {
            TickMapPoolIdentity::V3(address) => TickMapSampleTarget::V3(address),
            TickMapPoolIdentity::V4 { manager, pool_id } => {
                TickMapSampleTarget::V4 { manager, pool_id }
            }
        };
        let map = RpcLiquidityMap::tracked_with_spacing(
            seed.ticks.clone(),
            derive_verifier_bitmaps(&seed.ticks, tick_spacing),
            tick_spacing,
        );
        verifier
            .verify(target, &map, seed.seed_block)
            .await
            .map_err(IngressDecline::Verify)?;
        self.verified.lock().insert(identity, seed.seed_block);
        Ok(())
    }

    fn register_v4(
        ws: &mut Workspace,
        identity: V4Identity,
        state: V4State,
        seed: TickMapSeed,
        head: u64,
    ) -> Result<u64, IngressDecline> {
        ws.register_with_state(
            PlanningPoolParams {
                address: identity.manager,
                token0: identity.token0,
                token1: identity.token1,
            },
            ExplicitPoolState::V4 {
                pool_id: identity.pool_id.0,
                fee: identity.fee,
                tick_spacing: identity.tick_spacing,
                state_view: identity.state_view.ok_or_else(|| {
                    IngressDecline::Register(
                        "the V4 deployment roster names no StateView for this manager".to_string(),
                    )
                })?,
                hooks: identity.hooks,
                protocol_fee: 0,
                sqrt_price_x96: state.sqrt_price_x96,
                liquidity: state.liquidity,
                tick: state.tick,
                seed,
            },
            head,
        )
        .map_err(|error| IngressDecline::Register(format!("{error:?}")))
    }

    /// The per-block-memoized Db staging: fetch the pool's map + liquidity
    /// stamp, close the Db→head window by applying decoded Mint/Burn events,
    /// and return the staged Db map to `resolve_tick_map_arm`. A Db miss is
    /// `None` (the Chain arm stages instead); a map with no stamp is staged
    /// verbatim, since its currency cannot be judged.
    ///
    /// # Errors
    ///
    /// [`IngressDecline::Db`] on a Db read failure, a backfill transport
    /// failure, or a tick/word outside its representable range.
    fn staged_db_arm(
        &self,
        identity: TickMapPoolIdentity,
        tick_spacing: i32,
        block: u64,
    ) -> Result<Option<StagedDbMap>, IngressDecline> {
        let mut memo = self.memo.lock();
        if memo.block != block {
            memo.block = block;
            memo.maps.clear();
        }
        if let Some(hit) = memo.maps.get(&identity) {
            let hit = hit.clone();
            drop(memo);
            self.emit_backfill_witness(identity, hit.as_ref());
            return Ok(hit);
        }
        let Some(arm) = self.db.as_ref() else {
            memo.maps.insert(identity, None);
            return Ok(None);
        };
        let (stamp, map) = match identity {
            TickMapPoolIdentity::V3(address) => (
                arm.db
                    .fetch_liquidity_update_block(address)
                    .map_err(|e| IngressDecline::Db(e.to_string()))?,
                arm.db
                    .fetch_liquidity_map(address)
                    .map_err(|e| IngressDecline::Db(e.to_string()))?,
            ),
            TickMapPoolIdentity::V4 { manager, pool_id } => (
                arm.db
                    .fetch_liquidity_update_block_v4(manager, pool_id)
                    .map_err(|e| IngressDecline::Db(e.to_string()))?,
                arm.db
                    .fetch_liquidity_map_v4(manager, pool_id)
                    .map_err(|e| IngressDecline::Db(e.to_string()))?,
            ),
        };
        let Some(map) = map else {
            memo.maps.insert(identity, None);
            return Ok(None);
        };
        let source_block = stamp.and_then(|source| u64::try_from(source).ok());
        let staged = match source_block {
            None => StagedDbMap {
                map,
                source_block,
                backfill: None,
            },
            Some(update_block) if update_block >= block => StagedDbMap {
                map,
                source_block,
                backfill: None,
            },
            Some(update_block) => {
                let from_block = update_block + 1;
                let events = match identity {
                    TickMapPoolIdentity::V3(address) => arm
                        .backfill_source
                        .fetch_v3_liquidity_events(address, from_block, block),
                    TickMapPoolIdentity::V4 { manager, pool_id } => arm
                        .backfill_source
                        .fetch_v4_liquidity_events(manager, pool_id, from_block, block),
                }
                .map_err(IngressDecline::Db)?;
                let backfilled = backfill_liquidity_map(map, tick_spacing, &events)?;
                StagedDbMap {
                    map: backfilled,
                    source_block,
                    backfill: Some(BackfillStamp {
                        from_block,
                        to_block: block,
                        events: events.len(),
                    }),
                }
            }
        };
        let for_witness = staged.clone();
        memo.maps.insert(identity, Some(staged));
        drop(memo);
        self.emit_backfill_witness(identity, Some(&for_witness));
        Ok(Some(for_witness))
    }

    /// Emit the per-admission backfill witness when `staged` carried a
    /// non-empty window (the window is what proves the map is current).
    fn emit_backfill_witness(&self, identity: TickMapPoolIdentity, staged: Option<&StagedDbMap>) {
        if let (Some(stamp), Some(witness)) = (
            staged.and_then(|staged| staged.backfill.as_ref()),
            self.witness.as_ref(),
        ) {
            witness.db_backfill(identity, stamp.from_block, stamp.to_block, stamp.events);
        }
    }
}

fn merge_replay_overlay(
    seed: &mut TickMapSeed,
    overlay: HashMap<i32, TickInfo>,
    tick_spacing: i32,
    family: &str,
) -> Result<(), IngressDecline> {
    for &tick in overlay.keys() {
        if tick_spacing > 0 && tick.rem_euclid(tick_spacing) != 0 {
            return Err(IngressDecline::Db(format!(
                "tick {tick} is not aligned to the {family} tick spacing {tick_spacing}"
            )));
        }
    }
    seed.ticks.extend(overlay);
    Ok(())
}

/// Build the tick-bitmap words the chain-sample verifier compares: the whole
/// spacing-bounded word domain, seeded with every local tick's bit. Supplying
/// the full domain means the verifier reads every word, so an on-chain-only
/// tick in a word no local row implies still surfaces as a divergence instead
/// of hiding behind a local-row-derived bitmap projection.
fn derive_verifier_bitmaps(
    ticks: &HashMap<i32, TickInfo>,
    tick_spacing: i32,
) -> HashMap<i32, U256> {
    let mut bitmaps: HashMap<i32, U256> = HashMap::new();
    let Ok((lowest, highest)) = bitmap_word_domain(tick_spacing) else {
        return bitmaps;
    };
    for word in lowest..=highest {
        bitmaps.insert(word, U256::ZERO);
    }
    for &tick in ticks.keys() {
        let compressed = tick.div_euclid(tick_spacing);
        let word = compressed >> 8;
        let bit = compressed.rem_euclid(256) as u32;
        if let Some(entry) = bitmaps.get_mut(&word) {
            *entry |= U256::from(1u8) << bit;
        }
    }
    bitmaps
}

/// Apply decoded liquidity events to a Db-staged map through the liquidity map's
/// one apply path, so a backfilled frame map equals the map the settlement pump
/// maintains.
///
/// Family-agnostic: V4 `ModifyLiquidity` events decode to the same
/// [`LiquidityDelta`], so the V4 ingress reuses this step unchanged.
fn backfill_liquidity_map(
    map: LiquidityMap,
    tick_spacing: i32,
    events: &[LiquidityDelta],
) -> Result<LiquidityMap, IngressDecline> {
    if events.is_empty() {
        return Ok(map);
    }
    let mut liquidity_map = Map::restored(tick_spacing, db_ticks_to_apply(map.tick_data), None);
    for delta in events {
        liquidity_map
            .apply_canonical(delta, MapFeeder::Historical)
            .map_err(|refusal| IngressDecline::Db(format!("backfill map: {refusal}")))?;
    }
    Ok(LiquidityMap {
        tick_data: apply_ticks_to_db(liquidity_map.into_tick_data()),
    })
}

/// Map the Db snapshot tick rows into the map's `U128` gross form; the net is
/// the same on-chain `int128` width on both sides.
fn db_ticks_to_apply(ticks: HashMap<i32, DbLiquidityAtTick>) -> HashMap<i32, ApplyLiquidityAtTick> {
    ticks
        .into_iter()
        .map(|(tick, entry)| {
            (
                tick,
                ApplyLiquidityAtTick {
                    liquidity_net: entry.liquidity_net,
                    liquidity_gross: entry.liquidity_gross.to::<U128>(),
                    block: 0,
                },
            )
        })
        .collect()
}

/// Map the map's tick rows back into the Db snapshot shape.
fn apply_ticks_to_db(ticks: HashMap<i32, ApplyLiquidityAtTick>) -> HashMap<i32, DbLiquidityAtTick> {
    ticks
        .into_iter()
        .map(|(tick, entry)| {
            (
                tick,
                DbLiquidityAtTick {
                    liquidity_gross: U256::from(entry.liquidity_gross.to::<u128>()),
                    liquidity_net: entry.liquidity_net,
                },
            )
        })
        .collect()
}

/// The V4 hook-capability flags derive from the address's bytes `[18..20]`,
/// decoded by the permission table's home (`degenbot_pools::derive_hook_flags`).
pub use degenbot_pools::derive_hook_flags;

#[cfg(test)]
#[expect(clippy::unwrap_used, clippy::expect_used)]
mod tests {
    use super::*;
    use std::sync::atomic::{AtomicUsize, Ordering};

    use alloy::primitives::{aliases::U128, B256, I256};
    use degenbot_db::error::DbError;
    use degenbot_db::fixture::FixtureDb;
    use degenbot_db::snapshot::LiquidityAtTick;
    use degenbot_db::ChainPosition;
    use degenbot_db::{ApplyLiquidityAtTick, ExchangeFamily};
    use degenbot_pools::PoolTickCoverage;
    use degenbot_pools::{
        AerodromeV2PoolIdentity, FetchedTickWord, RegisterAerodromeV2PoolParams,
        TickWordFetchError, TickWordKey, TickWordSource, V2PoolIdentity,
    };

    use crate::planning::aerodrome_volatile_fixture;
    use crate::{BotState, TrackedSlotKind};
    use degenbot_core::fee::V2Fee;
    use degenbot_uniswap::dex_identity::DexVariant;

    const CHAIN: i64 = 1;
    const POOL: Address = Address::new([0x11; 20]);

    /// A `TickMapDb` fake with a per-call fetch counter (memo assertions).
    struct FakeDb {
        maps: HashMap<Address, LiquidityMap>,
        update_blocks: HashMap<Address, i64>,
        fetches: Arc<AtomicUsize>,
    }

    impl TickMapDb for FakeDb {
        fn fetch_liquidity_map(
            &self,
            pool_address: Address,
        ) -> Result<Option<LiquidityMap>, DbError> {
            self.fetches.fetch_add(1, Ordering::SeqCst);
            Ok(self.maps.get(&pool_address).cloned())
        }

        fn fetch_liquidity_map_v4(
            &self,
            _pool_manager: Address,
            _pool_id_hash: B256,
        ) -> Result<Option<LiquidityMap>, DbError> {
            Ok(None)
        }

        fn fetch_newest_update_block(
            &self,
            _chain: i64,
            _family: ExchangeFamily,
        ) -> Result<Option<i64>, DbError> {
            Ok(None)
        }

        fn fetch_liquidity_update_block(
            &self,
            pool_address: Address,
        ) -> Result<Option<i64>, DbError> {
            Ok(self.update_blocks.get(&pool_address).copied())
        }

        fn fetch_liquidity_update_block_v4(
            &self,
            _pool_manager: Address,
            _pool_id_hash: B256,
        ) -> Result<Option<i64>, DbError> {
            Ok(None)
        }
    }

    /// A Chain-arm fake returning one initialized tick per call.
    #[derive(Debug)]
    struct FakeChain {
        tick: i32,
        gross: u128,
        net: i128,
    }

    impl TickWordSource for FakeChain {
        fn fetch_tick_word(
            &self,
            _key: &TickWordKey,
            word: i32,
            block: u64,
        ) -> Result<Option<FetchedTickWord>, TickWordFetchError> {
            let mut ticks = HashMap::new();
            ticks.insert(
                self.tick,
                TickInfo {
                    liquidity_gross: U128::from(self.gross),
                    liquidity_net: self.net,
                    block,
                },
            );
            Ok(Some(FetchedTickWord {
                bitmap: Some(U256::from(1u8)),
                word,
                ticks,
            }))
        }
    }

    /// A consistent map: one initialized tick at `spacing`, in word 0.
    fn map_with_tick(tick: i32) -> LiquidityMap {
        let mut tick_data = HashMap::new();
        tick_data.insert(
            tick,
            LiquidityAtTick {
                liquidity_gross: U256::from(1_000u64),
                liquidity_net: 500,
            },
        );
        LiquidityMap { tick_data }
    }

    /// An empty backfill transport for tests that never stage a window.
    fn unused_source() -> Arc<FakeLogSource> {
        Arc::new(FakeLogSource {
            events: Vec::new(),
            calls: Arc::new(AtomicUsize::new(0)),
            ranges: Arc::new(Mutex::new(Vec::new())),
        })
    }

    /// Wrap a Db handle with its (never-invoked) backfill transport.
    fn arm(db: Arc<dyn TickMapDb>) -> DbArm {
        DbArm::new(db, unused_source())
    }

    fn ingress_with(db: Option<Arc<dyn TickMapDb>>) -> PoolIngress {
        PoolIngress::new(db.map(arm), None)
    }

    #[test]
    fn db_arm_wins_and_stages_the_complete_map() {
        let fetches = Arc::new(AtomicUsize::new(0));
        let mut maps = HashMap::new();
        maps.insert(POOL, map_with_tick(120));
        let db = Arc::new(FakeDb {
            maps,
            fetches: Arc::clone(&fetches),
            update_blocks: HashMap::new(),
        });
        let ingress = ingress_with(Some(db));
        let seed = ingress.stage_v3_tick_map(POOL, 0, 60, 100).expect("stages");
        assert_eq!(seed.source, TickMapSource::Db);
        assert_eq!(seed.coverage, PoolTickCoverage::Tracked);
        assert!(seed.ticks.contains_key(&120));
        assert_eq!(fetches.load(Ordering::SeqCst), 1);
    }

    #[test]
    fn db_reads_memoize_per_block() {
        let fetches = Arc::new(AtomicUsize::new(0));
        let mut maps = HashMap::new();
        maps.insert(POOL, map_with_tick(120));
        let db = Arc::new(FakeDb {
            maps,
            fetches: Arc::clone(&fetches),
            update_blocks: HashMap::new(),
        });
        let ingress = ingress_with(Some(db));
        ingress.stage_v3_tick_map(POOL, 0, 60, 100).unwrap();
        ingress.stage_v3_tick_map(POOL, 0, 60, 100).unwrap();
        assert_eq!(
            fetches.load(Ordering::SeqCst),
            1,
            "the second read in the same block is memoized"
        );
        ingress.stage_v3_tick_map(POOL, 0, 60, 101).unwrap();
        assert_eq!(fetches.load(Ordering::SeqCst), 2, "a new block re-reads");
    }

    #[test]
    fn db_miss_without_chain_is_empty_sparse() {
        let fetches = Arc::new(AtomicUsize::new(0));
        let db = Arc::new(FakeDb {
            maps: HashMap::new(),
            fetches: Arc::clone(&fetches),
            update_blocks: HashMap::new(),
        });
        let ingress = ingress_with(Some(db));
        let seed = ingress.stage_v3_tick_map(POOL, 0, 60, 100).expect("stages");
        assert_eq!(seed.source, TickMapSource::Chain);
        assert_eq!(seed.coverage, PoolTickCoverage::Sparse);
        assert!(seed.ticks.is_empty(), "no word is fabricated on a miss");
    }

    #[tokio::test]
    async fn sparse_chain_admission_is_bootstrap_only_and_never_sampled() {
        let fetches = Arc::new(AtomicUsize::new(0));
        let db = Arc::new(FakeDb {
            maps: HashMap::new(),
            fetches: Arc::clone(&fetches),
            update_blocks: HashMap::new(),
        });
        let chain = Arc::new(FakeChain {
            tick: 120,
            gross: 2_000,
            net: -700,
        });
        let calls = Arc::new(AtomicUsize::new(0));
        let mut ingress = PoolIngress::new(Some(arm(db)), Some(chain));
        ingress.set_verifier(Arc::new(FakeVerifier {
            calls: Arc::clone(&calls),
            fail: true,
        }));
        let mut ws = a_new_workspace();
        ingress
            .admit(&mut ws, v3_carried(POOL), VerifyLevel::Strict, 100)
            .await
            .expect("sparse pools admit without claiming full verification");
        assert_eq!(calls.load(Ordering::SeqCst), 0);
    }

    #[test]
    fn chain_arm_stages_sparse_when_db_misses() {
        let fetches = Arc::new(AtomicUsize::new(0));
        let db = Arc::new(FakeDb {
            maps: HashMap::new(),
            fetches: Arc::clone(&fetches),
            update_blocks: HashMap::new(),
        });
        let chain = Arc::new(FakeChain {
            tick: 120,
            gross: 2_000,
            net: -700,
        });
        let ingress = PoolIngress::new(Some(arm(db)), Some(chain));
        let seed = ingress.stage_v3_tick_map(POOL, 0, 60, 100).expect("stages");
        assert_eq!(seed.source, TickMapSource::Chain);
        assert_eq!(seed.coverage, PoolTickCoverage::Sparse);
        assert_eq!(
            seed.ticks.get(&120).unwrap().liquidity_gross,
            U128::from(2_000u64)
        );
    }

    #[test]
    fn decline_stages_are_stable_labels() {
        assert_eq!(
            IngressDecline::Slot0Fetch("timeout".into()).stage(),
            "admit-slot0-fetch"
        );
        assert_eq!(IngressDecline::Slot0Width.stage(), "admit-slot0-width");
        assert_eq!(
            IngressDecline::ChainUnconfigured.stage(),
            "admit-chain-unconfigured"
        );
        assert_eq!(
            IngressDecline::VerifierUnconfigured.stage(),
            "admit-verify-unconfigured"
        );
        assert_eq!(
            IngressDecline::TickMapFetch("revert".into()).stage(),
            "admit-tick-map-fetch"
        );
        assert_eq!(IngressDecline::Db("locked".into()).stage(), "admit-db");
        assert_eq!(
            IngressDecline::Fee("V2 fee is missing".into()).stage(),
            "admit-fee"
        );
        assert_eq!(
            IngressDecline::ReserveWidth {
                side: "reserve0",
                value: u128::MAX,
            }
            .stage(),
            "admit-reserve-width"
        );
        assert_eq!(
            IngressDecline::Register("AlreadyRegistered".into()).stage(),
            "admit-register"
        );
        assert_eq!(
            IngressDecline::Verify("mismatch".into()).stage(),
            "admit-verify"
        );
        let _ = CHAIN;
    }

    /// The V2 arm of the one door: a pair registers without a tick map, and the
    /// stance is inert for it (no verifier call even under `Strict`).
    #[tokio::test]
    async fn v2_admission_registers_without_staging_or_sampling() {
        let calls = Arc::new(AtomicUsize::new(0));
        let mut ingress = PoolIngress::new(None, None);
        ingress.set_verifier(Arc::new(FakeVerifier {
            calls: Arc::clone(&calls),
            fail: true,
        }));
        let mut ws = a_new_workspace();
        let id = ingress
            .admit(
                &mut ws,
                v2_admission(POOL, 500_000, 1_000, fee_pair(3)),
                VerifyLevel::Strict,
                100,
            )
            .await
            .expect("a V2 pair registers");
        assert_eq!(calls.load(Ordering::SeqCst), 0, "V2 has no map to sample");
        assert_eq!(ws.pool_id_by_address(&POOL), Some(id));
        assert_eq!(
            ws.v2_reserves(id),
            Some((U256::from(500_000u64), U256::from(1_000u64), 100)),
            "the request's head stamps the registration"
        );
    }

    #[tokio::test]
    async fn v2_fee_refusal_is_a_typed_decline_before_registration() {
        let ingress = PoolIngress::new(None, None);
        let mut ws = a_new_workspace();
        let err = ingress
            .admit(
                &mut ws,
                v2_admission(
                    POOL,
                    500_000,
                    1_000,
                    degenbot_core::fee::V2FeePair::missing(),
                ),
                VerifyLevel::default(),
                100,
            )
            .await
            .expect_err("a missing fee must decline");
        assert_eq!(err.stage(), "admit-fee");
        assert!(err.detail().contains("missing"), "{}", err.detail());
        assert_eq!(
            ws.pool_id_by_address(&POOL),
            None,
            "a refused fee never enters the workspace"
        );
    }

    #[tokio::test]
    async fn v2_reserve_width_is_a_typed_decline() {
        let ingress = PoolIngress::new(None, None);
        let mut ws = a_new_workspace();
        let err = ingress
            .admit(
                &mut ws,
                v2_admission(POOL, u128::MAX, 1_000, fee_pair(3)),
                VerifyLevel::default(),
                100,
            )
            .await
            .expect_err("a reserve past uint112 must decline");
        assert_eq!(
            err,
            IngressDecline::ReserveWidth {
                side: "reserve0",
                value: u128::MAX,
            }
        );
        assert!(err.detail().contains("reserve0"));
        assert_eq!(ws.pool_id_by_address(&POOL), None);
    }

    // ---------------------------------------------------------------------
    // Identity-stamp probe for the V2 admission.
    //
    // The V2 solve lane also admits Aerodrome VOLATILE pairs (the reserve-pair
    // family's second species), but `PoolAdmission::V2`'s `V2Identity` carries
    // only address + token pair: there is no DEX channel in the request. So
    // `v2_explicit_state` stamps the V2-neutral default the scope contract says
    // the CALLER owns (`ExplicitPoolState::V2`'s doc: "the scope never invents
    // an identity for the pool it admits"). These two probes read that stamp
    // back from the SAME workspace the admission mutated - identity AND the
    // storage-view layout the address is served - and compare it with
    // `aerodrome_volatile_fixture::aerodrome_volatile()`, the ONE fixture both sides of this
    // edge describe: the same pool, token pair, factory, identity, reserves, fee
    // and decimals that `degenbot-bot/tests/aerodrome_v2_identity_truth.rs`
    // feeds to an executed `build_aerodrome_v2`.
    // ---------------------------------------------------------------------

    /// A canonical Uniswap V2 pair's packed `reserves` word slot - the storage
    /// index `probe_tracked_storage_slot` serves a `PoolEntry::V2` entry at.
    const V2_RESERVES_SLOT: u64 = 8;

    /// The identity chain one probe run observed: what the V2 admission
    /// REGISTERED (read back from the workspace it mutated), and what the state
    /// owner serves under the fixture's true identity.
    struct IdentityChain {
        /// The fixture both probe sides describe.
        fixture: crate::planning::aerodrome_volatile_fixture::AerodromeVolatileFixture,
        /// The `(address, token0, token1)` the admitted entry carries.
        registered_pair: (Address, Address, Address),
        /// The registered `(variant, factory, stable_swap)`.
        registered: (DexVariant, Address, bool),
        /// Whether the registered entry carries an `AerodromeV2PoolIdentity`.
        has_aerodrome_identity: bool,
        /// The tracked storage slot the admitted address is served at.
        slot: Option<TrackedSlotKind>,
        /// That slot's packed engine word (the reserve-pair word).
        word: Option<B256>,
        /// The tracked storage slot the SAME state owner serves the address at
        /// once it carries the pinned true identity.
        pinned_slot: Option<TrackedSlotKind>,
    }

    /// Admit one Aerodrome volatile pair through the V2 lane, then read the
    /// identity + storage-view layout back from the SAME workspace the
    /// admission mutated.
    ///
    /// Nothing here is reconstructed: `pool_id` is the id the real
    /// `admit` call returned, and both reads go through the scope's own
    /// registry (`Workspace::bot_state`), so a regression in
    /// `register_with_state`'s identity stamp or in the storage-view layout the
    /// state owner serves for that address fails this probe.
    async fn observe_identity_chain() -> IdentityChain {
        let fixture = aerodrome_volatile_fixture::aerodrome_volatile();
        let ingress = PoolIngress::new(None, None);
        let mut ws = a_new_workspace();
        let pool_id = ingress
            .admit(
                &mut ws,
                v2_admission(
                    fixture.pool,
                    fixture.reserve0.to::<u128>(),
                    fixture.reserve1.to::<u128>(),
                    fixture_fees(&fixture),
                ),
                VerifyLevel::default(),
                fixture.block,
            )
            .await
            .expect("the V2 arm admits the shared Aerodrome volatile fixture");
        assert_eq!(
            ws.v2_reserves(pool_id),
            Some((
                U256::from(fixture.reserve0),
                U256::from(fixture.reserve1),
                fixture.block
            )),
            "the admission lands a reserve-pair entry"
        );

        // The registry the admission wrote through - the observed state, never
        // a second `BotState` holding params rebuilt from the same inputs.
        let admitted = ws.bot_state();
        let identity = admitted
            .pool_slice::<V2PoolIdentity>(pool_id)
            .expect("the admitted entry carries a V2 identity");
        let probe = admitted.probe_tracked_storage_slot(fixture.pool, U256::from(V2_RESERVES_SLOT));
        let has_aerodrome_identity = admitted
            .pool_slice::<AerodromeV2PoolIdentity>(pool_id)
            .is_some();
        let registered_pair = (identity.address, identity.token0, identity.token1);
        let registered = (identity.variant, identity.factory, identity.stable_swap);

        // The layout the SAME state owner serves once the address carries the
        // fixture's own identity: registered through the Aerodrome door with the
        // fixture's fields, so the truth side is the shared (builder-executed)
        // fixture rather than a restatement here.
        let mut truly_registered = BotState::new();
        truly_registered
            .register_aerodrome_pool(&RegisterAerodromeV2PoolParams {
                address: fixture.pool,
                token0: fixture.token0,
                token1: fixture.token1,
                factory: fixture.factory,
                variant: fixture.variant,
                stable: fixture.stable,
                fee: V2Fee::new(fixture.fee_numerator, fixture.fee_denominator)
                    .expect("the fixture's fee is a legal charged fraction"),
                token0_decimals: fixture.token0_decimals,
                token1_decimals: fixture.token1_decimals,
                reserve0: fixture.reserve0,
                reserve1: fixture.reserve1,
                update_block: fixture.block,
            })
            .expect("the Aerodrome door admits the same address");

        IdentityChain {
            fixture,
            registered_pair,
            registered,
            has_aerodrome_identity,
            slot: probe.as_ref().map(|probe| probe.kind),
            word: probe.map(|probe| probe.engine_word),
            pinned_slot: truly_registered
                .probe_tracked_storage_slot(fixture.pool, U256::from(V2_RESERVES_SLOT))
                .map(|probe| probe.kind),
        }
    }

    /// The directional fee pair the fixture's `getFee` answer maps onto: the
    /// charged fraction the factory reports, projected onto the retained
    /// fractions a V2 admission carries.
    fn fixture_fees(
        fixture: &aerodrome_volatile_fixture::AerodromeVolatileFixture,
    ) -> degenbot_core::fee::V2FeePair {
        let numerator =
            i64::try_from(fixture.fee_numerator).expect("the fixture fee fits an i64 column");
        let denominator =
            i64::try_from(fixture.fee_denominator).expect("the fixture denominator fits an i64");
        degenbot_core::fee::V2FeePair::from_discovered(
            Some(numerator),
            Some(numerator),
            Some(denominator),
        )
    }

    /// The red-side evidence: the whole identity chain, printed so nextest
    /// carries it in the failing run's output.
    #[expect(clippy::print_stdout)] // the measured identity chain is the evidence
    fn print_identity_chain(chain: &IdentityChain) {
        let fixture = chain.fixture;
        println!(
            "INV 676HC6 identity chain\n  \
             fixture (both probe sides): pool={:?} token0={:?} token1={:?}\n  \
             fixture identity (degenbot-bot/tests/aerodrome_v2_identity_truth.rs): variant={:?} factory={:?} stable={}\n  \
             V2 admission registered pair: address={:?} token0={:?} token1={:?}\n  \
             V2 admission registered identity: variant={:?} factory={:?} stable_swap={}\n  \
             V2 admission identity slice: V2PoolIdentity (an Aerodrome identity exists: {})\n  \
             V2 admission storage-view slot-8 layout: {:?} word={:?}\n  \
             fixture-identity storage-view slot-8 layout: {:?}",
            fixture.pool,
            fixture.token0,
            fixture.token1,
            fixture.variant,
            fixture.factory,
            fixture.stable,
            chain.registered_pair.0,
            chain.registered_pair.1,
            chain.registered_pair.2,
            chain.registered.0,
            chain.registered.1,
            chain.registered.2,
            chain.has_aerodrome_identity,
            chain.slot,
            chain.word,
            chain.pinned_slot,
        );
    }

    /// The fixture is the SAME pool on both sides of the probe edge, and it is a
    /// pair the shipped Base factory could deploy: the pool address is the clone
    /// derivation for its own token pair, not an arbitrary constant.
    fn assert_fixture_is_the_shipped_clone() {
        let fixture = aerodrome_volatile_fixture::aerodrome_volatile();
        assert_eq!(
            fixture.pool,
            aerodrome_volatile_fixture::POOL,
            "the fixture pool is the pinned clone address"
        );
        assert_eq!(
            fixture.token0,
            aerodrome_volatile_fixture::TOKEN0,
            "token0 is shared"
        );
        assert_eq!(
            fixture.token1,
            aerodrome_volatile_fixture::TOKEN1,
            "token1 is shared"
        );
        assert_eq!(
            fixture.factory,
            aerodrome_volatile_fixture::FACTORY,
            "the factory is the shipped Base Aerodrome PoolFactory"
        );
        assert_eq!(
            degenbot_uniswap::deployments::implementation_address(
                aerodrome_volatile_fixture::CHAIN_ID,
                fixture.factory
            ),
            Some(aerodrome_volatile_fixture::IMPLEMENTATION),
            "the fixture factory's shipped row names the clone implementation the pool was derived with"
        );
        assert_eq!(
            degenbot_uniswap::create2::compute_aerodrome_v2_address(
                degenbot_uniswap::deployments::resolve_deployer(
                    aerodrome_volatile_fixture::CHAIN_ID,
                    fixture.factory
                ),
                fixture.token0,
                fixture.token1,
                fixture.stable,
                aerodrome_volatile_fixture::IMPLEMENTATION,
            ),
            fixture.pool,
            "the fixture pool IS the clone address for its own token pair"
        );
    }

    /// Regression (INV-T3): the V2 admission carries the caller-resolved
    /// Aerodrome volatile identity into registration and serves no canonical
    /// Uniswap V2 slot-8 layout for it.
    #[tokio::test]
    async fn aerodrome_volatile_v2_admission_carries_the_true_identity() {
        assert_fixture_is_the_shipped_clone();
        let chain = observe_identity_chain().await;
        print_identity_chain(&chain);
        let fixture = chain.fixture;

        assert_eq!(
            chain.registered_pair,
            (fixture.pool, fixture.token0, fixture.token1),
            "the admitted entry names the fixture's own pool and token pair"
        );
        assert_eq!(
            chain.registered.0, fixture.variant,
            "the registered identity carries the fixture's variant"
        );
        assert_eq!(
            chain.registered.1, fixture.factory,
            "the registered identity carries the fixture's factory"
        );
        assert_eq!(
            chain.registered.2, fixture.stable,
            "the registered identity carries the fixture's stable flag"
        );
        assert_eq!(
            fixture.variant,
            DexVariant::AerodromeV2Volatile,
            "the fixture's pair is volatile"
        );
        assert_eq!(
            chain.slot, None,
            "no canonical V2 slot-8 layout is served for an Aerodrome pair"
        );
        assert_eq!(chain.word, None, "no V2 reserves word is fabricated");
        assert_eq!(
            chain.pinned_slot, None,
            "under the fixture identity the state owner serves no slot-8 layout"
        );
    }

    /// INVARIANT: the shared Aerodrome volatile fixture admitted through the V2
    /// lane carries the fixture's own identity and is not served the Uniswap V2
    /// slot-8 layout.
    #[tokio::test]
    async fn probe_aerodrome_volatile_v2_admission_identity_invariant() {
        assert_fixture_is_the_shipped_clone();
        let chain = observe_identity_chain().await;
        print_identity_chain(&chain);
        let fixture = chain.fixture;

        assert_eq!(
            chain.registered_pair,
            (fixture.pool, fixture.token0, fixture.token1),
            "the registered entry should name the fixture's own pool and token pair"
        );
        assert_eq!(
            chain.registered.0, fixture.variant,
            "the registered identity should carry the fixture's variant"
        );
        assert_eq!(
            chain.registered.1, fixture.factory,
            "the registered identity should carry the fixture's factory"
        );
        assert!(
            chain.slot.is_none(),
            "no canonical V2 slot-8 layout should be served for an Aerodrome pair"
        );
    }

    /// The explicit V3 door's chain read needs a provider; an RPC-less ingress
    /// declines loudly instead of inventing scalars.
    #[tokio::test]
    async fn at_head_v3_admission_without_a_provider_declines() {
        let ingress = PoolIngress::new(None, None);
        let mut ws = a_new_workspace();
        let err = ingress
            .admit(
                &mut ws,
                PoolAdmission::V3 {
                    identity: v3_identity(POOL),
                    state: V3State::Chain,
                    slot_layout: ConcentratedLiquiditySlotLayout::UniswapV3,
                    origin: AdmissionOrigin::Explicit,
                },
                VerifyLevel::default(),
                100,
            )
            .await
            .expect_err("a chain read without a provider must decline");
        assert_eq!(err, IngressDecline::ChainUnconfigured);
        assert_eq!(err.stage(), "admit-chain-unconfigured");
        assert_eq!(ws.pool_id_by_address(&POOL), None);
    }

    /// A V2 admission request with the discovered `fee_bips` charge in both
    /// directions.
    fn v2_admission(
        address: Address,
        reserve0: u128,
        reserve1: u128,
        fees: degenbot_core::fee::V2FeePair,
    ) -> PoolAdmission {
        // The token pair is the shared probe fixture's, so every V2 admission in
        // this module and the foreign builder target describe one pair.
        let fixture = aerodrome_volatile_fixture::aerodrome_volatile();
        PoolAdmission::V2 {
            identity: V2Identity {
                address,
                token0: fixture.token0,
                token1: fixture.token1,
                variant: fixture.variant,
                factory: fixture.factory,
                stable_swap: fixture.stable,
            },
            state: V2State {
                reserve0,
                reserve1,
                fees,
            },
        }
    }

    /// A validated directional fee pair charging `fee_bips` of 1,000,000.
    fn fee_pair(fee_bips: u64) -> degenbot_core::fee::V2FeePair {
        degenbot_core::fee::V2FeePair::from_discovered(
            Some(i64::try_from(fee_bips).unwrap()),
            Some(i64::try_from(fee_bips).unwrap()),
            Some(1_000_000),
        )
    }

    /// A verifier fake: counts calls and can fail on demand.
    struct FakeVerifier {
        calls: Arc<AtomicUsize>,
        fail: bool,
    }

    #[async_trait::async_trait]
    impl TickMapSampleVerifier for FakeVerifier {
        async fn verify(
            &self,
            _target: TickMapSampleTarget,
            _map: &RpcLiquidityMap,
            _block: u64,
        ) -> Result<(), String> {
            self.calls.fetch_add(1, Ordering::SeqCst);
            if self.fail {
                Err("on-chain mismatch".into())
            } else {
                Ok(())
            }
        }
    }

    /// The V3 identity every fixture admits.
    fn v3_identity(address: Address) -> V3Identity {
        V3Identity {
            address,
            token0: Address::new([0x02; 20]),
            token1: Address::new([0x03; 20]),
            fee: 3_000,
            tick_spacing: 60,
        }
    }

    /// The `slot0` scalars every V3 fixture carries.
    fn v3_state() -> V3State {
        V3State::Carried {
            sqrt_price_x96: U256::from(1u128) << 96,
            liquidity: 1_000_000,
            tick: 0,
        }
    }

    /// A V3 admission carrying its `slot0` scalars, without an overlay.
    fn v3_carried(address: Address) -> PoolAdmission {
        PoolAdmission::V3 {
            identity: v3_identity(address),
            state: v3_state(),
            slot_layout: ConcentratedLiquiditySlotLayout::UniswapV3,
            origin: AdmissionOrigin::Explicit,
        }
    }

    /// A replayed V3 admission carrying `overlay` as its crossed ticks.
    fn v3_replay(address: Address, overlay: HashMap<i32, TickInfo>) -> PoolAdmission {
        PoolAdmission::V3 {
            identity: v3_identity(address),
            state: v3_state(),
            slot_layout: ConcentratedLiquiditySlotLayout::UniswapV3,
            origin: AdmissionOrigin::Replay { overlay },
        }
    }

    /// An empty Db arm: an empty snapshot paired with its never-invoked
    /// backfill transport.
    fn empty_db() -> (DbArm, Arc<AtomicUsize>) {
        let fetches = Arc::new(AtomicUsize::new(0));
        let mut maps = HashMap::new();
        maps.insert(POOL, LiquidityMap::default());
        (
            DbArm::new(
                Arc::new(FakeDb {
                    maps,
                    fetches: Arc::clone(&fetches),
                    update_blocks: HashMap::new(),
                }),
                unused_source(),
            ),
            fetches,
        )
    }

    #[tokio::test]
    #[expect(clippy::items_after_statements, clippy::type_complexity)]
    async fn replay_overlay_is_merged_before_sample_verification() {
        let calls = Arc::new(AtomicUsize::new(0));
        let seen = Arc::new(Mutex::new(Vec::new()));
        struct RecordingVerifier {
            calls: Arc<AtomicUsize>,
            seen: Arc<Mutex<Vec<(HashMap<i32, TickInfo>, HashMap<i32, U256>, i32, u64)>>>,
        }
        #[async_trait::async_trait]
        impl TickMapSampleVerifier for RecordingVerifier {
            async fn verify(
                &self,
                _target: TickMapSampleTarget,
                map: &RpcLiquidityMap,
                block: u64,
            ) -> Result<(), String> {
                self.calls.fetch_add(1, Ordering::SeqCst);
                self.seen.lock().push((
                    map.ticks.clone(),
                    map.bitmaps.clone(),
                    map.tick_spacing,
                    block,
                ));
                Ok(())
            }
        }
        let mut maps = HashMap::new();
        maps.insert(POOL, map_with_tick(120));
        let db = Arc::new(FakeDb {
            maps,
            fetches: Arc::new(AtomicUsize::new(0)),
            update_blocks: HashMap::new(),
        });
        let mut ingress = PoolIngress::new(Some(arm(db)), None);
        ingress.set_verifier(Arc::new(RecordingVerifier {
            calls: Arc::clone(&calls),
            seen: Arc::clone(&seen),
        }));
        let mut ws = Workspace::new();
        let mut overlay = HashMap::new();
        overlay.insert(
            -60,
            TickInfo {
                liquidity_gross: U128::from(700u64),
                liquidity_net: 500,
                block: 100,
            },
        );
        overlay.insert(
            180,
            TickInfo {
                liquidity_gross: U128::from(2_000u64),
                liquidity_net: -1_000,
                block: 100,
            },
        );
        ingress
            .admit(&mut ws, v3_replay(POOL, overlay), VerifyLevel::Strict, 100)
            .await
            .expect("replay admission crosses the verifier");
        assert_eq!(calls.load(Ordering::SeqCst), 1);
        let (ticks, bitmaps, spacing, block) = seen.lock().as_slice()[0].clone();
        assert_eq!(bitmaps.get(&0), Some(&U256::from(12u8)));
        assert_eq!(
            bitmaps.get(&-1),
            Some(&(U256::from(1u8) << 255usize)),
            "negative compressed ticks use the signed word and non-negative bit"
        );
        assert_eq!(
            bitmaps.get(&7),
            Some(&U256::ZERO),
            "a word with no local row is still supplied so the verifier reads it"
        );
        assert_eq!(spacing, 60);
        assert_eq!(block, 100);
        assert!(ticks.contains_key(&120));
        assert_eq!(ticks[&-60].liquidity_gross, U128::from(700u64));
        assert_eq!(ticks[&180].liquidity_gross, U128::from(2_000u64));
    }

    #[tokio::test]
    async fn replay_anchor_off_skips_sampling_but_still_registers() {
        let (db, _) = empty_db();
        let calls = Arc::new(AtomicUsize::new(0));
        let mut ingress = PoolIngress::new(Some(db), None);
        ingress.set_verifier(Arc::new(FakeVerifier {
            calls: Arc::clone(&calls),
            fail: true,
        }));
        let mut ws = a_new_workspace();
        ingress
            .admit(
                &mut ws,
                v3_replay(POOL, HashMap::new()),
                VerifyLevel::Off,
                100,
            )
            .await
            .expect("Off admits the replay anchor without sampling");
        assert_eq!(calls.load(Ordering::SeqCst), 0);
    }

    #[tokio::test]
    async fn replay_anchor_bootstrap_resamples_when_freshness_advances() {
        let (db, _) = empty_db();
        let calls = Arc::new(AtomicUsize::new(0));
        let mut ingress = PoolIngress::new(Some(db), None);
        ingress.set_verifier(Arc::new(FakeVerifier {
            calls: Arc::clone(&calls),
            fail: false,
        }));
        ingress
            .admit(
                &mut a_new_workspace(),
                v3_replay(POOL, HashMap::new()),
                VerifyLevel::Bootstrap,
                100,
            )
            .await
            .expect("first replay anchor admits");
        ingress
            .admit(
                &mut a_new_workspace(),
                v3_replay(POOL, HashMap::new()),
                VerifyLevel::Bootstrap,
                101,
            )
            .await
            .expect("later replay anchor admits");
        assert_eq!(calls.load(Ordering::SeqCst), 2);
    }

    #[test]
    fn verify_level_defaults_to_bootstrap() {
        assert_eq!(VerifyLevel::default(), VerifyLevel::Bootstrap);
        assert_eq!(VerifyLevel::Strict.label(), "strict");
        assert_eq!(VerifyLevel::Bootstrap.label(), "bootstrap");
        assert_eq!(VerifyLevel::Off.label(), "off");
    }

    #[tokio::test]
    async fn bootstrap_verifies_the_first_admission_and_memoizes() {
        let (db, _) = empty_db();
        let calls = Arc::new(AtomicUsize::new(0));
        let mut ingress = PoolIngress::new(Some(db), None);
        ingress.set_verifier(Arc::new(FakeVerifier {
            calls: Arc::clone(&calls),
            fail: false,
        }));
        let mut ws = Workspace::new();
        ingress
            .admit(&mut ws, v3_carried(POOL), VerifyLevel::Bootstrap, 100)
            .await
            .expect("admits");
        assert_eq!(calls.load(Ordering::SeqCst), 1, "first admission verified");
        let _ = ingress
            .admit(&mut ws, v3_carried(POOL), VerifyLevel::Bootstrap, 101)
            .await;
        assert_eq!(
            calls.load(Ordering::SeqCst),
            2,
            "a later freshness block is sampled again"
        );
    }

    #[tokio::test]
    async fn strict_verifies_every_admission() {
        let (db, _) = empty_db();
        let calls = Arc::new(AtomicUsize::new(0));
        let mut ingress = PoolIngress::new(Some(db), None);
        ingress.set_verifier(Arc::new(FakeVerifier {
            calls: Arc::clone(&calls),
            fail: false,
        }));
        let mut ws = a_new_workspace();
        let _ = ingress
            .admit(&mut ws, v3_carried(POOL), VerifyLevel::Strict, 100)
            .await;
        let _ = ingress
            .admit(&mut ws, v3_carried(POOL), VerifyLevel::Strict, 101)
            .await;
        assert_eq!(calls.load(Ordering::SeqCst), 2, "Strict never memoizes");
    }

    #[tokio::test]
    async fn off_skips_sampling() {
        let (db, _) = empty_db();
        let calls = Arc::new(AtomicUsize::new(0));
        let mut ingress = PoolIngress::new(Some(db), None);
        ingress.set_verifier(Arc::new(FakeVerifier {
            calls: Arc::clone(&calls),
            fail: true,
        }));
        let mut ws = a_new_workspace();
        ingress
            .admit(&mut ws, v3_carried(POOL), VerifyLevel::Off, 100)
            .await
            .expect("Off admits without sampling even when the verifier would fail");
        assert_eq!(
            calls.load(Ordering::SeqCst),
            0,
            "Off never calls the verifier"
        );
    }

    /// Strict demands a chain sample of a Tracked map: an ingress built without
    /// a verifier must decline rather than answer the missing sample as a pass.
    #[tokio::test]
    async fn strict_without_verifier_declines_tracked_admission() {
        let (db, _) = empty_db();
        let ingress = PoolIngress::new(Some(db), None);
        let mut ws = a_new_workspace();
        let err = ingress
            .admit(&mut ws, v3_carried(POOL), VerifyLevel::Strict, 100)
            .await
            .expect_err("Strict must decline when no verifier is attached");
        assert_eq!(err, IngressDecline::VerifierUnconfigured);
        assert_eq!(err.stage(), "admit-verify-unconfigured");
        assert_eq!(
            ws.pool_id_by_address(&POOL),
            None,
            "a refused sample never registers the pool"
        );

        let v4 = v4_ingress(Some(tracked_v4_map()), 202);
        let err = v4
            .admit(
                &mut Workspace::new(),
                v4_admission(AdmissionOrigin::Explicit),
                VerifyLevel::Strict,
                202,
            )
            .await
            .expect_err("Strict V4 must decline when no verifier is attached");
        assert_eq!(err, IngressDecline::VerifierUnconfigured);
    }

    /// Bootstrap's first-admission sample is skipped on a verifier-less
    /// (Db-only) ingress; the stance stays the production RPC-less default.
    #[tokio::test]
    async fn bootstrap_without_verifier_admits_unsampled() {
        let (db, _) = empty_db();
        let ingress = PoolIngress::new(Some(db), None);
        let mut ws = a_new_workspace();
        let id = ingress
            .admit(&mut ws, v3_carried(POOL), VerifyLevel::Bootstrap, 100)
            .await
            .expect("Bootstrap admits a Db-only ingress without a verifier");
        assert_eq!(ws.pool_id_by_address(&POOL), Some(id));
    }

    /// Off documents that no chain sample is taken, so a missing verifier is
    /// not a refusal.
    #[tokio::test]
    async fn off_without_verifier_admits_unsampled() {
        let (db, _) = empty_db();
        let ingress = PoolIngress::new(Some(db), None);
        let mut ws = a_new_workspace();
        let id = ingress
            .admit(&mut ws, v3_carried(POOL), VerifyLevel::Off, 100)
            .await
            .expect("Off admits without a verifier");
        assert_eq!(ws.pool_id_by_address(&POOL), Some(id));
    }

    #[tokio::test]
    async fn internal_inconsistency_is_no_longer_an_intake_gate() {
        // The snapshot-internal bit<->row tautology is retired: an internally
        // inconsistent Tracked snapshot is no longer rejected at intake (its
        // consistency is schema/decode validation's job). The chain-truth gate
        // is the on-chain verifier ([`VerifyLevel`] sample), not this path.
        let fetches = Arc::new(AtomicUsize::new(0));
        let mut maps = HashMap::new();
        // Genuinely inconsistent row: liquidity_net exceeds liquidity_gross.
        let mut tick_data = HashMap::new();
        tick_data.insert(
            120,
            LiquidityAtTick {
                liquidity_gross: U256::from(100u64),
                liquidity_net: 500,
            },
        );
        maps.insert(POOL, LiquidityMap { tick_data });
        let db = Arc::new(FakeDb {
            maps,
            fetches: Arc::clone(&fetches),
            update_blocks: HashMap::new(),
        });
        let ingress = PoolIngress::new(Some(arm(db)), None);
        let mut ws = a_new_workspace();
        ingress
            .admit(&mut ws, v3_carried(POOL), VerifyLevel::Off, 100)
            .await
            .expect("an internally inconsistent snapshot stages without a chain-truth refusal");
    }

    #[tokio::test]
    async fn a_failed_sample_is_a_loud_verify_decline() {
        let (db, _) = empty_db();
        let calls = Arc::new(AtomicUsize::new(0));
        let mut ingress = PoolIngress::new(Some(db), None);
        ingress.set_verifier(Arc::new(FakeVerifier {
            calls: Arc::clone(&calls),
            fail: true,
        }));
        let mut ws = a_new_workspace();
        let err = ingress
            .admit(&mut ws, v3_carried(POOL), VerifyLevel::Strict, 100)
            .await
            .expect_err("a mismatch must decline, not fall back");
        assert_eq!(err.stage(), "admit-verify");
        assert!(err.detail().contains("mismatch"));
    }

    /// A backfill source fake: records requested ranges and returns a fixed
    /// event list.
    struct FakeLogSource {
        events: Vec<LiquidityDelta>,
        calls: Arc<AtomicUsize>,
        ranges: Arc<Mutex<Vec<(Address, u64, u64)>>>,
    }

    impl LiquidityLogSource for FakeLogSource {
        fn fetch_v3_liquidity_events(
            &self,
            pool_address: Address,
            from_block: u64,
            to_block: u64,
        ) -> Result<Vec<LiquidityDelta>, String> {
            self.calls.fetch_add(1, Ordering::SeqCst);
            self.ranges
                .lock()
                .push((pool_address, from_block, to_block));
            Ok(self.events.clone())
        }

        fn fetch_v4_liquidity_events(
            &self,
            _manager: Address,
            _pool_id: B256,
            _from_block: u64,
            _to_block: u64,
        ) -> Result<Vec<LiquidityDelta>, String> {
            Err("unexpected V4 fetch".into())
        }
    }

    /// A witness fake recording every backfill event.
    #[derive(Default)]
    struct FakeWitness {
        backfills: Mutex<Vec<(TickMapPoolIdentity, u64, u64, usize)>>,
    }

    impl IngressWitness for FakeWitness {
        fn db_backfill(
            &self,
            identity: TickMapPoolIdentity,
            from_block: u64,
            to_block: u64,
            events: usize,
        ) {
            self.backfills
                .lock()
                .push((identity, from_block, to_block, events));
        }
    }

    /// A Db map contributed at `update_block`.
    fn staged_db_with_window(update_block: i64) -> (Arc<FakeDb>, Arc<AtomicUsize>) {
        let fetches = Arc::new(AtomicUsize::new(0));
        let mut maps = HashMap::new();
        maps.insert(POOL, map_with_tick(120));
        let mut update_blocks = HashMap::new();
        update_blocks.insert(POOL, update_block);
        let db = Arc::new(FakeDb {
            maps,
            fetches: Arc::clone(&fetches),
            update_blocks,
        });
        (db, fetches)
    }

    fn mint_source(calls: &Arc<AtomicUsize>) -> Arc<FakeLogSource> {
        Arc::new(FakeLogSource {
            events: vec![LiquidityDelta::range(
                ChainPosition::at_log(101, 0),
                120,
                180,
                I256::try_from(1_000u64).unwrap(),
            )],
            calls: Arc::clone(calls),
            ranges: Arc::new(Mutex::new(Vec::new())),
        })
    }

    #[test]
    fn window_backfill_advances_the_staged_map_to_head() {
        let (db, _) = staged_db_with_window(100);
        let source_calls = Arc::new(AtomicUsize::new(0));
        let witness = Arc::new(FakeWitness::default());
        let mut ingress = PoolIngress::new(Some(DbArm::new(db, mint_source(&source_calls))), None);
        ingress.set_witness(Arc::clone(&witness) as Arc<dyn IngressWitness>);

        let seed = ingress.stage_v3_tick_map(POOL, 0, 60, 102).expect("stages");
        assert_eq!(seed.source, TickMapSource::Db);
        assert_eq!(seed.coverage, PoolTickCoverage::Tracked);
        assert_eq!(seed.seed_block, 102, "the seed is stamped at head");
        let lower = seed.ticks.get(&120).expect("lower tick");
        assert_eq!(lower.liquidity_gross, U128::from(2_000u64));
        assert_eq!(lower.liquidity_net, 1_500);
        let upper = seed.ticks.get(&180).expect("upper tick");
        assert_eq!(upper.liquidity_gross, U128::from(1_000u64));
        assert_eq!(upper.liquidity_net, -1_000);

        assert_eq!(
            source_calls.load(Ordering::SeqCst),
            1,
            "one fetch per block"
        );
        assert_eq!(
            witness.backfills.lock().as_slice(),
            &[(TickMapPoolIdentity::V3(POOL), 101, 102, 1)],
            "the window is witnessed"
        );

        // The second admission in the same block reuses the memoized map but
        // re-witnesses the window (per-admission, not per-block).
        let _ = ingress.stage_v3_tick_map(POOL, 0, 60, 102).expect("stages");
        assert_eq!(source_calls.load(Ordering::SeqCst), 1, "memoized");
        assert_eq!(
            witness.backfills.lock().len(),
            2,
            "one witness per admission"
        );
    }

    #[test]
    fn head_fresh_db_stages_without_a_backfill_fetch() {
        let (db, _) = staged_db_with_window(100);
        let source_calls = Arc::new(AtomicUsize::new(0));
        let witness = Arc::new(FakeWitness::default());
        let mut ingress = PoolIngress::new(Some(DbArm::new(db, mint_source(&source_calls))), None);
        ingress.set_witness(Arc::clone(&witness) as Arc<dyn IngressWitness>);

        let seed = ingress.stage_v3_tick_map(POOL, 0, 60, 100).expect("stages");
        assert_eq!(seed.source, TickMapSource::Db);
        assert_eq!(seed.seed_block, 100);
        assert_eq!(
            source_calls.load(Ordering::SeqCst),
            0,
            "window 0 never fetches logs"
        );
        assert!(witness.backfills.lock().is_empty());
    }

    /// There is no window cap: a Db map whose ledger sits far behind head is
    /// still advanced to head by its decoded events rather than deferred.
    #[test]
    fn a_window_far_past_the_old_cap_still_backfills_to_head() {
        let (db, _) = staged_db_with_window(1);
        let source_calls = Arc::new(AtomicUsize::new(0));
        let witness = Arc::new(FakeWitness::default());
        let mut ingress = PoolIngress::new(Some(DbArm::new(db, mint_source(&source_calls))), None);
        ingress.set_witness(Arc::clone(&witness) as Arc<dyn IngressWitness>);

        let seed = ingress
            .stage_v3_tick_map(POOL, 0, 60, 100_000)
            .expect("stages");
        assert_eq!(seed.source, TickMapSource::Db, "no cap defers to Chain");
        assert_eq!(seed.seed_block, 100_000, "the seed is stamped at head");
        assert_eq!(
            source_calls.load(Ordering::SeqCst),
            1,
            "a ~100k-block window is fetched, not deferred"
        );
        assert_eq!(
            witness.backfills.lock().as_slice(),
            &[(TickMapPoolIdentity::V3(POOL), 2, 100_000, 1)],
            "the whole window is witnessed"
        );
    }

    struct FakeV4Db {
        map: Option<LiquidityMap>,
        update_block: i64,
    }

    /// A V4 ingress whose Db arm serves `map` stamped at `update_block`.
    fn v4_ingress(map: Option<LiquidityMap>, update_block: i64) -> PoolIngress {
        PoolIngress::new(
            Some(DbArm::new(
                Arc::new(FakeV4Db { map, update_block }),
                Arc::new(FakeV4Source {
                    calls: Arc::new(Mutex::new(Vec::new())),
                }),
            )),
            None,
        )
    }

    impl TickMapDb for FakeV4Db {
        fn fetch_liquidity_map(
            &self,
            _pool_address: Address,
        ) -> Result<Option<LiquidityMap>, DbError> {
            Ok(None)
        }

        fn fetch_liquidity_map_v4(
            &self,
            pool_manager: Address,
            pool_id: B256,
        ) -> Result<Option<LiquidityMap>, DbError> {
            if pool_manager != V4_MANAGER || pool_id != V4_POOL_ID {
                return Err(DbError::Decode("unexpected V4 Db identity".into()));
            }
            Ok(self.map.clone())
        }

        fn fetch_newest_update_block(
            &self,
            _chain: i64,
            _family: ExchangeFamily,
        ) -> Result<Option<i64>, DbError> {
            Ok(None)
        }

        fn fetch_liquidity_update_block(
            &self,
            _pool_address: Address,
        ) -> Result<Option<i64>, DbError> {
            Ok(None)
        }

        fn fetch_liquidity_update_block_v4(
            &self,
            _pool_manager: Address,
            _pool_id: B256,
        ) -> Result<Option<i64>, DbError> {
            Ok(Some(self.update_block))
        }
    }

    type V4SourceCalls = Arc<Mutex<Vec<(Address, B256, u64, u64)>>>;

    struct FakeV4Source {
        calls: V4SourceCalls,
    }

    impl LiquidityLogSource for FakeV4Source {
        fn fetch_v3_liquidity_events(
            &self,
            _pool: Address,
            _from: u64,
            _to: u64,
        ) -> Result<Vec<LiquidityDelta>, String> {
            Err("unexpected V3 fetch".into())
        }

        fn fetch_v4_liquidity_events(
            &self,
            manager: Address,
            pool_id: B256,
            from: u64,
            to: u64,
        ) -> Result<Vec<LiquidityDelta>, String> {
            self.calls.lock().push((manager, pool_id, from, to));
            Ok(vec![
                LiquidityDelta::range(
                    ChainPosition::at_log(201, 0),
                    -10,
                    10,
                    I256::try_from(500_i64).unwrap(),
                ),
                LiquidityDelta::range(
                    ChainPosition::at_log(202, 0),
                    -10,
                    10,
                    -I256::try_from(200_i64).unwrap(),
                ),
            ])
        }
    }

    struct FailingV4Source;

    impl LiquidityLogSource for FailingV4Source {
        fn fetch_v3_liquidity_events(
            &self,
            _pool: Address,
            _from: u64,
            _to: u64,
        ) -> Result<Vec<LiquidityDelta>, String> {
            Err("unexpected V3 fetch".into())
        }

        fn fetch_v4_liquidity_events(
            &self,
            _manager: Address,
            _pool_id: B256,
            _from: u64,
            _to: u64,
        ) -> Result<Vec<LiquidityDelta>, String> {
            Err("archive node unavailable".into())
        }
    }

    const V4_MANAGER: Address = Address::new([0x44; 20]);
    const V4_POOL_ID: B256 = B256::new([0x55; 32]);

    /// The V4 identity every fixture admits.
    fn v4_identity() -> V4Identity {
        V4Identity {
            manager: V4_MANAGER,
            state_view: Some(Address::new([0x77; 20])),
            pool_id: V4_POOL_ID,
            token0: Address::new([0x02; 20]),
            token1: Address::new([0x03; 20]),
            fee: 500,
            tick_spacing: 10,
            hooks: Address::ZERO,
        }
    }

    /// A V4 admission; `origin` decides whether a replay overlay merges.
    fn v4_admission(origin: AdmissionOrigin) -> PoolAdmission {
        PoolAdmission::V4 {
            identity: v4_identity(),
            state: V4State {
                sqrt_price_x96: U256::from(1_u128) << 96,
                liquidity: 1_000_000,
                tick: 0,
            },
            origin,
        }
    }

    fn tracked_v4_map() -> LiquidityMap {
        LiquidityMap {
            tick_data: HashMap::from([(
                120,
                LiquidityAtTick {
                    liquidity_gross: U256::from(1_000_u64),
                    liquidity_net: 1_000,
                },
            )]),
        }
    }

    #[tokio::test]
    async fn v4_backfill_and_verifier_failures_are_typed_refusals() {
        let stale_db = || {
            Arc::new(FakeV4Db {
                map: Some(LiquidityMap {
                    tick_data: HashMap::from([(
                        -10,
                        LiquidityAtTick {
                            liquidity_gross: U256::from(1_000_u64),
                            liquidity_net: 1_000,
                        },
                    )]),
                }),
                update_block: 200,
            })
        };
        let backfill = PoolIngress::new(
            Some(DbArm::new(stale_db(), Arc::new(FailingV4Source))),
            None,
        );
        let err = backfill
            .admit(
                &mut Workspace::new(),
                v4_admission(AdmissionOrigin::Explicit),
                VerifyLevel::Off,
                202,
            )
            .await
            .expect_err("backfill failure is loud");
        assert!(matches!(err, IngressDecline::Db(detail) if detail.contains("archive node")));

        let mut verifier = v4_ingress(Some(tracked_v4_map()), 202);
        verifier.set_verifier(Arc::new(FakeVerifier {
            calls: Arc::new(AtomicUsize::new(0)),
            fail: true,
        }));
        let err = verifier
            .admit(
                &mut Workspace::new(),
                v4_admission(AdmissionOrigin::Explicit),
                VerifyLevel::Strict,
                202,
            )
            .await
            .expect_err("verification failure is loud");
        assert!(matches!(err, IngressDecline::Verify(detail) if detail.contains("mismatch")));
    }

    #[tokio::test]
    async fn v4_replay_overlay_updates_real_spacing_bitmap_before_pool_manager_verification() {
        struct RecordingVerifier {
            seen: Arc<Mutex<Option<(TickMapSampleTarget, RpcLiquidityMap)>>>,
        }
        #[async_trait::async_trait]
        impl TickMapSampleVerifier for RecordingVerifier {
            async fn verify(
                &self,
                target: TickMapSampleTarget,
                map: &RpcLiquidityMap,
                _block: u64,
            ) -> Result<(), String> {
                *self.seen.lock() = Some((target, map.clone()));
                Ok(())
            }
        }

        let db = Arc::new(FakeV4Db {
            map: Some(tracked_v4_map()),
            update_block: 202,
        });
        let seen = Arc::new(Mutex::new(None));
        let mut ingress = PoolIngress::new(
            Some(DbArm::new(
                db,
                Arc::new(FakeV4Source {
                    calls: Arc::new(Mutex::new(Vec::new())),
                }),
            )),
            None,
        );
        ingress.set_verifier(Arc::new(RecordingVerifier {
            seen: Arc::clone(&seen),
        }));
        let mut overlay = HashMap::new();
        overlay.insert(
            -10,
            TickInfo {
                liquidity_gross: U128::from(500_u64),
                liquidity_net: 500,
                block: 202,
            },
        );
        overlay.insert(
            130,
            TickInfo {
                liquidity_gross: U128::from(700_u64),
                liquidity_net: -700,
                block: 202,
            },
        );
        ingress
            .admit(
                &mut Workspace::new(),
                v4_admission(AdmissionOrigin::Replay { overlay }),
                VerifyLevel::Strict,
                202,
            )
            .await
            .expect("V4 replay crosses the shared sample seam");

        let (target, map) = seen.lock().clone().expect("verifier observed final map");
        assert_eq!(
            target,
            TickMapSampleTarget::V4 {
                manager: V4_MANAGER,
                pool_id: V4_POOL_ID,
            }
        );
        assert_eq!(map.tick_spacing, 10);
        assert_eq!(
            map.bitmaps[&0],
            (U256::from(1_u8) << 12) | (U256::from(1_u8) << 13)
        );
        assert_eq!(map.bitmaps[&-1], U256::from(1_u8) << 255);
        assert!(map.ticks.contains_key(&-10));
        assert!(map.ticks.contains_key(&130));
    }

    #[tokio::test]
    async fn v4_strict_bootstrap_off_and_sparse_follow_the_shared_policy() {
        let strict_calls = Arc::new(AtomicUsize::new(0));
        let mut strict = v4_ingress(Some(tracked_v4_map()), 202);
        strict.set_verifier(Arc::new(FakeVerifier {
            calls: Arc::clone(&strict_calls),
            fail: false,
        }));
        strict
            .admit(
                &mut Workspace::new(),
                v4_admission(AdmissionOrigin::Explicit),
                VerifyLevel::Strict,
                202,
            )
            .await
            .unwrap();
        strict
            .admit(
                &mut Workspace::new(),
                v4_admission(AdmissionOrigin::Explicit),
                VerifyLevel::Strict,
                202,
            )
            .await
            .unwrap();
        assert_eq!(strict_calls.load(Ordering::SeqCst), 2);

        let bootstrap_calls = Arc::new(AtomicUsize::new(0));
        let mut bootstrap = v4_ingress(Some(tracked_v4_map()), 202);
        bootstrap.set_verifier(Arc::new(FakeVerifier {
            calls: Arc::clone(&bootstrap_calls),
            fail: false,
        }));
        bootstrap
            .admit(
                &mut Workspace::new(),
                v4_admission(AdmissionOrigin::Explicit),
                VerifyLevel::Bootstrap,
                202,
            )
            .await
            .unwrap();
        bootstrap
            .admit(
                &mut Workspace::new(),
                v4_admission(AdmissionOrigin::Explicit),
                VerifyLevel::Bootstrap,
                202,
            )
            .await
            .unwrap();
        assert_eq!(bootstrap_calls.load(Ordering::SeqCst), 1);

        let off_calls = Arc::new(AtomicUsize::new(0));
        let mut off = v4_ingress(Some(tracked_v4_map()), 202);
        off.set_verifier(Arc::new(FakeVerifier {
            calls: Arc::clone(&off_calls),
            fail: true,
        }));
        off.admit(
            &mut Workspace::new(),
            v4_admission(AdmissionOrigin::Explicit),
            VerifyLevel::Off,
            202,
        )
        .await
        .unwrap();
        assert_eq!(off_calls.load(Ordering::SeqCst), 0);

        let sparse_calls = Arc::new(AtomicUsize::new(0));
        let mut sparse = v4_ingress(None, 202);
        sparse.set_verifier(Arc::new(FakeVerifier {
            calls: Arc::clone(&sparse_calls),
            fail: true,
        }));
        let err = sparse
            .admit(
                &mut Workspace::new(),
                v4_admission(AdmissionOrigin::Explicit),
                VerifyLevel::Strict,
                202,
            )
            .await
            .expect_err("an empty Sparse map is refused at admission");
        assert_eq!(err, IngressDecline::SparseTickMapEmpty);
        assert_eq!(sparse_calls.load(Ordering::SeqCst), 0);
    }

    #[test]
    fn v4_db_to_head_map_equals_existing_db_updater_compute_result() {
        let fx = crate::tick_map_fixture::tests::SeededDb::empty();
        {
            let conn = fx.writer.lock();
            conn.execute_batch(&format!(
                "PRAGMA foreign_keys=OFF;
                 INSERT INTO exchanges (id, chain_id, name, active, factory) VALUES
                    (1, 1, 'uniswap_v4', 1, '{V4_MANAGER}');
                 INSERT INTO pool_managers
                    (id, address, chain, kind, state_view, exchange_id)
                 VALUES (1, '{V4_MANAGER}', 1, 'uniswap_v4', NULL, 1);
                 INSERT INTO managed_pools (id, kind, manager_id)
                 VALUES (902, 'uniswap_v4', 1);
                 INSERT INTO uniswap_v4_pools
                    (managed_pool_id, pool_hash, hooks, currency0_id, currency1_id,
                     fee_currency0, fee_currency1, fee_denominator, tick_spacing,
                     liquidity_update_block)
                 VALUES (902, '{V4_POOL_ID}', '{}', 1, 2, 500, 500, 1000000, 10, 200);",
                Address::ZERO.to_checksum(None),
            ))
            .unwrap();
        }
        let mut ticks = HashMap::new();
        ticks.insert(
            -10,
            ApplyLiquidityAtTick {
                liquidity_net: 1_000,
                liquidity_gross: U128::from(1_000_u64),
                block: 0,
            },
        );
        fx.writer
            .upsert_v4_liquidity_positions(902, &ticks)
            .unwrap();
        let events = vec![
            LiquidityDelta::range(
                ChainPosition::at_log(201, 0),
                -10,
                10,
                I256::try_from(500_i64).unwrap(),
            ),
            LiquidityDelta::range(
                ChainPosition::at_log(202, 0),
                -10,
                10,
                -I256::try_from(200_i64).unwrap(),
            ),
        ];
        let conn = fx.writer.lock();
        let expected = FixtureDb::compute_v4_liquidity_update_on_conn(
            &conn,
            &V4_POOL_ID.to_string(),
            1,
            &events,
        )
        .unwrap()
        .expect("seeded managed pool computes");
        drop(conn);

        // The Db arm reads the seeded rows through one tracked holder of a
        // frozen cut: the same seam the host wraps as `HeldTickMaps`.
        let maps = fx.tick_maps();
        let ingress = PoolIngress::new(
            Some(DbArm::new(
                Arc::new(maps.seam),
                Arc::new(FakeV4Source {
                    calls: Arc::new(Mutex::new(Vec::new())),
                }),
            )),
            None,
        );
        let actual = ingress
            .stage_v4_tick_map(V4_MANAGER, V4_POOL_ID, 0, 10, 202)
            .expect("stages through PoolIngress");

        assert_eq!(actual.ticks.len(), expected.tick_data.len());
        for (tick, expected_tick) in expected.tick_data {
            let actual_tick = actual.ticks.get(&tick).expect("tick row");
            assert_eq!(actual_tick.liquidity_gross, expected_tick.liquidity_gross);
            assert_eq!(actual_tick.liquidity_net, expected_tick.liquidity_net);
        }
    }

    #[test]
    fn v4_db_to_head_seed_matches_existing_updater_math_with_full_provenance() {
        let db = Arc::new(FakeV4Db {
            map: Some(LiquidityMap {
                tick_data: HashMap::from([(
                    -10,
                    LiquidityAtTick {
                        liquidity_gross: U256::from(1_000_u64),
                        liquidity_net: 1_000,
                    },
                )]),
            }),
            update_block: 200,
        });
        let calls = Arc::new(Mutex::new(Vec::new()));
        let ingress = PoolIngress::new(
            Some(DbArm::new(
                db,
                Arc::new(FakeV4Source {
                    calls: Arc::clone(&calls),
                }),
            )),
            None,
        );

        let seed = ingress
            .stage_v4_tick_map(V4_MANAGER, V4_POOL_ID, 0, 10, 202)
            .expect("V4 Db map advances to head");

        assert_eq!(seed.source, TickMapSource::Db);
        assert_eq!(seed.coverage, PoolTickCoverage::Tracked);
        assert_eq!(
            seed.identity,
            TickMapPoolIdentity::V4 {
                manager: V4_MANAGER,
                pool_id: V4_POOL_ID,
            }
        );
        assert_eq!(seed.source_block, Some(200));
        assert_eq!(seed.seed_block, 202);
        assert_eq!(seed.ticks[&-10].liquidity_gross, U128::from(1_300_u64));
        assert_eq!(seed.ticks[&-10].liquidity_net, 1_300);
        assert_eq!(seed.ticks[&10].liquidity_gross, U128::from(300_u64));
        assert_eq!(seed.ticks[&10].liquidity_net, -300);
        assert_eq!(
            calls.lock().as_slice(),
            &[(V4_MANAGER, V4_POOL_ID, 201, 202)]
        );
    }

    fn a_new_workspace() -> Workspace {
        Workspace::new()
    }
}
