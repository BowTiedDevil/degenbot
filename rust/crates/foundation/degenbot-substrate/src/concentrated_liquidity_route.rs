//! The single authoritative routing table for decoded concentrated liquidity
//! pool events (ADR-038).
//!
//! This module collapses event-fate policy into ONE exhaustive match keyed on
//! `(phase, pool presence, event kind)` — adding a variant to any axis is a
//! compile error here, which is the entire point.
//!
//! Callers (dispatcher, backfill applier) become transport: decode → ask the
//! table → execute the returned [`RouteAction`]. No caller may pre-judge an
//! event's fate from its own cheaper copy of the policy.

use degenbot_pools::RegistrationLifecycle;

/// Which phase of the bot lifecycle produced the event — selects the buffer
/// family and whether direct application is even legal.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum Phase {
    /// Snapshot→WS gap replay (`eth_getLogs(S+1..W)`) before/around crawl:
    /// events land in the never-expired backfill buffer for staged
    /// application at registration.
    Backfill,
    /// Live websocket stream: events land in the cutoff-gated pump buffer or
    /// apply directly.
    Live,
}

/// Pool presence as seen by the router: `RegistrationLifecycle` covers only
/// registered pools; "not in `BotState` at all" is its own row of the table
/// (the staged-mutation row), not an `Option` the caller gets to interpret.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum PoolPresence {
    /// No `BotState` entry yet — crawl has not reached this pool.
    Unregistered,
    /// Registered `Tracked` pool in the two-step verify-then-live lifecycle
    /// (including a pool whose pin was incomplete and whose verification is
    /// still owed): events defer to the pump buffer so the pin cannot outrun
    /// `last_complete_block`.
    Quarantined,
    /// Registered and verified: steady-state direct application.
    Live,
}

impl PoolPresence {
    /// Map a registration lookup to presence. `None` = not in `BotState`.
    ///
    /// `VerificationDeferred` routes exactly like `Quarantined`: the pool owes a
    /// verification, so its live events keep deferring to the pump buffer until
    /// a later lifecycle call pins a complete map and promotes it.
    #[must_use]
    pub fn from_lifecycle(lifecycle: Option<RegistrationLifecycle>) -> Self {
        match lifecycle {
            Some(
                RegistrationLifecycle::Quarantined | RegistrationLifecycle::VerificationDeferred,
            ) => Self::Quarantined,
            Some(RegistrationLifecycle::Live) => Self::Live,
            None => Self::Unregistered,
        }
    }
}

/// What the event does to state, at table resolution time. Scalar-refresh
/// events (V2 Sync, V3/V4 Swap) rewrite head scalars; liquidity events
/// (V3 `Mint`/`Burn`, V4 `ModifyLiquidity`) mutate `tick_data` — the distinction
/// matters because tick data CANNOT be retro-supplied by a later DB-row
/// load, while scalars can (that trust assumption is named explicitly on
/// the `NoOp` rows).
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum EventKind {
    /// V2 Sync / V3 Swap / V4 Swap: scalar payload, re-seedable from DB row.
    ScalarRefresh,
    /// V3 `Mint`/`Burn` / V4 `ModifyLiquidity`: tick-map mutation, must not be lost.
    TickMutation,
}

/// Which physical buffer receives a staged event. The dual-buffer split is
/// load-bearing: backfill drains fully at registration, while the pump buffer
/// drains the portion up to the tombstone cutoff and flushes its whole tail at
/// `set_*_pool_live`.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum BufferKind {
    /// Never-expired snapshot-gap buffer; drained by `apply_backfill_buffer_*`
    /// during registration.
    Backfill,
    /// Live WS buffer; drained by `apply_pump_buffer_*` up to the completeness
    /// cutoff, retained tail flushed at `set_*_pool_live`.
    Pump,
}

/// Why an event was deliberately dropped. Dropping requires naming a reason —
/// the compiler-enforced antidote to the historical silent drop, where "no-op"
/// was inferred instead of chosen.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum NoOpReason {
    /// Unregistered pool, scalar-refresh event: the payload is re-seeded
    /// wholesale from the DB row at registration. TRUST ASSUMPTION: the row
    /// is fresh enough. Liquidity events NEVER take this path — they stage
    /// into a buffer instead (tick data cannot be retro-supplied).
    ScalarReseedAtRegistration,
}

