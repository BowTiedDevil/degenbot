//! The engine's cross-block warm cache.
//!
//! Only immutable rows are cached — contract `AccountInfo` (existence + code
//! hash; EOA rows never: their nonce/balance mutate every block) and `Bytecode`
//! keyed by code hash — while storage and block hashes forward untouched. The
//! TTL is a safety net, not the primary correctness mechanism: in the bot's
//! domain every cached contract is immutable.
//!
//! evm2's `CacheDB` composes over the mutable `Database` trait (objectified as
//! `DynDatabase`), so this cache implements `Database`; the `RwLock` provides
//! the interior mutability.
//!
//! The lab counters (`sim::sim_metrics`) live on this seam: every call reaching
//! the fallback is BY DEFINITION a `CacheDB` miss, so the forward is the cold
//! fetch. A fresh entry served here is the cross-block reuse signal, and the
//! latency split separates an in-process serve from an RPC-reached one.

use alloy::primitives::map::{AddressHashMap, B256HashMap};
use alloy::primitives::{Address, B256, KECCAK256_EMPTY};
use parking_lot::{Mutex, RwLock};
use std::sync::Arc;
use std::time::{Duration, Instant};

use degenbot_rpc::provider::AlloyProvider;

use ::evm2::bytecode::Bytecode;
use ::evm2::evm::{AccountInfo, Database};
use ::evm2::interpreter::Word;

use crate::sim::evm2::bal_heads::BalHeadPipeline;
use crate::sim::evm2::delta_snapshot::{BalHeadDriver, DeltaHub, Retention, DEFAULT_MAX_DEPTH};
use crate::sim::evm2::hook_slots::HookSlotStore;
use crate::sim::hot_slots::HotSlotStore;
use crate::sim::sim_metrics;
use crate::sim::storage_memo::{ReadAnchor, StorageMemo, StorageMemoCache};

/// The default per-entry TTL in blocks (≈ 1 day of mainnet blocks). A safety
/// net, not the primary correctness mechanism: in the bot's domain every cached
/// contract is immutable.
pub const WARM_CODE_CACHE_TTL_BLOCKS: u64 = 10_000;

/// The development opt-in that lets the dispatch fan-out read candidate storage
/// through a BAL delta generation
/// ([`BalHeadDriver`](crate::sim::evm2::delta_snapshot::BalHeadDriver)) instead
/// of the per-anchor [`StorageMemo`] plus the path/hot/hook prefetch lane.
///
/// # What the flag selects, and what it never changes
///
/// OFF (the default, and the shipped posture) is the legacy path unchanged: the
/// per-anchor memo, the ONE prefetch batch, and the same telemetry. NO BAL is
/// requested at all — the session installs no driver, so there is no code path
/// that could issue one.
///
/// ON asks the session's one [`BalHeadDriver`] what the fan-out's exact solve
/// anchor answers — the identity arrived with the work item, so the selection
/// reads no header. The driver holds the session's delta cache, so every
/// fan-out at that exact head shares ONE generation and repeats no BAL work.
/// The head's
/// relevance set is the session's
/// ([`path_relevance_addresses`](crate::sim::prefetch::path_relevance_addresses)
/// over the registered paths and the settlement identities) and its retention is
/// [`Retention::IdleBlocks(8)`](crate::sim::evm2::delta_snapshot::Retention) —
/// the measured policy, FIXED, and not an operator knob: an entry candidates have
/// not READ for eight blocks stops being served, an overwrite by the BAL list
/// does not refresh that clock while a candidate read does, and a read of an
/// expired entry takes the ordinary dynamic fallback — the exact anchor's
/// CURRENT word through that generation's read hub, never a stale parent value.
/// A lagging caller holding an older generation keeps its own clock and view, so
/// one head's clock never expires anything out of another's. A head that
/// settled READY answers candidate storage through its `DeltaHub` (a
/// [`StorageView`](super::storage_view::StorageView)) and pays no prefetch
/// batch; a fan-out at the exact head whose preparation is genuinely in flight
/// joins that head's existing preparation and waits for its terminal result (a
/// settle, a provider failure, a supersession, or the preparation's
/// abandonment — never a wall clock), then re-reads the exact anchor. Every
/// real terminal cold outcome — an abandoned preparation (`abandoned`),
/// superseded, unreadable (unsupported endpoint, malformed list),
/// lineage-refused, or never delivered at all (the head edge never saw it) —
/// takes the legacy memo + prefetch lane with the reason reported, and serves
/// no parent value on that fallback.
///
/// The fan-out never generates BAL work. The session's canonical-head pipeline
/// ([`BalHeadPipeline`]) delivers, prepares and applies every accepted head on
/// the block pump's header edge — off every fan-out's critical path. A fan-out
/// at a head that is still preparing does not manufacture that work either: it
/// waits on the pipeline's existing preparation through the driver's per-head
/// completion notification, so the head settles exactly once however many
/// fan-outs arrive while it is in flight.
///
/// # Enabling it, and the metrics that say what happened
///
/// The flag rides the session's warm-cache owner, so a session opts in at ONE
/// construction site: [`WarmCodeCacheInner::shared_with_delta_dispatch`] (or
/// [`WarmCodeCacheInner::shared_with_hook_slots_and_delta_dispatch`] where the
/// owner also installs the durable hook store). There is no retention knob and
/// no second switch: the driver is built at
/// [`DeltaDispatchConfig::DEVELOPMENT_IDLE_BLOCKS`] idle blocks and
/// [`DEFAULT_MAX_DEPTH`](crate::sim::evm2::delta_snapshot::DEFAULT_MAX_DEPTH)
/// folds. The idle window is what stops a session's carried values being
/// retained forever, and its price is visible in the sizes: `held` (identities
/// the chain holds) falls only at a compaction fold — every `max_depth + 1`
/// links — so expired-but-undropped entries are bounded by the fold horizon and
/// the held memory shrinks there, not at the instant an entry expires.
///
/// The operator-facing switch is the typed `simulation.delta_dispatch`
/// (`DEGENBOT_DELTA_DISPATCH`) key, default OFF. Both production owners read it
/// ONCE at construction: the PyO3 engine's session owner installs the hook
/// store and this config on one cache, and the pure-Rust `MarketContext` owner
/// installs the config on its own. Nothing re-reads the flag per fan-out, and a
/// test-built cache ([`WarmCodeCacheInner::shared_default`]) stays OFF.
///
/// ON requires a working EIP-7928 endpoint: the batch executor's construction
/// probes the CURRENT canonical head's block access list and fully decodes it
/// ([`probe_bal_capability`](crate::sim::evm2::bal_capability::probe_bal_capability))
/// BEFORE it arms the pipeline, so an endpoint that serves neither official
/// method, answers a list this build cannot decode, or cannot report its
/// canonical head lineage refuses construction instead of letting every head
/// collapse to the legacy lane. OFF issues no probe, no header read, and no BAL
/// request.
///
/// Every opt-in fan-out reports its selection on
/// `degenbot.dispatch.storage{mode,reason}` — `mode` is `delta` or `legacy`,
/// and `reason` is the closed cold set (`abandoned`, `superseded`,
/// `undelivered`, `lineage-refused`, `bal-unreadable`, `settled`,
/// `lineage-unreadable`, `runtime-unavailable`) or `none`. `abandoned` means the head's preparation
/// ended without reaching a BAL verdict — or none ever claimed it — and the
/// fan-out used the legacy lane. A head whose preparation is genuinely in
/// flight is never a fallback label: a fan-out at that exact head waits for
/// the preparation's own terminal result instead. A ready delta fan-out also
/// leaves `degenbot.storage.prefetch` untouched (it dispatches no batch),
/// which is what makes the two lanes distinguishable from a scrape while the
/// flag is on.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct DeltaDispatchConfig;

