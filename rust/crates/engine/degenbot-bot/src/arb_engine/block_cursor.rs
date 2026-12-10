//! The engine block cursor — the ONE owner of the
//! engine-side block-coordinate residue of the arb engine.
//!
//! Completes ADR-041 §3 item 5's anchor-soup fold on the engine side (no ADR
//! change — the §3 data-plane answer, one block coordinate carried on the
//! epoch context, already landed; what remained was
//! exactly this engine-side residue). The four block coordinates that used
//! to live as free-floating engine fields move into one [`BlockCursor`],
//! and every advance rule lives in one place.
//!
//! ## Folded sites (each was a hand-written advance)
//!
//! - engine struct (`arb_engine/mod.rs`): the four field defs + their
//!   init (`results_block`, `last_processed_block`, `last_solved_block`,
//!   `has_logs_this_block`) → one `cursor: BlockCursor`.
//! - the retired `event_routing.rs::finalize_block` (now
//!   `engine_stages.rs::StageHandlers::on_finalize`): the hand-written
//!   guarded four-field transition → [`BlockCursor::finalize`].
//! - the retired `event_routing.rs::solve_dirty` / `process_updates` tails
//!   (now `engine_stages.rs::run_engine_cycle` / the `mod.rs` `process_updates`
//!   test harness) and `lifecycle.rs::set_last_processed_block`: unconditional
//!   `last_processed_block = Some(n)` writes →
//!   [`BlockCursor::advance_processed`].
//! - `solve_cycle/` solve stamps (the empty-fanout early return, the
//!   detached enqueue tail, the in-cycle tail) and
//!   `lifecycle.rs::solve_all_paths`: unconditional `results_block = n`
//!   writes → [`BlockCursor::advance_solved`].
//! - `lifecycle.rs::set_solve_anchor`: the resume-time cold-start
//!   only-if-zero seed → a plain [`BlockCursor::advance_solved`] (monotone
//!   subsumes the only-if-zero semantics).
//! - `lifecycle.rs::set_last_solved_block` (ADR-006 D4 mid-flight inherit)
//!   → monotone [`BlockCursor::advance_solved_boundary`]
//!   (behavior-preserving: the engine starts at 0 and production stamps
//!   are non-decreasing).
//! - `delivery_policy.rs::diff_and_send`: re-derived
//!   `anchored = results_block != 0` → consumes
//!   [`BlockCoordinates::is_anchored`] handed over by the engine.
//!
//! ## The monotone discipline
//!
//! Every advance is monotone-max: a stamp can move a coordinate forward,
//! never backward. The resume-time cold-start anchor seed is a plain
//! advance — "never regress" by construction, including a late detached
//! stamp.
//!
//! ## The ONE intentional behavior strengthening
//!
//! A late/stale stamp can no longer regress `results_block` (the
//! review's Q6 decision; pinned by
//! `tests::late_solve_stamp_cannot_regress_results_anchor`): the solve
//! stamps were unconditional writes, so a stale cycle (a lagging drain
//! entry, a re-fired boundary, a detached straggler) could drag the publish
//! anchor backwards and re-emit a batch at a regressed `solve_block`.
//! [`BlockCursor::advance_solved`] clamps at the max. Everything else here
//! is behavior-preserving.
/// The engine block cursor — one owner of the engine-side block-coordinate
/// residue (the module docs carry the fold map, the monotone
/// discipline, and the one intentional strengthening).
//
// The field names are the settled interface — the pre-cursor engine
// field names carried over verbatim (GLOSSARY.md "Engine block cursor"). The
// solve anchor's exact identity rides beside its block stamp.
#[derive(Debug, Default)]
pub(crate) struct BlockCursor {
    /// The solve-anchor stamp: the block the MOST RECENT solve
    /// cycle ran anchored on — the solve-anchor resolution (request block
    /// floored by the pool-state head, see
    /// `crate::bot_core::solve_anchor`), published as every batch's
    /// `solve_block` and stamped on the cycle span as `cycle.solve_block` —
    /// together with that block's exact identity.
    results: ResultsCursor,
    /// Last block number processed by the engine (a solve cycle or a
    /// finalize boundary). `None` means no block has been processed yet.
    /// Used by the pump to determine the backfill boundary on startup, and
    /// by the sim-diag snapshot as the engine's last-applied block.
    last_processed_block: Option<u64>,
    /// The last block this engine's `finalize_block` guard advanced past
    /// (i.e. the last block whose boundary transition completed). Owned by
    /// the engine (the pump's `&mut` out-params are retired). Initialize
    /// to `0` so the first header/tombstone
    /// `finalize_block(block > 0)` fires; survives a mid-flight engine
    /// joining the pump (ADR-006 D4). The one-shot finalize guard lives on
    /// this.
    last_solved_block: u64,
    /// Whether any forward log applied since the last [`Self::finalize`].
    /// `true` after `record_logs()` (the pump's forward-log path), cleared
    /// by `finalize`. Owned by the engine.
    has_logs_this_block: bool,
}
/// The solve-anchor stamp as ONE value: the block the most recent solve cycle
/// ran anchored on, plus that block's exact identity when that solve resolved
/// one.
///
/// The halves move together — [`ResultsCursor::advanced_to`] is the ONE rule —
/// so no reader can see a height paired with another solve's hash, and no
/// writer can advance one half alone.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
struct ResultsCursor {
    /// The solve-anchor stamp (`0` = cold start, no solve yet).
    block: u64,
    /// The exact anchor of `block`, when the solve that stamped it was resolved
    /// from a state view naming that block.
    anchor: Option<degenbot_core::canonical_head::ChainAnchor>,
}
impl ResultsCursor {
    /// The stamp ONE solve resolved: the block and its identity come from that
    /// single `SolveAnchor`, never from two resolves.
    fn of_solve(anchor: &crate::bot_core::solve_anchor::SolveAnchor) -> Self {
        Self {
            block: anchor.block(),
            anchor: anchor.exact(),
        }
    }
    /// Whether a real solve has anchored the stamp (`0` = cold start).
    const fn is_anchored(self) -> bool {
        self.block != 0
    }
    /// The ONE monotone rule for the stamp. A later height is adopted WHOLE
    /// (block and identity together), an equal height keeps a known identity
    /// (`incoming` may name what an earlier stamp could not, and never clears
    /// one), and an earlier height never regresses a real solve's stamp.
    fn advanced_to(self, incoming: Self) -> Self {
        match incoming.block.cmp(&self.block) {
            std::cmp::Ordering::Greater => incoming,
            std::cmp::Ordering::Equal => Self {
                block: self.block,
                anchor: incoming.anchor.or(self.anchor),
            },
            std::cmp::Ordering::Less => self,
        }
    }
}
/// One coherent reading of the engine block cursor: the solve-anchor stamp,
/// the processed boundary, the solved boundary, and the forward-log flag.
///
/// The cursor hands this value out in ONE call ([`BlockCursor::coordinates`])
/// instead of per-coordinate accessors, so a reader sees a consistent snapshot
/// and the derivation of a coordinate (e.g. "anchored") has exactly one home.
// The `_block` postfix is the settled vocabulary the cursor's coordinates carried
// before the fold (the same names `BlockCursor` keeps).
pub(crate) struct BlockCoordinates {
    /// The solve-anchor stamp (`0` = cold start, no solve yet).
    pub(crate) results_block: u64,
    /// The solve anchor's exact identity, when the stamp's solve resolved one.
    pub(crate) results_anchor: Option<degenbot_core::canonical_head::ChainAnchor>,
    /// The processed boundary (`None` = nothing processed yet).
    pub(crate) last_processed_block: Option<u64>,
    /// The solved boundary (the finalize one-shot guard's left side).
    #[cfg_attr(not(test), expect(dead_code))]
    pub(crate) last_solved_block: u64,
    /// Whether any forward log applied since the last finalize.
    #[cfg_attr(not(test), expect(dead_code))]
    pub(crate) has_logs_this_block: bool,
}

