//! The liquidity map module: one map, one state machine, two feeders.
//!
//! The map is a registered pool's mutable liquidity state at a chain position —
//! its tick rows and the stamp that says how far it has been advanced. Every
//! writer of it routes through this module's doors:
//!
//! - [`HistoricalFeeder`] applies canonical deltas derived from the chain's own
//!   movement statements over a range of blocks (catch-up and follow).
//! - [`LiveFeeder`] applies the same deltas in real time, with a
//!   [`PendingOverlay`] layered on top for work that has not landed.
//!
//! Both feeders hand the map a [`LiquidityDelta`] — the one delta type, derived
//! from a movement statement's exact liquidity-move encoding — and both reach
//! the map through its one apply path ([`LiquidityMap::apply_canonical`]).
//!
//! A pending overlay is NEVER a canonical fact. [`PendingDelta`] is a distinct
//! type with no conversion into [`LiquidityDelta`], and the overlay's only
//! output is an [`OverlayView`], which holds a private map and exposes no
//! mutating door. An overlay cannot advance, rewind, or contaminate the
//! canonical map.
//!
//! # Phases
//!
//! ```text
//! Cold --begin_catch_up--> Historical --delta at target block--> Live
//! ```
//!
//! `Cold` is a map with no canonical state. `Historical` is a map inside a
//! catch-up: the historical feeder owns its advance until a delta at or past the
//! target block lands. `Live` is a map at the head: both feeders may advance it,
//! and the live feeder's pending overlay layer is available. A cold map admits
//! only the historical feeder, and its first canonical delta establishes the
//! head (nothing was declared to catch up to).

use alloy::primitives::{I256, U128};
use hashbrown::HashMap;

use super::liquidity_mapping::{apply_liquidity_mapping_update, LiquidityAtTick};

/// A chain position: a block and, when the statement carries one, the log index
/// within it.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Default)]
pub struct ChainPosition {
    block: u64,
    log_index: Option<u64>,
}

impl ChainPosition {
    /// A position at `block`, at `log_index` within it.
    #[must_use]
    pub const fn at_log(block: u64, log_index: u64) -> Self {
        Self {
            block,
            log_index: Some(log_index),
        }
    }

    /// A position at `block` with no log index (a block-stamped fact).
    #[must_use]
    pub const fn at_block(block: u64) -> Self {
        Self {
            block,
            log_index: None,
        }
    }

    /// The block this position names.
    #[must_use]
    pub const fn block(self) -> u64 {
        self.block
    }

    /// The log index this position names, when it holds one.
    #[must_use]
    pub const fn log_index(self) -> Option<u64> {
        self.log_index
    }

    /// Whether `self` is strictly after `earlier` in chain order: a higher
    /// block, or the same block at a higher log index. A block-stamped
    /// position precedes every logged position in its own block.
    #[must_use]
    pub fn is_after(self, earlier: Self) -> bool {
        if self.block != earlier.block {
            return self.block > earlier.block;
        }
        match (earlier.log_index, self.log_index) {
            (None, Some(_)) => true,
            (None | Some(_), None) => false,
            (Some(earlier_index), Some(index)) => index > earlier_index,
        }
    }
}

/// The chain statement a delta was derived from — the movement that moved the
/// map.
///
/// Diagnostic only: the apply path is identical for all three, which is what a
/// movement-derived delta buys. The tag exists so a recorded delta can tell an
/// operator which statement produced it.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum MovementKind {
    /// A swap moved the pool's price and active liquidity.
    Swap,
    /// A mint initialized or grew a position.
    Mint,
    /// A burn shrank or emptied a position.
    Burn,
}