impl DeltaDispatchConfig {
    /// The idle window, in blocks, the development opt-in's delta generations
    /// use: an entry no candidate has READ for this many blocks stops being
    /// served and a read of it falls back dynamically to the exact anchor's
    /// current word.
    ///
    /// Fixed, measured, and deliberately NOT an operator knob. Eight is the
    /// largest idle window the retention and round-coalesced replay probes
    /// exercise (`tests/bal_retention.rs`, `tests/bal_delta_rounds.rs`); a
    /// smaller window converted the same or more reads for fewer saved entries,
    /// and nothing larger is measured. The library default stays
    /// [`Retention::Unbounded`](crate::sim::evm2::delta_snapshot::Retention) for
    /// any caller constructing its own cache or driver.
    pub const DEVELOPMENT_IDLE_BLOCKS: u64 = 8;

    /// The development opt-in.
    #[must_use]
    pub const fn development() -> Self {
        Self
    }
}

/// The storage representation one fan-out reads its candidates through.
pub enum FanOutStorage {
    /// The legacy per-anchor memo plus the path/hot/hook prefetch lane — the
    /// default, and the fallback for every head that did not settle ready.
    Legacy,
    /// A ready BAL delta generation at the fan-out's exact anchor.
    Delta(Arc<DeltaHub>),
}

/// Why a fan-out's storage selection resolved the way it did — the closed label
/// set the diagnostic line and the metric labels share.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum StorageSelectionOutcome {
    /// The opt-in is off: the legacy path, and no BAL request was made.
    Disabled,
    /// The exact head settled ready: the delta generation answers.
    Ready,
    /// The exact head did not settle ready (settled cold, or its preparation
    /// was abandoned); the legacy lane answers and the label says why. The
    /// typed `HeadCold` is the one source of the label (never a copied string).
    Cold(crate::sim::evm2::head_lifecycle::HeadCold),
    /// The head's lineage could not be read, so no head was delivered.
    LineageUnreadable,
    /// The opt-in is ON, but no ambient runtime could drive the selection, so no
    /// head could answer. A different observation from
    /// [`Self::LineageUnreadable`] (a head `eth_getBlockByNumber` refused) and
    /// from [`Self::Disabled`] (no opt-in at all): nothing was read here, and the
    /// label must not claim otherwise.
    RuntimeUnavailable,
}

impl StorageSelectionOutcome {
    /// Which path this fan-out reads through (`delta` / `legacy`).
    #[must_use]
    pub const fn mode(&self) -> &'static str {
        match self {
            Self::Ready => "delta",
            Self::Disabled | Self::Cold(_) | Self::LineageUnreadable | Self::RuntimeUnavailable => {
                "legacy"
            }
        }
    }

    /// The reason label a legacy fallback reports, and `None` when no fallback
    /// happened.
    #[must_use]
    pub fn reason(&self) -> Option<&'static str> {
        match self {
            Self::Disabled | Self::Ready => None,
            Self::Cold(reason) => Some(reason.label()),
            Self::LineageUnreadable => Some("lineage-unreadable"),
            Self::RuntimeUnavailable => Some("runtime-unavailable"),
        }
    }
}

/// What one fan-out's storage selection resolved to.
pub struct DispatchStorageSelection {
    /// The anchor the legacy memo (and the delta head) is fenced by.
    pub anchor: ReadAnchor,
    /// The representation this fan-out reads through.
    pub storage: FanOutStorage,
    /// The outcome label, for the diagnostic and metric surfaces.
    pub outcome: StorageSelectionOutcome,
    /// The wall this selection spent waiting for an in-flight head's terminal
    /// result — zero on every fast path. The one wait figure the fan-out's
    /// diagnostic row reports (`wait_us`); detailed per-head wait telemetry is
    /// deliberately deferred, and waits stay measurable through the tests and
    /// the controlled benchmark.
    pub wait: Duration,
}

impl DispatchStorageSelection {
    /// Whether a ready delta generation answers this fan-out (and the prefetch
    /// lane is therefore skipped).
    #[must_use]
    pub const fn is_delta(&self) -> bool {
        matches!(self.storage, FanOutStorage::Delta(_))
    }

    /// The selection a fan-out degrades to when no ambient runtime can drive
    /// [`select_dispatch_storage`]: the caller's exact read anchor and the
    /// honest label — `Disabled` when the opt-in is off, `RuntimeUnavailable`
    /// when it is on. With the opt-in on, what happened is that no runtime could
    /// drive the selection at all; no head was asked and none refused, so the row
    /// may not borrow `lineage-unreadable` (a lineage read that was tried and
    /// failed).
    #[must_use]
    pub fn degraded(delta_dispatch_off: bool, anchor: ReadAnchor) -> Self {
        Self {
            anchor,
            storage: FanOutStorage::Legacy,
            outcome: if delta_dispatch_off {
                StorageSelectionOutcome::Disabled
            } else {
                StorageSelectionOutcome::RuntimeUnavailable
            },
            wait: Duration::ZERO,
        }
    }
}