impl BlockCoordinates {
    /// Whether a real solve has anchored `results_block` (`!= 0`): the
    /// delivery policy's publish gate (a 0 anchor would sim at block 0 —
    /// the 0x841820 code-less panic) and the sim-diag solve-block fallback
    /// condition. The cursor owns the derivation; no reader re-derives it
    /// from the raw integer.
    #[must_use]
    pub(crate) const fn is_anchored(&self) -> bool {
        self.results_block != 0
    }
}

impl BlockCursor {
    /// The guarded combined finalize transition — the engine's
    /// `finalize_block` boundary. The `block > last_solved_block` guard is
    /// load-bearing: it makes the boundary advance one-shot
    /// even when the tombstone re-fires for an already-finalized block.
    ///
    /// On fire: `last_solved_block = block`, `has_logs_this_block = false`,
    /// and `last_processed_block = Some(block)`. Returns whether it fired so
    /// the engine keeps the terminal publish inside the same guard.
    ///
    /// The SOLVE-ANCHOR stamp is not advanced once a solve has anchored it: a
    /// boundary carries a height but no identity, and the stamp's two halves
    /// move together, so adopting the height would either pair this solve's
    /// hash with a later block or drop the identity entirely. The boundary only
    /// seeds an UNANCHORED cursor (the cold start's first terminal batch);
    /// every later batch keeps naming the block its figures were solved
    /// against.
    ///
    /// The processed-cursor write is monotone too: the finalize is
    /// tombstone-dispatched and runs while the successor block's log burst
    /// is being applied (the interleave), so a solve at N+1 can
    /// already have advanced `last_processed_block` past N and a late
    /// finalize(N) must not drag it back.
    pub(crate) fn finalize(&mut self, block: u64) -> bool {
        if block <= self.last_solved_block {
            return false;
        }
        self.last_solved_block = block;
        self.has_logs_this_block = false;
        self.last_processed_block = Some(self.last_processed_block.unwrap_or(0).max(block));
        if !self.results.is_anchored() {
            self.results = self.results.advanced_to(ResultsCursor {
                block,
                anchor: None,
            });
        }
        true
    }
    /// Monotone processed-cursor advance (`last_processed_block`): stores
    /// `Some(max(prev, block))` — a late/stale entry can never move the
    /// processed boundary backwards.
    pub(crate) fn advance_processed(&mut self, block: u64) {
        let prev = self.last_processed_block.unwrap_or(0);
        self.last_processed_block = Some(prev.max(block));
    }
    /// The solve-anchor stamp (`results_block`): monotone-max, so a
    /// late/stale stamp can never regress a real solve's anchor (the ONE
    /// intentional strengthening — see the module docs).
    ///
    /// This also subsumes the resume-time cold-start seed
    /// (`set_solve_anchor`'s old only-if-zero guard): seeding the settled
    /// resume boundary is a plain advance, and "never regress" holds by
    /// construction — once a real solve has established a (possibly
    /// higher) anchor, no seed can pull it back.
    pub(crate) fn advance_solved(&mut self, anchor: &crate::bot_core::solve_anchor::SolveAnchor) {
        // The block and the identity are ONE value: a solve's stamp is adopted
        // (or refused) whole, so the published pair always names one resolve.
        self.results = self.results.advanced_to(ResultsCursor::of_solve(anchor));
    }
    /// Monotone solved-boundary advance (`last_solved_block`) — the
    /// ADR-006 D4 mid-flight-inherit stamp (a late engine inherits the
    /// pump's current solved block on join). Behavior-preserving: the
    /// engine starts at 0 and the production stamps are non-decreasing.
    pub(crate) fn advance_solved_boundary(&mut self, block: u64) {
        self.last_solved_block = self.last_solved_block.max(block);
    }
    /// Record that at least one forward log applied this block (cleared by
    /// the next [`Self::finalize`]).
    pub(crate) fn record_logs(&mut self) {
        self.has_logs_this_block = true;
    }
    /// The ONE read door: the cursor's four block coordinates as one value.
    ///
    /// A reader that needs several coordinates takes one reading of the whole
    /// cursor, so it can never mix coordinates captured across different
    /// advances.
    #[must_use]
    pub(crate) const fn coordinates(&self) -> BlockCoordinates {
        BlockCoordinates {
            results_block: self.results.block,
            results_anchor: self.results.anchor,
            last_processed_block: self.last_processed_block,
            last_solved_block: self.last_solved_block,
            has_logs_this_block: self.has_logs_this_block,
        }
    }
    /// White-box test seam: byte-identical replacement for the
    /// tests' direct `engine.results_block = n` writes (the field moved
    /// into the cursor). Plain assignment on purpose — tests force an
    /// arbitrary anchor state; production advances stay monotone. The PAIR is
    /// written together: a forced height carries no identity, so no fixture can
    /// leave an earlier solve's anchor sitting on this stamp.
    #[cfg(test)]
    pub(crate) fn set_results_block_for_test(&mut self, block: u64) {
        self.results = ResultsCursor {
            block,
            anchor: None,
        };
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::bot_core::solve_anchor::SolveAnchor;
    use alloy::primitives::B256;
    use degenbot_core::canonical_head::ChainAnchor;

    /// The chain identity of `number`: every field named, so the anchor is a
    /// real identity rather than an absence.
    #[expect(clippy::expect_used)]
    fn identity(number: u64) -> ChainAnchor {
        ChainAnchor::new(1, number, B256::from([0xaa; 32]), B256::from([0x99; 32]))
            .expect("the fixture names every identity field")
    }

    /// The anchor a solve at `block` resolved when the state view named that
    /// block's header.
    fn solved(block: u64) -> SolveAnchor {
        let mut core = degenbot_substrate::BotState::new();
        core.set_state_anchor(identity(block));
        let anchor = SolveAnchor::resolve(block, &core);
        assert_eq!(
            anchor.exact(),
            Some(identity(block)),
            "fixture: the view names the solved block"
        );
        anchor
    }

    /// The finalize boundary must never break the solve-anchor pair: the height
    /// and its identity are ONE value, so an advance whose own height has no
    /// identity would either pair this solve's hash with a later block (the
    /// break this pins) or drop the identity entirely. The boundary therefore
    /// refuses the advance once a solve has anchored the stamp, and seeds the
    /// stamp only while nothing is anchored.
    #[test]
    fn finalize_ahead_of_the_last_solve_keeps_the_anchor_pair_whole() {
        let mut cursor = BlockCursor::default();
        cursor.advance_solved(&solved(100));
        let anchored = cursor.coordinates();
        assert_eq!(anchored.results_block, 100);
        assert_eq!(
            anchored.results_anchor,
            Some(identity(100)),
            "the solve's identity rides its own height"
        );

        // A boundary AHEAD of the last solved block.
        assert!(cursor.finalize(101), "the boundary advance still fires");
        let after = cursor.coordinates();
        assert_eq!(after.last_solved_block, 101, "the solved boundary advanced");
        assert_eq!(after.last_processed_block, Some(101));
        assert_eq!(
            after.results_block, 100,
            "the boundary refuses to move the solve stamp: it has no identity for 101"
        );
        assert_eq!(
            after.results_anchor.map(|anchor| anchor.number()),
            Some(after.results_block),
            "the stamp's halves always name one block"
        );

        // The cold-start arm still seeds: an unanchored cursor takes the
        // boundary's height because it has no identity to lose.
        let mut cold = BlockCursor::default();
        assert!(cold.finalize(7));
        let seeded = cold.coordinates();
        assert_eq!(
            seeded.results_block, 7,
            "the first terminal batch is stamped at the boundary"
        );
        assert!(
            seeded.results_anchor.is_none(),
            "a boundary names no identity, and invents none"
        );

        // A later solve still advances the WHOLE value, and a stale stamp still
        // never regresses it.
        assert!(cursor.finalize(102));
        cursor.advance_solved(&solved(103));
        let advanced = cursor.coordinates();
        assert_eq!(advanced.results_block, 103);
        assert_eq!(advanced.results_anchor, Some(identity(103)));
        cursor.advance_solved(&solved(50));
        let stale = cursor.coordinates();
        assert_eq!(stale.results_block, 103, "a stale stamp never regresses");
        assert_eq!(
            stale.results_anchor,
            Some(identity(103)),
            "and it never repaints the identity with a stale block's"
        );
    }

    /// One height, one identity: a re-stamped solve at the SAME height may name
    /// what the earlier stamp could not, and never clears a known anchor.
    #[test]
    fn a_same_height_restamp_may_name_an_unnamed_block_but_never_clears_one() {
        let mut cursor = BlockCursor::default();
        cursor.advance_solved(&SolveAnchor::at(40));
        assert!(
            cursor.coordinates().results_anchor.is_none(),
            "a stamp with no state identity names no hash"
        );
        cursor.advance_solved(&solved(40));
        assert_eq!(
            cursor.coordinates().results_anchor,
            Some(identity(40)),
            "the later stamp names the block the earlier one could not"
        );
        cursor.advance_solved(&SolveAnchor::at(40));
        assert_eq!(
            cursor.coordinates().results_anchor,
            Some(identity(40)),
            "and a cold re-stamp does not un-name an identified block"
        );
    }
}