/// The one delta type: an exact liquidity movement at its chain position.
///
/// Derived from a movement statement's own encoding — a mint's or a burn's
/// position and amount, a swap's crossed range — never re-derived from the
/// event. `liquidity_delta` is signed: a burn is negative.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct LiquidityDelta {
    /// Where the movement landed on chain.
    pub position: ChainPosition,
    /// The statement kind that produced this delta.
    pub kind: MovementKind,
    /// The lower tick of the modified range.
    pub tick_lower: i32,
    /// The upper tick of the modified range.
    pub tick_upper: i32,
    /// The signed liquidity the movement added to the range.
    pub liquidity_delta: I256,
}

impl LiquidityDelta {
    /// A mint's delta: liquidity added over `[tick_lower, tick_upper)`.
    #[must_use]
    pub fn mint(position: ChainPosition, tick_lower: i32, tick_upper: i32, amount: I256) -> Self {
        Self {
            position,
            kind: MovementKind::Mint,
            tick_lower,
            tick_upper,
            liquidity_delta: amount,
        }
    }

    /// A burn's delta: liquidity removed over `[tick_lower, tick_upper)`.
    #[must_use]
    pub fn burn(position: ChainPosition, tick_lower: i32, tick_upper: i32, amount: I256) -> Self {
        Self {
            position,
            kind: MovementKind::Burn,
            tick_lower,
            tick_upper,
            liquidity_delta: -amount,
        }
    }

    /// The signed range movement a liquidity statement states.
    ///
    /// The movement kind is the statement's own sign: positive liquidity is a
    /// mint, negative a burn. A chain statement that moves nothing is still a
    /// movement (it is skipped by the callers that state it).
    #[must_use]
    pub fn range(
        position: ChainPosition,
        tick_lower: i32,
        tick_upper: i32,
        liquidity_delta: I256,
    ) -> Self {
        let kind = if liquidity_delta.is_negative() {
            MovementKind::Burn
        } else {
            MovementKind::Mint
        };
        Self {
            position,
            kind,
            tick_lower,
            tick_upper,
            liquidity_delta,
        }
    }

    /// The signed range movement a liquidity statement states at the chain's
    /// own `int128` delta width — the width every `Tick.update` takes.
    #[must_use]
    pub fn range_i128(
        position: ChainPosition,
        tick_lower: i32,
        tick_upper: i32,
        liquidity_delta: i128,
    ) -> Self {
        Self::range(
            position,
            tick_lower,
            tick_upper,
            widen_i128(liquidity_delta),
        )
    }

    /// A swap's delta: `amount` of liquidity entered (positive) or left
    /// (negative) the active range `[tick_lower, tick_upper)`.
    #[must_use]
    pub fn swap(position: ChainPosition, tick_lower: i32, tick_upper: i32, amount: I256) -> Self {
        Self {
            position,
            kind: MovementKind::Swap,
            tick_lower,
            tick_upper,
            liquidity_delta: amount,
        }
    }
}

/// Sign-extend an `i128` to the wire delta's `I256`.
#[inline]
fn widen_i128(value: i128) -> I256 {
    let mut full = if value < 0 { [0xFFu8; 32] } else { [0u8; 32] };
    full[16..32].copy_from_slice(&value.to_be_bytes());
    I256::from_be_bytes::<32>(full)
}

/// A pending (not-yet-landed) movement: mempool or simulation work.
///
/// Deliberately not a [`LiquidityDelta`]: it carries no chain position and has
/// no conversion into the canonical delta type, so a pending fact cannot be
/// applied to the canonical map. Only [`PendingOverlay::view`] consumes pending
/// deltas, and its output is a read-only [`OverlayView`].
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct PendingDelta {
    tick_lower: i32,
    tick_upper: i32,
    liquidity_delta: I256,
}

impl PendingDelta {
    /// A pending movement over `[tick_lower, tick_upper)`.
    #[must_use]
    pub const fn new(tick_lower: i32, tick_upper: i32, liquidity_delta: I256) -> Self {
        Self {
            tick_lower,
            tick_upper,
            liquidity_delta,
        }
    }