/// Resolve one fan-out's storage selection at `anchor` — a QUERY over the
/// session's delivered heads, never a producer and never an identity reader.
///
/// The anchor is the work item's SOLVE identity (ADR-105 D10): the exact block
/// the solver's state view named, carried as a value rather than re-resolved
/// here. A same-height reorg therefore cannot hand the replacement block the
/// abandoned branch's memo or delta generation — the two branches are two
/// different anchors, and this seam never asks the node which one is canonical.
///
/// OFF (no [`DeltaDispatchConfig`] on the session) is the legacy path exactly:
/// the caller's anchor and no BAL request anywhere (and no read of any kind).
///
/// ON asks the session's one [`BalHeadDriver`] — the handle
/// [`WarmCodeCacheInner::delta_heads`] mints once per session — what that exact
/// anchor answers right now:
///
/// - the installed generation when that exact head settled ready — a candidate
///   reads through its `DeltaHub` and pays no prefetch batch;
/// - the exact PREVIOUS anchor's generation when the transition that installed
///   the current head linked (`BalHeadDriver::previous`), which is the window a
///   fan-out whose candidates were solved one block behind the head reads
///   through;
/// - a head whose preparation is genuinely in flight is NOT a fallback: the
///   selection waits for that exact head's terminal result and then re-reads
///   the exact anchor, which answers ready (delta) or cold with the real
///   reason. A head no live preparation owns — dropped mid-flight, or
///   delivered and never claimed — resolves terminal `abandoned` at that exact
///   anchor without waiting;
/// - otherwise [`FanOutStorage::Legacy`] with the closed cold reason — an
///   `abandoned` head, a superseded head, a settled cold head
///   (`lineage-refused` / `bal-unreadable` / `settled`), or one that never
///   arrived at all (`undelivered`). The caller then runs the existing memo +
///   prefetch lane, and no parent value is served on that fallback.
///
/// Nothing here delivers, prepares, applies, or advances a head. That work
/// belongs to the session's canonical-head pipeline ([`BalHeadPipeline`]),
/// which runs it on the block pump's accepted-header edge, off every fan-out's
/// critical path; a fan-out that waits joins that work, it never starts it. The
/// query itself reads nothing, and a head the head edge never delivered answers
/// `undelivered` rather than being manufactured here.
#[must_use]
pub async fn select_dispatch_storage(
    provider: &AlloyProvider,
    warm_cache: &Arc<RwLock<WarmCodeCacheInner>>,
    anchor: ReadAnchor,
) -> DispatchStorageSelection {
    // The session's one head driver, or `None` while the opt-in is off — which
    // is the whole OFF branch: no driver means no generation could exist.
    let heads = { warm_cache.read().delta_heads(provider) };
    let Some(heads) = heads else {
        // Off: the caller's anchor, and nothing that could request a BAL.
        return DispatchStorageSelection {
            anchor,
            storage: FanOutStorage::Legacy,
            outcome: StorageSelectionOutcome::Disabled,
            wait: Duration::ZERO,
        };
    };

    // The whole selection: what this exact anchor answers. Every settled,
    // previous-window and terminal-cold view resolves on the wait's first,
    // synchronous step — those never wait; only the exact CURRENT head with a
    // genuinely live preparation does, joining the preparation the
    // canonical-head pipeline already owns (never starting one), and ending on
    // that head's own terminal result rather than on a timer. A head no live
    // preparation owns resolves terminal `abandoned` instead of waiting. The
    // driver owns readiness, the previous-anchor window, and the closed cold
    // reasons; this seam only reports them.
    let started = Instant::now();
    let view = heads.wait_for_head(anchor).await;
    let wait = started.elapsed();

    match view.readiness.cold_reason() {
        None => DispatchStorageSelection {
            anchor,
            storage: FanOutStorage::Delta(view.hub),
            outcome: StorageSelectionOutcome::Ready,
            wait,
        },
        Some(reason) => DispatchStorageSelection {
            anchor,
            storage: FanOutStorage::Legacy,
            outcome: StorageSelectionOutcome::Cold(reason.clone()),
            wait,
        },
    }
}

/// The cross-block persistent inner state — bytecode + account-existence
/// maps, each entry tagged with the read anchor it was loaded at for per-entry
/// TTL expiry and for the same-height reorg fence. Held behind
/// `Arc<RwLock<...>>` by the engine owner, cloned into each per-block wrapper
/// value.
pub struct WarmCodeCacheInner {
    accounts: AddressHashMap<(ReadAnchor, Option<AccountInfo>)>,
    /// `(loaded_anchor, Bytecode)` per `code_hash` (immutable by hash).
    bytecode: B256HashMap<(ReadAnchor, Bytecode)>,
    /// An entry loaded at `loaded` is a miss when the read anchor is more than
    /// `ttl_blocks` above it (strictly greater — an entry loaded THIS block is
    /// always fresh), or when both name the SAME height and the entry's block
    /// hash is not the current anchor's (a same-height replacement, see
    /// [`Self::is_fresh`]).
    ttl_blocks: u64,
    /// The session's per-anchor storage memo (the MUTABLE row this layer
    /// deliberately never caches cross-block): a block's sim fan-outs share
    /// the memo of the block they pin their RPC reads to, and the anchor
    /// moving retires it. Owned here because this value is the engine's
    /// session-scoped shared-read-cache handle — the same one every handle
    /// build receives.
    storage_memo: StorageMemoCache,
    /// The session's capture-learned hot-slot set (the prewarm's history half,
    /// see [`HotSlotStore`]): CROSS-block by design — what one anchor's captures
    /// teach is exactly what the next anchor's prewarm wants, so it outlives the
    /// per-anchor memo it feeds. Owned here for the same reason the memo cache
    /// is: this value is the engine's session-scoped shared-read-cache handle.
    hot_slots: Arc<HotSlotStore>,

    /// The durable per-hook slot-set store the black-box quoter learns and the
    /// prewarm joins (ADR-090): CROSS-block and cross-RUN by design — a hook's
    /// touched-slot set is learned once and outlives every anchor that taught
    /// it. `None` until the engine owner installs one (a session without it
    /// joins no hook slots; nothing else changes).
    hook_slots: Option<Arc<HookSlotStore>>,

    /// The dispatch fan-out's development opt-in ([`DeltaDispatchConfig`]).
    /// `None` — the default — is the legacy memo + prefetch path with no BAL
    /// read anywhere.
    delta_dispatch: Option<DeltaDispatchConfig>,

    /// The session's one BAL delta head driver, installed on the first opt-in
    /// fan-out. Session-scoped on purpose: every fan-out at one exact head
    /// shares its generation, so a block's lanes repeat no BAL work.
    delta_heads: Mutex<Option<Arc<BalHeadDriver>>>,

    /// The session's canonical-head BAL pipeline — the accepted-header consumer
    /// the composition installs on the stage surface, and the ONE owner of the
    /// session's off-path preparation.
    ///
    /// `None` — and unreachable — while the opt-in is off, so an OFF session
    /// installs no sink and requests nothing. Present-but-UNARMED is the window
    /// between construction (the Python engine's boot) and the batch executor's
    /// arming, and it is inert by construction: an unarmed pipeline delivers
    /// nothing.
    bal_pipeline: Mutex<Option<Arc<BalHeadPipeline>>>,
}

impl WarmCodeCacheInner {
    /// An empty inner state with the given per-entry TTL.
    #[must_use]
    fn new(ttl_blocks: u64) -> Self {
        Self {
            accounts: AddressHashMap::default(),
            bytecode: B256HashMap::default(),
            ttl_blocks,
            storage_memo: StorageMemoCache::new(),
            hot_slots: Arc::new(HotSlotStore::new()),
            hook_slots: None,
            delta_dispatch: None,
            delta_heads: Mutex::new(None),
            bal_pipeline: Mutex::new(None),
        }
    }

    /// The engine-owner construction shape: a shared empty inner state with
    /// the default TTL, cloned into each per-block wrapper.
    #[must_use]
    pub fn shared_default() -> Arc<RwLock<Self>> {
        Arc::new(RwLock::new(Self::new(WARM_CODE_CACHE_TTL_BLOCKS)))
    }

    /// A shared inner state with a custom TTL (TTL-boundary tests).
    #[must_use]
    pub fn shared_with_ttl(ttl_blocks: u64) -> Arc<RwLock<Self>> {
        Arc::new(RwLock::new(Self::new(ttl_blocks)))
    }