/// Execution result after a caller routed one event through [`route_action`]
/// and applied the returned [`RouteAction`]. `Applied` carries the affected
/// `pool_id` so callers can run subscriber notify; buffered/no-op outcomes
/// carry no id (nothing was mutated).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ApplyOutcome {
    /// Applied directly to registered pool state.
    Applied(u64),
    /// Staged into the named buffer.
    Buffered(BufferKind),
    /// Deliberately dropped (reason names the trust assumption).
    NoOp(NoOpReason),
    /// Refused by the live dispatch caller: the strict sparse-word gate
    /// (`pump.strict_sparse_apply`) will not apply a tick mutation over a
    /// bitmap word this pool has not checked — the event's boundary tick would
    /// journal priors for a region whose other initialized ticks are absent.
    ///
    /// The live dispatch caller
    /// ([`crate::sparse_apply_gate::route_with_word_fetch`]) backfills `word`
    /// through the pool's stored tick-data fetcher (staged fetch, no state lock
    /// held) and re-routes the SAME event. A word that cannot be backfilled (no
    /// stored fetcher, or a failed fetch) leaves this refusal standing: the
    /// event is never applied over the unknown region. The backfill applier
    /// (`BotState::process_backfill_logs`) does not backfill: it logs a warning,
    /// applies nothing, and lets the chunk expire its buffers, so for that
    /// caller the refusal is a drop.
    MissingTickWord {
        /// The pool whose tick map was not mutated.
        pool_id: u64,
        /// The first boundary word the pool has not checked.
        word: i32,
    },
}

/// The verdict for one decoded event. Total: no implicit drop path exists.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum RouteAction {
    /// Apply directly to registered pool state now.
    ApplyDirect,
    /// Stage into the named buffer for later application.
    Buffer(BufferKind),
    /// Deliberately do nothing; the reason names the trust assumption.
    Drop(NoOpReason),
}

/// THE routing table. Every `(Phase, PoolPresence, EventKind)` combination
/// has exactly one row; adding any axis variant without adding rows fails to
/// compile here. This function is the ONLY component allowed to decide an
/// event's fate — callers execute, they do not pre-judge.
///
/// Row notes:
/// - Backfill × Quarantined × `ScalarRefresh` routes to the PUMP buffer (not
///   backfill): it mirrors the historical behavior of the live swap apply's
///   quarantine arm, which buffers via `buffer_pump`. Preserved verbatim;
///   revisit only with a soak-backed reason.
/// - Backfill × {Unregistered, Quarantined} × `TickMutation` stages into the
///   BACKFILL buffer: drained fully at registration, matching
///   `buffer_backfill_v3_liquidity_update`.
/// - Live × Unregistered × `TickMutation` is the staged-mutation row: it MUST stage
///   into the pump buffer, never an implicit drop.
// The per-cell rows are deliberate: this IS the table — merging arms would
// hide which cell each behavior belongs to.
#[expect(clippy::match_same_arms)]
#[must_use]
pub fn route_action(phase: Phase, presence: PoolPresence, kind: EventKind) -> RouteAction {
    match (phase, presence, kind) {
        // Registered-and-live pools apply directly in every phase.
        (_, PoolPresence::Live, _) => RouteAction::ApplyDirect,

        // Backfill phase: tick mutations always stage (backfill buffer);
        // scalars for unregistered pools rely on the row re-seed.
        (Phase::Backfill, PoolPresence::Unregistered, EventKind::TickMutation) => {
            RouteAction::Buffer(BufferKind::Backfill)
        }
        (Phase::Backfill, PoolPresence::Unregistered, EventKind::ScalarRefresh) => {
            RouteAction::Drop(NoOpReason::ScalarReseedAtRegistration)
        }
        (Phase::Backfill, PoolPresence::Quarantined, EventKind::TickMutation) => {
            RouteAction::Buffer(BufferKind::Backfill)
        }
        (Phase::Backfill, PoolPresence::Quarantined, EventKind::ScalarRefresh) => {
            RouteAction::Buffer(BufferKind::Pump)
        }

        // Live phase: everything for a not-yet-steady pool defers to the
        // pump buffer; unregistered scalar refreshes still lean on the row
        // re-seed (documented trust).
        (Phase::Live, PoolPresence::Unregistered, EventKind::TickMutation) => {
            RouteAction::Buffer(BufferKind::Pump)
        }
        (Phase::Live, PoolPresence::Unregistered, EventKind::ScalarRefresh) => {
            RouteAction::Drop(NoOpReason::ScalarReseedAtRegistration)
        }
        (Phase::Live, PoolPresence::Quarantined, EventKind::TickMutation) => {
            RouteAction::Buffer(BufferKind::Pump)
        }
        (Phase::Live, PoolPresence::Quarantined, EventKind::ScalarRefresh) => {
            RouteAction::Buffer(BufferKind::Pump)
        }
    }
}