    /// The lower tick of the pending movement's range.
    #[must_use]
    pub const fn tick_lower(&self) -> i32 {
        self.tick_lower
    }

    /// The upper tick of the pending movement's range.
    #[must_use]
    pub const fn tick_upper(&self) -> i32 {
        self.tick_upper
    }

    /// The signed liquidity the pending movement would add to the range.
    #[must_use]
    pub const fn liquidity_delta(&self) -> I256 {
        self.liquidity_delta
    }
}

/// The map's phase: which feeder owns its advance.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum MapPhase {
    /// No canonical state yet. Neither feeder may advance it; only a seed
    /// establishes one.
    Cold,
    /// A catch-up in progress toward `target_block`. The historical feeder owns
    /// the advance; the map becomes [`MapPhase::Live`] when a delta at or past
    /// `target_block` lands.
    Historical {
        /// The block the catch-up stops at.
        target_block: u64,
    },
    /// At the head: both feeders may advance the map, and the live feeder's
    /// pending overlay is available.
    Live,
}

/// Which door a delta arrived through.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Feeder {
    /// The historical feeder: the chain's own movement statements over a range
    /// of blocks.
    Historical,
    /// The live feeder: real-time blocks at the head, with a pending overlay.
    Live,
}

impl Feeder {
    /// The feeder's name, for refusals.
    #[must_use]
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Historical => "historical",
            Self::Live => "live",
        }
    }
}

impl std::fmt::Display for Feeder {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(self.as_str())
    }
}

impl MapPhase {
    /// Whether this phase admits the named feeder's deltas.
    ///
    /// A cold map (no canonical state) admits only the historical feeder: a
    /// live delta has no baseline to advance. A catch-up admits only the
    /// historical feeder until its target block. A live map admits both.
    #[must_use]
    pub fn admits(self, feeder: Feeder) -> bool {
        match self {
            Self::Cold | Self::Historical { .. } => feeder == Feeder::Historical,
            Self::Live => true,
        }
    }
}

/// Why a delta did not advance the map.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum MapRefusal {
    /// The map's phase does not admit this feeder's deltas.
    Phase {
        /// The phase the map is in.
        phase: MapPhase,
        /// The feeder whose delta was refused.
        feeder: Feeder,
    },
    /// The delta's position is not strictly after the map's stamp: a duplicate
    /// or a rewind.
    Position {
        /// The refused delta's position.
        delta: ChainPosition,
        /// The map's current stamp.
        stamp: ChainPosition,
    },
    /// A seed was attempted on a map that already carries a stamp.
    AlreadySeeded {
        /// The stamp the map already carries.
        stamp: ChainPosition,
    },
}

impl std::fmt::Display for MapRefusal {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Phase { phase, feeder } => {
                write!(f, "map is {phase:?}: a {feeder} delta cannot advance it")
            }
            Self::Position { delta, stamp } => write!(
                f,
                "delta at block {} log {:?} is not after the map stamp at block {} log {:?}",
                delta.block(),
                delta.log_index(),
                stamp.block(),
                stamp.log_index()
            ),
            Self::AlreadySeeded { stamp } => write!(
                f,
                "map already carries the stamp at block {} log {:?}",
                stamp.block(),
                stamp.log_index()
            ),
        }
    }
}

impl std::error::Error for MapRefusal {}

/// The one map: a pool's tick liquidity at a chain position, with a phase.
///
/// The fields are private and the only mutations are this type's own doors
/// ([`Self::seed`], [`Self::apply_canonical`], [`Self::begin_catch_up`]), so
/// every writer of the map routes through the module.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct LiquidityMap {
    tick_data: HashMap<i32, LiquidityAtTick>,
    tick_spacing: i32,
    stamp: Option<ChainPosition>,
    phase: MapPhase,
}