    /// The engine-owner construction shape with the durable per-hook slot-set
    /// store installed (ADR-090) — the store the black-box quoter learns and
    /// the prewarm joins. A named constructor rather than a post-hoc install so
    /// the owner never takes a lock it then holds across a call.
    #[must_use]
    pub fn shared_with_hook_slots(store: Arc<HookSlotStore>) -> Arc<RwLock<Self>> {
        let mut inner = Self::new(WARM_CODE_CACHE_TTL_BLOCKS);
        inner.hook_slots = Some(store);
        Arc::new(RwLock::new(inner))
    }

    /// The engine-owner construction shape with the durable per-hook slot-set
    /// store AND the dispatch BAL delta opt-in installed — the session owner
    /// that reads the development flag ([`DeltaDispatchConfig`]) once at boot
    /// and hands the same session one driver for its life.
    #[must_use]
    pub fn shared_with_hook_slots_and_delta_dispatch(
        store: Arc<HookSlotStore>,
        config: DeltaDispatchConfig,
    ) -> Arc<RwLock<Self>> {
        let mut inner = Self::new(WARM_CODE_CACHE_TTL_BLOCKS);
        inner.hook_slots = Some(store);
        inner.delta_dispatch = Some(config);
        Arc::new(RwLock::new(inner))
    }

    /// A shared inner state carrying the dispatch BAL delta opt-in and no hook
    /// store (the tests' and the A/B's construction shape).
    #[must_use]
    pub fn shared_with_delta_dispatch(config: DeltaDispatchConfig) -> Arc<RwLock<Self>> {
        let mut inner = Self::new(WARM_CODE_CACHE_TTL_BLOCKS);
        inner.delta_dispatch = Some(config);
        Arc::new(RwLock::new(inner))
    }

    /// The dispatch BAL delta opt-in this session carries, when it carries one.
    #[must_use]
    pub const fn delta_dispatch(&self) -> Option<DeltaDispatchConfig> {
        self.delta_dispatch
    }

    /// The session's BAL delta head driver, installed on FIRST use when the
    /// opt-in is on — `None` (and no BAL request anywhere) while it is off.
    ///
    /// Installed under this cache's `&self` (the caller holds the engine's
    /// `RwLock` read guard) and handed back as an owned `Arc` so the caller
    /// drops the guard before any provider I/O. One driver per session, so the
    /// driver's generations, its delivered head, and its BAL work are shared by
    /// every fan-out at one exact anchor.
    #[must_use]
    pub fn delta_heads(&self, provider: &AlloyProvider) -> Option<Arc<BalHeadDriver>> {
        self.delta_dispatch?;
        let mut slot = self.delta_heads.lock();
        Some(Arc::clone(slot.get_or_insert_with(|| {
            Arc::new(BalHeadDriver::with_config(
                provider,
                DEFAULT_MAX_DEPTH,
                Retention::IdleBlocks(DeltaDispatchConfig::DEVELOPMENT_IDLE_BLOCKS),
            ))
        })))
    }

    /// The session's canonical-head BAL pipeline, present exactly when the
    /// opt-in is on — and UNARMED until [`Self::arm_bal_heads`] runs.
    ///
    /// The composition installs this value as the stage surface's head sink
    /// (`install_canonical_head_sink`); because installation needs no provider
    /// and no arming, it happens at engine boot, before any executor exists.
    /// An OFF session gets `None` here, so it installs no sink at all.
    #[must_use]
    pub fn bal_head_pipeline(&self) -> Option<Arc<BalHeadPipeline>> {
        self.delta_dispatch?;
        let mut slot = self.bal_pipeline.lock();
        Some(Arc::clone(
            slot.get_or_insert_with(BalHeadPipeline::unarmed),
        ))
    }

    /// Arm the session's pipeline with its one head driver (the batch
    /// executor's construction calls this, because that is the one place in
    /// either composition where the provider, the warm cache and the opt-in
    /// already meet).
    ///
    /// A no-op — no driver, no request — when the opt-in is off (there is no
    /// pipeline to arm) and when the pipeline is already armed (one generation
    /// space per session). Arming builds the driver but fetches nothing.
    pub fn arm_bal_heads(&self, provider: &AlloyProvider) {
        let Some(pipeline) = self.bal_head_pipeline() else {
            return;
        };
        let Some(driver) = self.delta_heads(provider) else {
            return;
        };
        pipeline.arm(driver);
    }

    /// Is an entry loaded at `loaded` still fresh at `anchor`?
    ///
    /// The entry's AGE is `anchor.number() - loaded.number()`, and a row loaded
    /// at a LATER height has no age at all: a read that moves backward (a reorg
    /// rewind, a lagging caller) must never reuse a row it read in the future it
    /// moved back from, so a negative age is stale rather than clamped to zero.
    ///
    /// Within a non-negative age, two questions about the read position: the TTL
    /// (`age <= ttl_blocks`, so the ordinary block advance reuses immutable
    /// rows) and the same-height fence. An entry loaded at the SAME height is
    /// served only when its block identity is the current anchor's too — two
    /// identified anchors must name the same hash, and two unresolved
    /// observations at one height (which claim no hash, so neither can contradict
    /// the other) confirm by the height they both state. Any other pairing at one
    /// height (an identified entry against an unresolved read, or two different
    /// hashes) cannot confirm the identity, so it is a miss: a replaced block is
    /// read from the node, never served the abandoned branch's row.
    fn is_fresh(&self, loaded: ReadAnchor, anchor: ReadAnchor) -> bool {
        let Some(age) = anchor.number().checked_sub(loaded.number()) else {
            return false;
        };
        if age > self.ttl_blocks {
            return false;
        }
        if age > 0 {
            return true;
        }
        loaded.hash() == anchor.hash()
    }

    /// The storage memo for the read anchor `anchor` — the SAME memo for every
    /// fan-out at that anchor, a fresh one as soon as the anchor moves, changes
    /// its block (a same-height reorg), or loses its hash (see
    /// [`StorageMemoCache`]). A caller holding an earlier `Arc<StorageMemo>`
    /// across an anchor move keeps reading that retired anchor's memo; hold a
    /// memo only for the anchor it was minted for. Takes `&self`: callers hold
    /// this inner behind the engine's `RwLock` read guard.
    #[must_use]
    pub fn storage_memo_for(&self, anchor: ReadAnchor) -> Arc<StorageMemo> {
        self.storage_memo.for_anchor(anchor)
    }

    /// The session's capture-learned hot-slot set — the prewarm's history half,
    /// and the store every handle session's captures teach. Takes `&self` and
    /// hands back an owned handle so the caller can drop the `RwLock` guard
    /// before any provider I/O (the fan-out never holds it across a read).
    #[must_use]
    pub fn hot_slots(&self) -> Arc<HotSlotStore> {
        Arc::clone(&self.hot_slots)
    }

    /// The installed per-hook slot-set store, if the engine owner set one.
    /// Takes `&self` and hands back an owned handle for the same reason
    /// [`Self::hot_slots`] does: the fan-out never holds the lock guard across
    /// provider I/O.
    #[must_use]
    pub fn hook_slots(&self) -> Option<Arc<HookSlotStore>> {
        self.hook_slots.clone()
    }
}