/// How the registration pin's freshness claim is corroborated. The pin may
/// only claim block B when something INDEPENDENT of the imported DB-row stamp
/// witnessed state at/beyond B: either the tombstone-confirmed WS delivery
/// horizon (`cutoff` — every relevant event <= it was routed),
/// or an engine-witnessed event for THIS pool (highest routed event block).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum PinProvenance {
    /// `liquidity_clock <= cutoff`: fully covered by tombstone-confirmed
    /// delivery.
    CorroboratedByDelivery,
    /// Beyond the delivery horizon but within engine-witnessed events for
    /// this pool.
    WitnessedBeyondCutoff,
    /// Rests solely on the external seed stamp:
    /// - `witnessed_horizon == 0`: expected startup shape (fresh seed, no
    ///   events routed yet) — benign, DEBUG-level interest.
    /// - `witnessed_horizon > 0`: RE-SEED AFTER ACTIVITY — exactly the
    ///   lie shape (engine personally processed older events, then a
    ///   stamp arrived claiming fresher content). LOUD warn warranted.
    SeedTrustOnly { witnessed_horizon: u64 },
}

/// Classify a pin's freshness claim against corroborating evidence.
#[must_use]
pub fn pin_provenance_verdict(
    liquidity_clock: u64,
    cutoff: u64,
    witnessed_horizon: u64,
) -> PinProvenance {
    if liquidity_clock <= cutoff {
        return PinProvenance::CorroboratedByDelivery;
    }
    if witnessed_horizon >= liquidity_clock && witnessed_horizon > 0 {
        return PinProvenance::WitnessedBeyondCutoff;
    }
    PinProvenance::SeedTrustOnly { witnessed_horizon }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Every cell of the 2×3×2 table is pinned to its expected verdict, so a
    /// routing row that changes behavior fails here instead of passing as a
    /// mere no-panic call.
    #[test]
    fn route_table_covers_every_cell() {
        use BufferKind::{Backfill, Pump};
        use NoOpReason::ScalarReseedAtRegistration;
        use RouteAction::{ApplyDirect, Buffer, Drop};
        let expected = [
            (
                (
                    Phase::Backfill,
                    PoolPresence::Unregistered,
                    EventKind::ScalarRefresh,
                ),
                Drop(ScalarReseedAtRegistration),
            ),
            (
                (
                    Phase::Backfill,
                    PoolPresence::Unregistered,
                    EventKind::TickMutation,
                ),
                Buffer(Backfill),
            ),
            (
                (
                    Phase::Backfill,
                    PoolPresence::Quarantined,
                    EventKind::ScalarRefresh,
                ),
                Buffer(Pump),
            ),
            (
                (
                    Phase::Backfill,
                    PoolPresence::Quarantined,
                    EventKind::TickMutation,
                ),
                Buffer(Backfill),
            ),
            (
                (
                    Phase::Backfill,
                    PoolPresence::Live,
                    EventKind::ScalarRefresh,
                ),
                ApplyDirect,
            ),
            (
                (Phase::Backfill, PoolPresence::Live, EventKind::TickMutation),
                ApplyDirect,
            ),
            (
                (
                    Phase::Live,
                    PoolPresence::Unregistered,
                    EventKind::ScalarRefresh,
                ),
                Drop(ScalarReseedAtRegistration),
            ),
            (
                (
                    Phase::Live,
                    PoolPresence::Unregistered,
                    EventKind::TickMutation,
                ),
                Buffer(Pump),
            ),
            (
                (
                    Phase::Live,
                    PoolPresence::Quarantined,
                    EventKind::ScalarRefresh,
                ),
                Buffer(Pump),
            ),
            (
                (
                    Phase::Live,
                    PoolPresence::Quarantined,
                    EventKind::TickMutation,
                ),
                Buffer(Pump),
            ),
            (
                (Phase::Live, PoolPresence::Live, EventKind::ScalarRefresh),
                ApplyDirect,
            ),
            (
                (Phase::Live, PoolPresence::Live, EventKind::TickMutation),
                ApplyDirect,
            ),
        ];
        assert_eq!(expected.len(), 12, "2 phases × 3 presences × 2 kinds");
        for ((phase, presence, kind), verdict) in expected {
            assert_eq!(
                route_action(phase, presence, kind),
                verdict,
                "routing row {phase:?}/{presence:?}/{kind:?}"
            );
        }
    }

    /// THE STAGED-MUTATION ROW: a live-phase tick mutation for a not-yet-registered
    /// pool MUST stage into the pump buffer, never an implicit drop at the
    /// dispatcher funnel — this test exists so that inference cannot return.
    #[test]
    fn fuwyur_row_live_unregistered_tick_mutation_buffers() {
        assert_eq!(
            route_action(
                Phase::Live,
                PoolPresence::Unregistered,
                EventKind::TickMutation
            ),
            RouteAction::Buffer(BufferKind::Pump),
            "regression: live-window tick mutations for unregistered pools \
             must stage into the pump buffer, never drop"
        );
    }

    /// Drops may only target scalar refreshes — tick mutations are never
    /// droppable anywhere in the table (they cannot be retro-supplied).
    #[test]
    fn drops_only_target_scalar_refresh_events() {
        for &p in &[Phase::Backfill, Phase::Live] {
            for &presence in &[
                PoolPresence::Unregistered,
                PoolPresence::Quarantined,
                PoolPresence::Live,
            ] {
                assert_ne!(
                    route_action(p, presence, EventKind::TickMutation),
                    RouteAction::Drop(NoOpReason::ScalarReseedAtRegistration),
                    "tick mutations are never droppable ({p:?}, {presence:?})"
                );
            }
        }
    }

    /// Live pools always apply directly, regardless of phase or kind.
    #[test]
    fn live_presence_always_applies_direct() {
        for &p in &[Phase::Backfill, Phase::Live] {
            for &k in &[EventKind::ScalarRefresh, EventKind::TickMutation] {
                assert_eq!(
                    route_action(p, PoolPresence::Live, k),
                    RouteAction::ApplyDirect
                );
            }
        }
    }

    /// Pin provenance: clock covered by tombstone-confirmed delivery.
    #[test]
    fn pin_provenance_corroborated_by_delivery() {
        assert_eq!(
            pin_provenance_verdict(100, 110, 0),
            PinProvenance::CorroboratedByDelivery
        );
        assert_eq!(
            pin_provenance_verdict(110, 110, 0),
            PinProvenance::CorroboratedByDelivery
        );
    }

    /// Pin provenance: beyond delivery but within engine-witnessed events.
    #[test]
    fn pin_provenance_witnessed_beyond_cutoff() {
        assert_eq!(
            pin_provenance_verdict(105, 100, 110),
            PinProvenance::WitnessedBeyondCutoff
        );
    }

    /// THE STALE-HORIZON LIE SHAPE: engine witnessed events up to block 60 (its own
    /// applied history), then an external stamp claims freshness at 105 with
    /// empty buffers and no corroborating delivery. Must classify as
    /// `SeedTrustOnly` with a non-zero horizon so the pin seam can warn loudly.
    #[test]
    fn pin_provenance_seed_trust_only_flags_fuyur_lie_shape() {
        assert_eq!(
            pin_provenance_verdict(105, 100, 60),
            PinProvenance::SeedTrustOnly {
                witnessed_horizon: 60
            }
        );
        // Benign startup shape: fresh seed, nothing witnessed yet.
        assert_eq!(
            pin_provenance_verdict(105, 100, 0),
            PinProvenance::SeedTrustOnly {
                witnessed_horizon: 0
            }
        );
    }

    /// Presence mapping: `None` lifecycle is Unregistered (the blind
    /// spot made a first-class value), not something callers get to interpret.
    #[test]
    fn none_lifecycle_maps_to_unregistered() {
        assert_eq!(
            PoolPresence::from_lifecycle(None),
            PoolPresence::Unregistered
        );
        assert_eq!(
            PoolPresence::from_lifecycle(Some(RegistrationLifecycle::Quarantined)),
            PoolPresence::Quarantined
        );
        assert_eq!(
            PoolPresence::from_lifecycle(Some(RegistrationLifecycle::Live)),
            PoolPresence::Live
        );
        assert_eq!(
            PoolPresence::from_lifecycle(Some(RegistrationLifecycle::VerificationDeferred)),
            PoolPresence::Quarantined,
            "a deferred pool owes a verification, so it routes (and buffers) like a quarantined one"
        );
    }
}