impl LiquidityMap {
    /// A cold map for a pool with `tick_spacing`: no canonical state.
    #[must_use]
    pub fn cold(tick_spacing: i32) -> Self {
        Self {
            tick_data: HashMap::new(),
            tick_spacing,
            stamp: None,
            phase: MapPhase::Cold,
        }
    }

    /// Rebuild a map from a persisted read: its tick rows and its stamp.
    ///
    /// A map with no stamp is cold. A map whose stamp is below
    /// `catch_up_target` is inside a catch-up; one at or past it is at the head.
    #[must_use]
    pub fn restored(
        tick_spacing: i32,
        tick_data: HashMap<i32, LiquidityAtTick>,
        stamp: Option<ChainPosition>,
        catch_up_target: Option<u64>,
    ) -> Self {
        let phase = match (stamp, catch_up_target) {
            (None, _) => MapPhase::Cold,
            (Some(stamp), Some(target)) if stamp.block() < target => MapPhase::Historical {
                target_block: target,
            },
            (Some(_), _) => MapPhase::Live,
        };
        Self {
            tick_data,
            tick_spacing,
            stamp,
            phase,
        }
    }

    /// The map's tick rows.
    #[must_use]
    pub const fn tick_data(&self) -> &HashMap<i32, LiquidityAtTick> {
        &self.tick_data
    }

    /// The map's tick spacing.
    #[must_use]
    pub const fn tick_spacing(&self) -> i32 {
        self.tick_spacing
    }

    /// The chain position the map has been advanced to, or `None` if cold.
    #[must_use]
    pub const fn stamp(&self) -> Option<ChainPosition> {
        self.stamp
    }

    /// The map's phase.
    #[must_use]
    pub const fn phase(&self) -> MapPhase {
        self.phase
    }

    /// Take the map's tick rows, consuming it: the persist door's read.
    #[must_use]
    pub fn into_tick_data(self) -> HashMap<i32, LiquidityAtTick> {
        self.tick_data
    }

    /// Enter the historical phase: a catch-up toward `target_block`.
    ///
    /// # Errors
    ///
    /// [`MapRefusal::Phase`] when the map is already live — it is past any
    /// catch-up, so a catch-up would rewind it.
    pub fn begin_catch_up(&mut self, target_block: u64) -> Result<(), MapRefusal> {
        if self.phase == MapPhase::Live {
            return Err(MapRefusal::Phase {
                phase: self.phase,
                feeder: Feeder::Historical,
            });
        }
        self.phase = MapPhase::Historical { target_block };
        Ok(())
    }

    /// Seed the map's first canonical state: the rows a reader already holds,
    /// at the stamp they are exact at. The one write that carries no delta.
    ///
    /// # Errors
    ///
    /// [`MapRefusal::AlreadySeeded`] when the map already carries a stamp.
    pub fn seed(
        &mut self,
        tick_data: HashMap<i32, LiquidityAtTick>,
        stamp: ChainPosition,
    ) -> Result<(), MapRefusal> {
        if let Some(stamp) = self.stamp {
            return Err(MapRefusal::AlreadySeeded { stamp });
        }
        self.tick_data = tick_data;
        self.stamp = Some(stamp);
        Ok(())
    }

    /// The one apply path over a caller-owned tick map: the live feeder's door.
    ///
    /// The live host owns the rows and their clocks (its journal is the
    /// ordering record), so this door advances only the rows the movement
    /// touches — no phase, no stamp, no active-liquidity scalar. Grid alignment
    /// of the boundary ticks is the owning pool's ingest invariant; the owning
    /// door ([`Self::apply_canonical`]) is the one that can check it.
    pub fn apply_movement(tick_data: &mut HashMap<i32, LiquidityAtTick>, delta: &LiquidityDelta) {
        apply_rows(
            tick_data,
            delta.position.block(),
            delta.tick_lower,
            delta.tick_upper,
            delta.liquidity_delta,
        );
    }