/// A cross-block warm `Database` wrapper — caches accounts + bytecode (the
/// immutable rows) with a per-entry TTL, forwards storage + block hashes
/// (the mutable-per-block rows, never cached).
pub struct WarmCodeCache<Db>
where
    Db: Database,
{
    /// The cross-block persistent maps, shared via the engine owner's arc.
    cache: Arc<RwLock<WarmCodeCacheInner>>,
    /// The exact block this cache view reads at — the fan-out's read anchor,
    /// which drives both the per-entry TTL and the same-height fence.
    anchor: ReadAnchor,
    /// The per-block cold-miss fallback.
    db: Db,
}

impl<Db> WarmCodeCache<Db>
where
    Db: Database,
{
    /// Build a per-block view over a shared inner cache + a per-block
    /// fallback (`BotStateDb` over the RPC adapter in the target stack), every
    /// entry it loads tagged with `anchor`.
    #[must_use]
    pub fn with_owner(cache: Arc<RwLock<WarmCodeCacheInner>>, anchor: ReadAnchor, db: Db) -> Self {
        Self { cache, anchor, db }
    }

    /// The exact block this view reads at.
    #[must_use]
    pub const fn anchor(&self) -> ReadAnchor {
        self.anchor
    }

    #[cfg(test)]
    pub fn inner(&self) -> &Db {
        &self.db
    }
}

impl<Db> Database for WarmCodeCache<Db>
where
    Db: Database,
{
    type Error = Db::Error;

    /// Serve a contract account from the warm cache if fresh; else forward and
    /// cache the contract row. EOA rows are NEVER cached — an EOA's nonce +
    /// balance mutate every block and the warm layer is cross-block.
    fn get_account(&mut self, address: &Address) -> Result<Option<AccountInfo>, Self::Error> {
        {
            let guard = self.cache.read();
            if let Some((loaded, info)) = guard.accounts.get(address) {
                if guard.is_fresh(*loaded, self.anchor) {
                    // Lab: the cross-block warm cache served a `CacheDB` miss
                    // (reuse signal — no underlying call happened).
                    sim_metrics::record_basic_warm_hit();
                    return Ok(info.clone());
                }
            }
        }
        let (info, dur) = sim_metrics::timed(|| self.db.get_account(address));
        sim_metrics::record_basic(dur);
        let info = info?;
        let is_contract = info
            .as_ref()
            .is_some_and(|i| i.code_hash != KECCAK256_EMPTY);
        if is_contract {
            let mut guard = self.cache.write();
            guard.accounts.insert(*address, (self.anchor, info.clone()));
        }
        Ok(info)
    }

    /// Serve bytecode from the warm cache if fresh; else forward + cache.
    /// Defensive: a fallback whose `get_account` eager-loads code (the RPC
    /// adapter's shape) never reaches this.
    fn get_code_by_hash(&mut self, code_hash: &B256) -> Result<Bytecode, Self::Error> {
        {
            let guard = self.cache.read();
            if let Some((loaded, code)) = guard.bytecode.get(code_hash) {
                if guard.is_fresh(*loaded, self.anchor) {
                    return Ok(code.clone());
                }
            }
        }
        let (code, dur) = sim_metrics::timed(|| self.db.get_code_by_hash(code_hash));
        sim_metrics::record_code(dur);
        let code = code?;
        // An empty bytecode is only the legitimate code of the EMPTY code hash.
        // Any other hash answering empty is an unserved/mis-served row: do not
        // memoize it as an immutable EOA-shaped fact for the whole TTL.
        if !code.is_empty() || *code_hash == KECCAK256_EMPTY {
            let mut guard = self.cache.write();
            guard
                .bytecode
                .insert(*code_hash, (self.anchor, code.clone()));
        }
        Ok(code)
    }

    /// Forward — storage is the mutable-per-block row, NEVER cached.
    fn get_storage(&mut self, address: &Address, key: &Word) -> Result<Word, Self::Error> {
        // Lab: storage ALWAYS forwards — the latency split sizes the
        // in-process-served (memo/anchor) vs RPC-reached shares.
        let (value, dur) = sim_metrics::timed(|| self.db.get_storage(address, key));
        sim_metrics::record_storage(dur);
        value
    }

    /// Forward — block hashes are per-chain, NEVER cached.
    fn get_block_hash(&mut self, number: &Word) -> Result<B256, Self::Error> {
        sim_metrics::record_block_hash();
        self.db.get_block_hash(number)
    }
}

#[cfg(test)]
#[expect(clippy::panic, clippy::expect_used)]
mod tests {
    use super::*;
    use alloy::primitives::{Bytes, U256};
    use std::cell::Cell;
    use std::convert::Infallible;

    const CONTRACT: Address = Address::new([0xaa; 20]);
    const EOA: Address = Address::new([0xee; 20]);

    /// A number-only read observation — the ingress anchor a caller that
    /// resolved no header holds.
    fn unresolved(number: u64) -> ReadAnchor {
        ReadAnchor::unresolved(number)
    }

    fn contract_info() -> AccountInfo {
        AccountInfo::default()
            .with_balance(U256::from(1u64))
            .with_code(Bytecode::new_legacy(Bytes::from_static(&[0x60, 0x00])))
    }

    /// A counting mock fallback: scripted account answers, zero storage.
    struct CountingDb {
        account: Option<AccountInfo>,
        account_calls: Cell<u64>,
        code_calls: Cell<u64>,
        storage_calls: Cell<u64>,
    }

    impl CountingDb {
        fn new(account: Option<AccountInfo>) -> Self {
            Self {
                account,
                account_calls: Cell::new(0),
                code_calls: Cell::new(0),
                storage_calls: Cell::new(0),
            }
        }
    }

    impl Database for CountingDb {
        type Error = Infallible;
        fn get_account(&mut self, _address: &Address) -> Result<Option<AccountInfo>, Self::Error> {
            self.account_calls.set(self.account_calls.get() + 1);
            Ok(self.account.clone())
        }
        fn get_code_by_hash(&mut self, _code_hash: &B256) -> Result<Bytecode, Self::Error> {
            self.code_calls.set(self.code_calls.get() + 1);
            Ok(Bytecode::default())
        }
        fn get_storage(&mut self, _address: &Address, _key: &Word) -> Result<Word, Self::Error> {
            self.storage_calls.set(self.storage_calls.get() + 1);
            Ok(Word::ZERO)
        }
        fn get_block_hash(&mut self, _number: &Word) -> Result<B256, Self::Error> {
            Ok(B256::ZERO)
        }
    }

    #[test]
    fn contract_account_is_cached_across_wrappers() {
        let inner = WarmCodeCacheInner::shared_default();
        let mut first = WarmCodeCache::with_owner(
            inner.clone(),
            unresolved(100),
            CountingDb::new(Some(contract_info())),
        );
        let info = first.get_account(&CONTRACT).unwrap();
        assert!(info.is_some());
        assert_eq!(first.inner().account_calls.get(), 1, "cold miss forwarded");

        let mut second = WarmCodeCache::with_owner(
            inner,
            unresolved(101),
            CountingDb::new(Some(contract_info())),
        );
        let info = second.get_account(&CONTRACT).unwrap();
        assert!(info.is_some());
        assert_eq!(
            second.inner().account_calls.get(),
            0,
            "warm hit served the next block"
        );
    }

    #[test]
    fn eoa_account_is_never_cached() {
        let inner = WarmCodeCacheInner::shared_default();
        let mut first =
            WarmCodeCache::with_owner(inner.clone(), unresolved(100), CountingDb::new(None));
        assert!(first.get_account(&EOA).unwrap().is_none());

        let mut second = WarmCodeCache::with_owner(inner, unresolved(100), CountingDb::new(None));
        assert!(second.get_account(&EOA).unwrap().is_none());
        assert_eq!(
            second.inner().account_calls.get(),
            1,
            "EOA rows always forward"
        );
    }

    /// An empty bytecode answer for a NON-empty code hash is never memoized as
    /// an immutable cross-block row; the empty code hash's empty answer is.
    #[test]
    fn empty_bytecode_for_a_nonempty_hash_is_not_memoized() {
        let inner = WarmCodeCacheInner::shared_default();
        let nonempty = B256::repeat_byte(0x44);
        assert_ne!(nonempty, KECCAK256_EMPTY);

        let mut first =
            WarmCodeCache::with_owner(inner.clone(), unresolved(100), CountingDb::new(None));
        assert!(first.get_code_by_hash(&nonempty).unwrap().is_empty());
        let mut second = WarmCodeCache::with_owner(inner, unresolved(101), CountingDb::new(None));
        assert!(second.get_code_by_hash(&nonempty).unwrap().is_empty());
        assert_eq!(
            second.inner().code_calls.get(),
            1,
            "the empty answer for a non-empty hash was not served from the cache"
        );

        let empty_inner = WarmCodeCacheInner::shared_default();
        let mut third =
            WarmCodeCache::with_owner(empty_inner.clone(), unresolved(100), CountingDb::new(None));
        assert!(third.get_code_by_hash(&KECCAK256_EMPTY).unwrap().is_empty());
        let mut fourth =
            WarmCodeCache::with_owner(empty_inner, unresolved(101), CountingDb::new(None));
        assert!(fourth
            .get_code_by_hash(&KECCAK256_EMPTY)
            .unwrap()
            .is_empty());
        assert_eq!(
            fourth.inner().code_calls.get(),
            0,
            "the empty code hash's empty bytecode is a legitimate cached row"
        );
    }

    #[test]
    fn storage_always_forwards() {
        let inner = WarmCodeCacheInner::shared_default();
        let mut cache = WarmCodeCache::with_owner(inner, unresolved(100), CountingDb::new(None));
        for _ in 0..3 {
            cache.get_storage(&CONTRACT, &Word::from(8u64)).unwrap();
        }
        assert_eq!(cache.inner().storage_calls.get(), 3);
    }

    /// A provider no request may reach: any dispatch is a bug, so it panics.
    #[derive(Debug, Clone)]
    struct ForbiddenTransport;

    impl tower::Service<alloy::rpc::json_rpc::RequestPacket> for ForbiddenTransport {
        type Response = alloy::rpc::json_rpc::ResponsePacket;
        type Error = alloy::transports::TransportError;
        type Future = alloy::transports::TransportFut<'static>;

        fn poll_ready(
            &mut self,
            _cx: &mut std::task::Context<'_>,
        ) -> std::task::Poll<Result<(), Self::Error>> {
            std::task::Poll::Ready(Ok(()))
        }

        fn call(&mut self, req: alloy::rpc::json_rpc::RequestPacket) -> Self::Future {
            let methods: Vec<String> = match req {
                alloy::rpc::json_rpc::RequestPacket::Single(one) => {
                    vec![one.method().to_string()]
                }
                alloy::rpc::json_rpc::RequestPacket::Batch(many) => {
                    many.iter().map(|one| one.method().to_string()).collect()
                }
            };
            panic!("no request may be dispatched here, got {methods:?}");
        }
    }

    fn forbidden_provider() -> AlloyProvider {
        use alloy::providers::RootProvider;
        use alloy::rpc::client::ClientBuilder;

        let client = ClientBuilder::default().transport(ForbiddenTransport, true);
        let root: RootProvider = RootProvider::new(client);
        AlloyProvider::from_provider(Arc::new(root))
    }

    /// The shipped posture: no opt-in, so the session holds no head driver and
    /// nothing that could request a BAL — the transport is never reached.
    #[test]
    fn the_delta_dispatch_opt_in_is_off_by_default_and_requests_nothing() {
        let inner = WarmCodeCacheInner::shared_default();
        assert_eq!(inner.read().delta_dispatch(), None);
        assert!(
            inner.read().delta_heads(&forbidden_provider()).is_none(),
            "an opt-out session has no head driver"
        );
    }

    /// One driver per session: the first opt-in fan-out installs it, later ones
    /// share the same handle (so every fan-out at one exact head shares one
    /// generation and repeats no BAL work), and installation itself fetches
    /// nothing.
    #[test]
    fn the_delta_head_driver_is_installed_once_and_shared() {
        let inner =
            WarmCodeCacheInner::shared_with_delta_dispatch(DeltaDispatchConfig::development());
        let provider = forbidden_provider();
        let cache = inner.read();
        assert_eq!(
            cache.delta_dispatch(),
            Some(DeltaDispatchConfig::development())
        );
        let first = cache.delta_heads(&provider).expect("the opt-in is on");
        let second = cache.delta_heads(&provider).expect("the opt-in is on");
        assert!(
            Arc::ptr_eq(&first, &second),
            "one session-scoped driver, never one per fan-out"
        );
        assert_eq!(
            first.delivered(),
            None,
            "installation delivers no head and fetches nothing"
        );
    }

    /// The production development driver binds the MEASURED policy: a fixed
    /// eight-block idle window at the cache's default fold depth. It is not
    /// unbounded (that was the pre-measurement posture, and it retained every
    /// carried value for the session's life) and it is not a knob — the
    /// constant is the whole selection, so an operator has nothing to set.
    #[test]
    fn the_development_driver_reads_a_fixed_eight_block_idle_window_at_the_default_fold_depth() {
        let inner =
            WarmCodeCacheInner::shared_with_delta_dispatch(DeltaDispatchConfig::development());
        let provider = forbidden_provider();
        let driver = inner
            .read()
            .delta_heads(&provider)
            .expect("the opt-in is on");
        assert_eq!(
            driver.retention(),
            Retention::IdleBlocks(8),
            "the measured development window is eight idle blocks at the driver"
        );
        assert_eq!(
            driver.max_depth(),
            DEFAULT_MAX_DEPTH,
            "the fold horizon bounds expired-but-undropped entries; it is unchanged"
        );
    }

    /// The LIBRARY default is untouched: a caller constructing its own driver or
    /// cache still gets unbounded retention, so the prototype's control (and the
    /// probe suites that opt into a threshold explicitly) keep their posture.
    #[test]
    fn the_library_defaults_stay_unbounded_at_the_default_fold_depth() {
        let driver = BalHeadDriver::new(&forbidden_provider());
        assert_eq!(driver.retention(), Retention::Unbounded);
        assert_eq!(driver.max_depth(), DEFAULT_MAX_DEPTH);
    }