    /// The one apply path: advance the map by a canonical delta.
    ///
    /// `feeder` names the door the delta arrived through (`"historical"` or
    /// `"live"`); the map's phase decides whether that feeder may advance it.
    /// A delta at or past a catch-up's target block moves the map to
    /// [`MapPhase::Live`].
    ///
    /// # Errors
    ///
    /// [`MapRefusal::Phase`] when the phase does not admit the feeder, and
    /// [`MapRefusal::Position`] when the delta's position is not strictly after
    /// the map's stamp.
    pub fn apply_canonical(
        &mut self,
        delta: &LiquidityDelta,
        feeder: Feeder,
    ) -> Result<(), MapRefusal> {
        if !self.phase.admits(feeder) {
            return Err(MapRefusal::Phase {
                phase: self.phase,
                feeder,
            });
        }
        if let Some(stamp) = self.stamp {
            if !delta.position.is_after(stamp) {
                return Err(MapRefusal::Position {
                    delta: delta.position,
                    stamp,
                });
            }
        }
        debug_assert!(
            delta.tick_lower.rem_euclid(self.tick_spacing) == 0
                && delta.tick_upper.rem_euclid(self.tick_spacing) == 0,
            "Invalid tick or spacing"
        );
        Self::apply_movement(&mut self.tick_data, delta);
        self.stamp = Some(delta.position);
        match self.phase {
            MapPhase::Cold => self.phase = MapPhase::Live,
            MapPhase::Historical { target_block } => {
                if delta.position.block() >= target_block {
                    self.phase = MapPhase::Live;
                }
            }
            MapPhase::Live => {}
        }
        Ok(())
    }
}

/// The one kernel call: every movement the module applies enters the tick-range
/// arithmetic here, with the in-range scalar suppressed (`u64::MAX` never
/// precedes the update block) so the door owns only the rows it was given.
fn apply_rows(
    tick_data: &mut HashMap<i32, LiquidityAtTick>,
    block: u64,
    tick_lower: i32,
    tick_upper: i32,
    liquidity_delta: I256,
) {
    let result = apply_liquidity_mapping_update(
        std::mem::take(tick_data),
        0,
        U128::ZERO,
        u64::MAX,
        block,
        tick_lower,
        tick_upper,
        liquidity_delta,
    );
    *tick_data = result.tick_data;
}

/// The historical feeder: canonical deltas derived from the chain's movement
/// statements over a range of blocks.
///
/// Catch-up and follow both enter the map through this feeder; the range it
/// carries is the span it was opened over, and the map's phase is what decides
/// whether an advance is a catch-up or a follow.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct HistoricalFeeder {
    from_block: u64,
    to_block: u64,
}

impl HistoricalFeeder {
    /// A feeder open over `[from_block, to_block]`.
    #[must_use]
    pub const fn new(from_block: u64, to_block: u64) -> Self {
        Self {
            from_block,
            to_block,
        }
    }

    /// The first block this feeder covers.
    #[must_use]
    pub const fn from_block(&self) -> u64 {
        self.from_block
    }

    /// The last block this feeder covers.
    #[must_use]
    pub const fn to_block(&self) -> u64 {
        self.to_block
    }

    /// Advance `map` by `delta` through the historical door.
    ///
    /// # Errors
    ///
    /// The map's own refusals ([`LiquidityMap::apply_canonical`]).
    pub fn feed(&self, map: &mut LiquidityMap, delta: &LiquidityDelta) -> Result<(), MapRefusal> {
        map.apply_canonical(delta, Feeder::Historical)
    }
}

/// A layer of pending movements on top of the canonical map.
///
/// Pending work is real but not canonical: it is what the mempool says is about
/// to happen, not what the chain said did. The layer can only produce an
/// [`OverlayView`] — a derived read — and there is deliberately no door from a
/// view back into a [`LiquidityMap`].
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct PendingOverlay {
    deltas: Vec<PendingDelta>,
}

impl PendingOverlay {
    /// An empty overlay.
    #[must_use]
    pub fn new() -> Self {
        Self::default()
    }

    /// Stage a pending movement on the layer.
    pub fn push(&mut self, delta: PendingDelta) {
        self.deltas.push(delta);
    }

    /// The pending movements this layer holds, in arrival order.
    #[must_use]
    pub fn pending(&self) -> &[PendingDelta] {
        &self.deltas
    }

    /// Derive the canonical map advanced by every pending movement.
    ///
    /// The derivation runs on a copy: the canonical map is untouched, and the
    /// returned view exposes reads only.
    #[must_use]
    pub fn view(&self, canonical: &LiquidityMap) -> OverlayView {
        let mut tick_data = canonical.tick_data().clone();
        for delta in &self.deltas {
            apply_rows(
                &mut tick_data,
                0,
                delta.tick_lower(),
                delta.tick_upper(),
                delta.liquidity_delta(),
            );
        }
        OverlayView { tick_data }
    }
}

/// A derived read of the canonical map advanced by a [`PendingOverlay`].
///
/// Never canonical: the rows are private, the type exposes no mutating accessor
/// and no door to a [`LiquidityMap`], so an overlay fact cannot reach the map.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct OverlayView {
    tick_data: HashMap<i32, LiquidityAtTick>,
}

impl OverlayView {
    /// The derived tick rows.
    #[must_use]
    pub const fn tick_data(&self) -> &HashMap<i32, LiquidityAtTick> {
        &self.tick_data
    }
}

/// The live feeder: real-time canonical deltas at the head, plus an overlay of
/// pending work.
///
/// The overlay rides beside the canonical map, never inside it: [`Self::feed`]
/// is this feeder's only canonical door and it is the same door the historical
/// feeder uses.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct LiveFeeder {
    overlay: PendingOverlay,
}

impl LiveFeeder {
    /// A live feeder with an empty overlay.
    #[must_use]
    pub fn new() -> Self {
        Self::default()
    }

    /// The feeder's pending overlay.
    #[must_use]
    pub const fn overlay(&self) -> &PendingOverlay {
        &self.overlay
    }

    /// The feeder's pending overlay, for staging work.
    pub fn overlay_mut(&mut self) -> &mut PendingOverlay {
        &mut self.overlay
    }

    /// Advance `map` by `delta` through the live door.
    ///
    /// # Errors
    ///
    /// The map's own refusals ([`LiquidityMap::apply_canonical`]).
    pub fn feed(&self, map: &mut LiquidityMap, delta: &LiquidityDelta) -> Result<(), MapRefusal> {
        map.apply_canonical(delta, Feeder::Live)
    }

    /// Derive the canonical map advanced by this feeder's pending overlay.
    #[must_use]
    pub fn view(&self, canonical: &LiquidityMap) -> OverlayView {
        self.overlay.view(canonical)
    }
}

#[cfg(test)]
#[expect(clippy::expect_used)]
mod tests {
    use super::*;

    fn mint(block: u64, log_index: u64, lower: i32, upper: i32, amount: i64) -> LiquidityDelta {
        LiquidityDelta::mint(
            ChainPosition::at_log(block, log_index),
            lower,
            upper,
            I256::try_from(amount).expect("amount fits I256"),
        )
    }

    fn seeded_map() -> LiquidityMap {
        let mut map = LiquidityMap::cold(10);
        map.seed(HashMap::new(), ChainPosition::at_block(100))
            .expect("a cold map seeds once");
        map
    }

    fn live_map() -> LiquidityMap {
        let mut map = seeded_map();
        map.begin_catch_up(101).expect("a cold map may catch up");
        map.apply_canonical(&mint(101, 1, -100, 100, 1_000), Feeder::Historical)
            .expect("a historical delta at the target block");
        assert_eq!(map.phase(), MapPhase::Live);
        map
    }