    /// The production construction shape carries the opt-in AND the durable
    /// hook store — the two session-scoped stores are installed by one owner,
    /// and neither displaces the other.
    #[test]
    fn the_hook_store_and_the_delta_opt_in_ride_the_same_owner() {
        let store = Arc::new(HookSlotStore::in_memory(::evm2::SpecId::CANCUN));
        let inner = WarmCodeCacheInner::shared_with_hook_slots_and_delta_dispatch(
            Arc::clone(&store),
            DeltaDispatchConfig::development(),
        );
        let cache = inner.read();
        assert!(cache.hook_slots().is_some(), "the hook store survives");
        assert_eq!(
            cache.delta_dispatch(),
            Some(DeltaDispatchConfig::development())
        );
        assert!(cache.delta_heads(&forbidden_provider()).is_some());
    }

    /// The shipped OFF posture installs NO head sink and can issue no BAL
    /// request: there is no pipeline to install, arming is a no-op, and the
    /// session has no head driver at all. A transport that panics on any
    /// dispatch proves the negative.
    #[test]
    fn the_opt_in_off_session_installs_no_sink_and_issues_no_bal_request() {
        let store = Arc::new(HookSlotStore::in_memory(::evm2::SpecId::CANCUN));
        let inner = WarmCodeCacheInner::shared_with_hook_slots(store);
        let provider = forbidden_provider();
        let cache = inner.read();
        assert_eq!(cache.delta_dispatch(), None, "the flag is off");
        assert!(
            cache.bal_head_pipeline().is_none(),
            "an OFF session has no pipeline, so the stage surface installs no sink"
        );
        cache.arm_bal_heads(&provider);
        assert!(
            cache.delta_heads(&provider).is_none(),
            "no driver, so nothing could ever fetch a head's list"
        );
        assert!(cache.bal_head_pipeline().is_none());
    }

    /// An ON session's pipeline exists from boot but is UNARMED until the batch
    /// executor's construction arms it: feeding it heads reaches no provider
    /// (it holds no driver), and arming itself fetches nothing.
    #[test]
    fn an_unarmed_pipeline_delivers_nothing_and_requests_nothing() {
        use degenbot_core::canonical_head::{CanonicalHeadSink, ChainAnchor};
        let inner =
            WarmCodeCacheInner::shared_with_delta_dispatch(DeltaDispatchConfig::development());
        let provider = forbidden_provider();
        let cache = inner.read();
        let pipeline = cache.bal_head_pipeline().expect("the opt-in is on");
        assert!(!pipeline.is_armed(), "boot constructs, it does not arm");

        for number in 100..103u64 {
            pipeline.on_canonical_head(
                ChainAnchor::new(
                    1,
                    number,
                    B256::new([u8::try_from(number % 251).unwrap_or(1); 32]),
                    B256::new([u8::try_from((number - 1) % 251).unwrap_or(1); 32]),
                )
                .expect("the fixture head carries every identity field"),
            );
        }
        assert!(
            pipeline.driver().is_none(),
            "an unarmed pipeline owns no driver: no head is delivered, nothing is fetched"
        );
        assert!(!pipeline.is_armed());

        cache.arm_bal_heads(&provider);
        assert!(
            pipeline.is_armed(),
            "arming is what gives the session its one driver"
        );
        assert!(pipeline.driver().is_some());
        assert_eq!(
            pipeline.driver().and_then(|driver| driver.delivered()),
            None,
            "arming delivers no head and fetches nothing"
        );
    }

    /// A degrade states the observation that produced it: the opt-in is ON and no
    /// ambient runtime could drive the selection, so nothing was read. The row
    /// must not borrow `lineage-unreadable` — that would claim a head's lineage
    /// read was attempted and refused.
    #[test]
    fn a_degraded_selection_names_the_missing_runtime_not_an_unread_lineage() {
        let anchor = ReadAnchor::identified(100, B256::new([0xaa; 32]));

        let on = DispatchStorageSelection::degraded(false, anchor);
        assert_eq!(on.anchor, anchor, "the caller's exact anchor survives");
        assert_eq!(on.outcome.mode(), "legacy");
        assert_eq!(
            on.outcome.reason(),
            Some("runtime-unavailable"),
            "the label names what was observed: no runtime drove the selection"
        );
        assert_ne!(
            on.outcome,
            StorageSelectionOutcome::LineageUnreadable,
            "nobody read a lineage, so no row may say one was unreadable"
        );
        assert!(!on.is_delta());

        let off = DispatchStorageSelection::degraded(true, anchor);
        assert_eq!(off.outcome, StorageSelectionOutcome::Disabled);
        assert_eq!(off.outcome.reason(), None, "no fallback happened");
    }

    /// The production selection is a QUERY at the exact solve anchor: the anchor
    /// arrives from the work item's solve identity, so the seam resolves no
    /// identity of its own. The transport here panics on ANY request, so a
    /// selection that read a header or a hash would fail instead of answering.
    #[tokio::test(flavor = "multi_thread")]
    async fn the_production_selection_names_the_solve_anchor_without_reading_one() {
        let inner = WarmCodeCacheInner::shared_default();
        let provider = forbidden_provider();
        let anchor = ReadAnchor::identified(100, B256::new([0xaa; 32]));

        let selection = select_dispatch_storage(&provider, &inner, anchor).await;
        assert_eq!(
            selection.anchor, anchor,
            "the selection names the caller's exact anchor, never a re-read one"
        );
        assert_eq!(selection.outcome, StorageSelectionOutcome::Disabled);
        assert!(!selection.is_delta(), "the opt-out lane is the legacy memo");
        assert_eq!(
            inner.read().storage_memo_for(anchor).stats(),
            (0, 0),
            "selecting a lane reads nothing"
        );
    }

    /// A same-height reorg replaces the block without moving the height. The
    /// two branches' solve anchors are different identities, so the second
    /// fan-out's memo must be minted fresh — the abandoned block's words can
    /// never be served at the replacement.
    #[tokio::test(flavor = "multi_thread")]
    async fn a_same_height_reorg_cannot_reuse_the_production_selections_memo() {
        let inner = WarmCodeCacheInner::shared_default();
        let provider = forbidden_provider();
        let abandoned = ReadAnchor::identified(100, B256::new([0xaa; 32]));
        let replacement = ReadAnchor::identified(100, B256::new([0xbb; 32]));
        let slot = U256::from(7u64);

        let pre = select_dispatch_storage(&provider, &inner, abandoned).await;
        let pre_memo = inner.read().storage_memo_for(pre.anchor);
        pre_memo.put(Address::ZERO, slot, U256::from(42u64));

        let post = select_dispatch_storage(&provider, &inner, replacement).await;
        let post_memo = inner.read().storage_memo_for(post.anchor);
        assert!(
            !Arc::ptr_eq(&pre_memo, &post_memo),
            "the replacement block is a different anchor at the same height"
        );
        assert_eq!(
            post_memo.get(Address::ZERO, slot),
            None,
            "the abandoned block's word is unreachable from the replacement block"
        );
        assert_eq!(
            pre_memo.get(Address::ZERO, slot),
            Some(U256::from(42u64)),
            "the abandoned memo keeps only its own branch's values"
        );

        let same = inner.read().storage_memo_for(post.anchor);
        assert!(
            Arc::ptr_eq(&same, &post_memo),
            "the same exact anchor keeps sharing its memo"
        );
    }