    #[test]
    fn a_cold_map_refuses_the_live_feeder() {
        let mut map = LiquidityMap::cold(10);
        let delta = mint(101, 1, -100, 100, 1_000);
        assert_eq!(
            map.apply_canonical(&delta, Feeder::Live),
            Err(MapRefusal::Phase {
                phase: MapPhase::Cold,
                feeder: Feeder::Live,
            })
        );
        assert!(map.tick_data().is_empty());
        assert_eq!(map.stamp(), None);
    }

    #[test]
    fn the_first_historical_delta_puts_a_cold_map_at_the_head() {
        let mut map = LiquidityMap::cold(10);
        map.apply_canonical(&mint(101, 1, -100, 100, 1_000), Feeder::Historical)
            .expect("a cold map admits the historical feeder");
        assert_eq!(map.phase(), MapPhase::Live);
        assert_eq!(map.stamp(), Some(ChainPosition::at_log(101, 1)));
        assert_eq!(map.tick_data().len(), 2);
    }

    #[test]
    fn a_historical_map_refuses_the_live_feeder() {
        let mut map = seeded_map();
        map.begin_catch_up(200).expect("a cold map may catch up");
        assert_eq!(
            map.apply_canonical(&mint(150, 1, -100, 100, 500), Feeder::Live),
            Err(MapRefusal::Phase {
                phase: MapPhase::Historical { target_block: 200 },
                feeder: Feeder::Live,
            })
        );
    }

    #[test]
    fn reaching_the_catch_up_target_moves_the_map_live() {
        let mut map = seeded_map();
        map.begin_catch_up(150).expect("a cold map may catch up");
        map.apply_canonical(&mint(120, 1, -100, 100, 500), Feeder::Historical)
            .expect("a delta inside the catch-up range");
        assert_eq!(map.phase(), MapPhase::Historical { target_block: 150 });
        map.apply_canonical(&mint(150, 2, -200, 200, 250), Feeder::Historical)
            .expect("a delta at the target block");
        assert_eq!(map.phase(), MapPhase::Live);
    }

    #[test]
    fn a_live_map_admits_both_feeders() {
        let mut map = live_map();
        map.apply_canonical(&mint(102, 1, -100, 100, 100), Feeder::Live)
            .expect("a live delta at the head");
        map.apply_canonical(&mint(102, 2, -300, 300, 100), Feeder::Historical)
            .expect("a historical delta may land on a live map");
        assert_eq!(map.stamp(), Some(ChainPosition::at_log(102, 2)));
    }

    #[test]
    fn a_duplicate_or_rewinding_position_is_refused() {
        let mut map = live_map();
        assert_eq!(
            map.apply_canonical(&mint(101, 1, -100, 100, 1_000), Feeder::Live),
            Err(MapRefusal::Position {
                delta: ChainPosition::at_log(101, 1),
                stamp: ChainPosition::at_log(101, 1),
            })
        );
        assert_eq!(
            map.apply_canonical(&mint(100, 9, -100, 100, 1_000), Feeder::Live),
            Err(MapRefusal::Position {
                delta: ChainPosition::at_log(100, 9),
                stamp: ChainPosition::at_log(101, 1),
            })
        );
    }

    #[test]
    fn a_seeded_map_refuses_a_second_seed() {
        let mut map = seeded_map();
        assert_eq!(
            map.seed(HashMap::new(), ChainPosition::at_block(200)),
            Err(MapRefusal::AlreadySeeded {
                stamp: ChainPosition::at_block(100),
            })
        );
    }

    #[test]
    fn a_live_map_refuses_to_begin_a_catch_up() {
        let mut map = live_map();
        assert_eq!(
            map.begin_catch_up(200),
            Err(MapRefusal::Phase {
                phase: MapPhase::Live,
                feeder: Feeder::Historical,
            })
        );
    }