    #[test]
    fn stale_entry_refreshes_past_the_ttl() {
        let inner = WarmCodeCacheInner::shared_with_ttl(10);
        let mut first = WarmCodeCache::with_owner(
            inner.clone(),
            unresolved(100),
            CountingDb::new(Some(contract_info())),
        );
        first.get_account(&CONTRACT).unwrap();

        let mut fresh = WarmCodeCache::with_owner(
            inner.clone(),
            unresolved(110),
            CountingDb::new(Some(contract_info())),
        );
        fresh.get_account(&CONTRACT).unwrap();
        assert_eq!(
            fresh.inner().account_calls.get(),
            0,
            "at the TTL boundary the entry is fresh"
        );

        let mut stale = WarmCodeCache::with_owner(
            inner,
            unresolved(111),
            CountingDb::new(Some(contract_info())),
        );
        stale.get_account(&CONTRACT).unwrap();
        assert_eq!(
            stale.inner().account_calls.get(),
            1,
            "past the TTL the entry re-fetches"
        );
    }

    /// The red-first backward move: a row loaded at N + 1 is a FUTURE row at N,
    /// and a rewound or lagging read must forward to the fallback rather than
    /// reuse it. The age is a signed quantity — clamped to zero it would serve
    /// the future row on every rewind.
    #[test]
    fn a_backward_move_never_serves_a_row_loaded_at_a_later_height() {
        let inner = WarmCodeCacheInner::shared_default();
        let mut ahead = WarmCodeCache::with_owner(
            inner.clone(),
            unresolved(101),
            CountingDb::new(Some(contract_info())),
        );
        assert!(ahead.get_account(&CONTRACT).unwrap().is_some());
        assert_eq!(
            ahead.inner().account_calls.get(),
            1,
            "the ahead read fetched"
        );

        let mut rewound = WarmCodeCache::with_owner(
            inner,
            unresolved(100),
            CountingDb::new(Some(contract_info())),
        );
        assert!(rewound.get_account(&CONTRACT).unwrap().is_some());
        assert_eq!(
            rewound.inner().account_calls.get(),
            1,
            "a row loaded in the future the read moved back from is stale"
        );
    }

    /// The same backward move at exact anchors: the future row's identity can
    /// never confirm against an earlier anchor, and the read takes the fallback.
    #[test]
    fn an_identified_backward_move_never_serves_a_future_row() {
        let inner = WarmCodeCacheInner::shared_default();
        let mut ahead = WarmCodeCache::with_owner(
            inner.clone(),
            ReadAnchor::identified(101, B256::new([0xa2; 32])),
            CountingDb::new(Some(contract_info())),
        );
        ahead.get_account(&CONTRACT).unwrap();

        let mut rewound = WarmCodeCache::with_owner(
            inner,
            ReadAnchor::identified(100, B256::new([0xa1; 32])),
            CountingDb::new(Some(contract_info())),
        );
        assert!(rewound.get_account(&CONTRACT).unwrap().is_some());
        assert_eq!(
            rewound.inner().account_calls.get(),
            1,
            "the identified future row is stale at the earlier anchor"
        );
    }

    /// The bytecode map carries the same fence as the account map: an immutable
    /// code row loaded in the future is still not this read's row.
    #[test]
    fn a_backward_move_never_serves_bytecode_loaded_at_a_later_height() {
        let inner = WarmCodeCacheInner::shared_default();
        let code_hash = B256::new([0xc0; 32]);
        let mut ahead =
            WarmCodeCache::with_owner(inner.clone(), unresolved(101), CountingDb::new(None));
        ahead.get_code_by_hash(&code_hash).unwrap();
        assert_eq!(ahead.inner().code_calls.get(), 1);

        let mut rewound = WarmCodeCache::with_owner(inner, unresolved(100), CountingDb::new(None));
        rewound.get_code_by_hash(&code_hash).unwrap();
        assert_eq!(
            rewound.inner().code_calls.get(),
            1,
            "future bytecode forwards after a backward move"
        );
    }

    /// The red-first same-height replacement on the cross-block layer: a row
    /// loaded at the abandoned block N is never served to a read pinned at the
    /// replacement block N. The identity is the whole anchor, so the two
    /// branches are two cache positions even though the height did not move —
    /// while the ordinary block advance still reuses the row.
    #[test]
    fn a_same_height_replacement_is_never_served_the_abandoned_rows() {
        let inner = WarmCodeCacheInner::shared_default();
        let abandoned = ReadAnchor::identified(100, B256::new([0xa1; 32]));
        let replacement = ReadAnchor::identified(100, B256::new([0xb1; 32]));
        let advanced = ReadAnchor::identified(101, B256::new([0xa2; 32]));

        let mut first = WarmCodeCache::with_owner(
            inner.clone(),
            abandoned,
            CountingDb::new(Some(contract_info())),
        );
        assert!(first.get_account(&CONTRACT).unwrap().is_some());
        assert_eq!(
            first.inner().account_calls.get(),
            1,
            "the cold read forwarded"
        );

        let mut replaced = WarmCodeCache::with_owner(
            inner.clone(),
            replacement,
            CountingDb::new(Some(contract_info())),
        );
        assert!(replaced.get_account(&CONTRACT).unwrap().is_some());
        assert_eq!(
            replaced.inner().account_calls.get(),
            1,
            "the replacement block reads its own copy, never the abandoned row"
        );

        let mut next =
            WarmCodeCache::with_owner(inner, advanced, CountingDb::new(Some(contract_info())));
        assert!(next.get_account(&CONTRACT).unwrap().is_some());
        assert_eq!(
            next.inner().account_calls.get(),
            0,
            "the replacement row is fresh at the block above it"
        );
    }

    /// An identified row cannot confirm against a number-only read at the same
    /// height: the observation states no hash, so the layer re-reads rather
    /// than assume the two name one block.
    #[test]
    fn an_identified_row_does_not_serve_a_number_only_read_at_its_height() {
        let inner = WarmCodeCacheInner::shared_default();
        let identified = ReadAnchor::identified(100, B256::new([0xa1; 32]));

        let mut first = WarmCodeCache::with_owner(
            inner.clone(),
            identified,
            CountingDb::new(Some(contract_info())),
        );
        assert!(first.get_account(&CONTRACT).unwrap().is_some());

        let mut unresolved_read = WarmCodeCache::with_owner(
            inner,
            unresolved(100),
            CountingDb::new(Some(contract_info())),
        );
        assert!(unresolved_read.get_account(&CONTRACT).unwrap().is_some());
        assert_eq!(
            unresolved_read.inner().account_calls.get(),
            1,
            "a number-only read at the same height forwards"
        );
    }
}