    #[test]
    fn a_restored_map_takes_its_phase_from_its_stamp() {
        let warm =
            LiquidityMap::restored(10, HashMap::new(), Some(ChainPosition::at_block(500)), None);
        assert_eq!(warm.phase(), MapPhase::Live);

        let behind = LiquidityMap::restored(
            10,
            HashMap::new(),
            Some(ChainPosition::at_block(400)),
            Some(500),
        );
        assert_eq!(behind.phase(), MapPhase::Historical { target_block: 500 });

        let cold = LiquidityMap::restored(10, HashMap::new(), None, Some(500));
        assert_eq!(cold.phase(), MapPhase::Cold);
    }

    #[test]
    fn the_two_feeders_advance_one_map_to_identical_state() {
        let deltas = [
            mint(101, 1, -100, 100, 1_000),
            mint(102, 1, -200, 200, 400),
            LiquidityDelta::burn(
                ChainPosition::at_log(103, 1),
                -100,
                100,
                I256::try_from(250).expect("amount fits I256"),
            ),
        ];

        let mut historical = seeded_map();
        historical
            .begin_catch_up(103)
            .expect("a cold map may catch up");
        let feeder = HistoricalFeeder::new(101, 103);
        for delta in &deltas {
            feeder
                .feed(&mut historical, delta)
                .expect("a historical delta in range");
        }
        assert_eq!(historical.phase(), MapPhase::Live);

        let mut live = seeded_map();
        live.begin_catch_up(101).expect("a cold map may catch up");
        let mut live_feeder = LiveFeeder::new();
        live_feeder.overlay_mut().push(PendingDelta::new(
            -500,
            500,
            I256::try_from(9_000).expect("amount fits I256"),
        ));
        HistoricalFeeder::new(101, 101)
            .feed(&mut live, &deltas[0])
            .expect("a historical delta at the target block");
        assert_eq!(live.phase(), MapPhase::Live);
        for delta in &deltas[1..] {
            live_feeder.feed(&mut live, delta).expect("a live delta");
        }

        assert_eq!(
            historical.tick_data(),
            live.tick_data(),
            "the two feeders must advance one map"
        );
        assert_eq!(historical.stamp(), live.stamp());
        assert_eq!(historical.phase(), live.phase());

        let before = live.clone();
        let view = live_feeder.view(&live);
        assert_ne!(
            view.tick_data(),
            live.tick_data(),
            "the overlay's derived view must reflect the pending movement"
        );
        assert_eq!(
            live, before,
            "an overlay can never advance the canonical map"
        );
    }

    #[test]
    fn an_overlay_view_cannot_be_read_back_into_the_map() {
        let mut feeder = LiveFeeder::new();
        feeder.overlay_mut().push(PendingDelta::new(
            -100,
            100,
            I256::try_from(50).expect("amount fits I256"),
        ));
        let map = live_map();
        let canonical_gross = map.tick_data()[&-100].liquidity_gross;
        let view = feeder.view(&map);
        assert_eq!(
            view.tick_data()[&-100].liquidity_gross,
            canonical_gross + U128::from(50u128),
            "the derived view carries the pending movement"
        );
        assert_eq!(
            map.tick_data()[&-100].liquidity_gross,
            canonical_gross,
            "the canonical map holds only what the chain stated"
        );
        assert_eq!(feeder.overlay().pending().len(), 1);
    }

    #[test]
    fn chain_position_orders_by_block_then_log_index() {
        let block_only = ChainPosition::at_block(5);
        let first = ChainPosition::at_log(5, 1);
        let second = ChainPosition::at_log(5, 2);
        let later_block = ChainPosition::at_block(6);

        assert!(!block_only.is_after(block_only));
        assert!(first.is_after(block_only), "a log index follows its block");
        assert!(!block_only.is_after(first), "the block precedes its logs");
        assert!(second.is_after(first));
        assert!(!first.is_after(second));
        assert!(later_block.is_after(second));
        assert!(!second.is_after(later_block));
    }
}
