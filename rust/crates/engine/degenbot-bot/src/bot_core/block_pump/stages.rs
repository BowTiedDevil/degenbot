use super::{
    ms_to_secs, op_error, op_warn, wall_ms, BlockPump, CompletenessDecision, Epoch, Finalize,
    HeaderReceipts, Publish, Resolve, Solve, StageDecision, StageMachine, BACKFILL_TIMEOUT_SECS,
};
use tracing::Instrument;

/// Which part of the shared completion state a tombstone verdict closes.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum TombstoneScope {
    /// The live WS answered for the block: the shared delivery cutoff closes
    /// and the WS delivery is cross-checked against `eth_getLogs`.
    Delivery,
    /// An authoritative backfill delivered the block: its state is final, and
    /// the delivery cutoff is not this path's to close.
    StateOnly,
}

impl BlockPump {
    /// Shared strictly-synchronous solve execution for the drained-settle
    /// gate's quiesce solve and the early slice (no await
    /// inside — the stage hooks run INLINE on this driver task, so their
    /// spans nest under the entered cursor block span naturally).
    ///
    /// Pump-owned ACTIVE BLOCK promotion: the solve anchor is
    /// the LOG-DRIVEN settled block (`fsm.latest_observed()`, never a
    /// racing header), floored by the pool-state head so it is never below
    /// the state it solves against (+1-wei class; the
    /// backfill-ahead semantics). `drain_decision` owns the exact rule.
    pub(super) fn boundary_drain_dispatch(
        &self,
        fsm: &StageMachine,
        block_span: Option<&tracing::Span>,
        // Header-receipt anchors for the block-to-solve measure, resolved
        // against the block `drain_decision` anchors (the log-driven open
        // block, which can trail the newest header). The backfill solve passes
        // no receipts: a historical block has no live window to measure.
        header_receipts: &mut HeaderReceipts,
    ) {
        let _solve_ctx = block_span.map(tracing::Span::enter);
        let state_head = self
            .bot
            .state_arc()
            .read_at(degenbot_substrate::state_lock::LockSite::Pump)
            .pool_state_head();
        let StageDecision::Drain { block, metadata } = fsm.drain_decision(state_head) else {
            unreachable!("drain_decision always drains when called");
        };
        // The epoch's own exporter lineage, captured from the span this solve
        // runs under — the solve span and the batch this block publishes
        // attach the same ancestry instead of looking one up afterwards.
        let lineage = match block_span {
            Some(span) => crate::telemetry::BlockLineage::from_span(block, span),
            None => crate::telemetry::BlockLineage::unattached(block),
        };
        self.drive_solve(
            fsm,
            fsm.context_for(block, metadata),
            lineage,
            header_receipts.resolve(block),
        );
    }

    /// The I3 stale-epoch drop (review Q2 edge) — the
    /// dissolved `DispatchOwner` FIFO drop, moved onto the driver: a work
    /// item whose rewind generation sits BELOW the machine's current one is
    /// reorg-flying. It is dropped LOUDLY here instead of silently consuming
    /// `epoch.block()` into solve/finalize bookkeeping; the fresh
    /// generation's stream re-delivers the block's work. Returns true when
    /// the item was dropped.
    #[expect(
        clippy::unused_self,
        reason = "driver-side hook kept on the pump for seam discoverability; the stage machine owns all state the check reads"
    )]
    pub(super) fn reorg_flying_stale(
        &self,
        fsm: &StageMachine,
        ctx: &degenbot_substrate::BlockContext,
    ) -> bool {
        let observed_seq = fsm.rewind_seq();
        let epoch = ctx.epoch();
        if epoch.seq() < observed_seq {
            op_warn!(
                domain = pump,
                item_block = epoch.block(),
                item_seq = epoch.seq(),
                observed_seq,
                "reorg-flying stage work: stale epoch dropped instead of consuming epoch.block() (I3)"
            );
            crate::instruments::record(crate::instruments::CensusEvent::StaleEpochDrop);
            return true;
        }
        false
    }

    /// Drive the Solved cycle (Quiesced → Resolved → Solved) for `ctx`:
    /// the stage-table row order the drained-settle gate and the backfill
    /// solve both express. The affected keys are the epoch delta's take
    /// (`on_resolve`), consumed by `on_solve`. Marks the block solved
    /// on success. Ignores `StageError`s the engine cannot produce
    /// (its hooks are infallible; a hard failure logs loud, never silently
    /// skips — ADR-021 posture).
    pub(super) fn drive_solve(
        &self,
        fsm: &StageMachine,
        ctx: degenbot_substrate::BlockContext,
        lineage: crate::telemetry::BlockLineage,
        header_at: Option<std::time::Instant>,
    ) {
        if self.reorg_flying_stale(fsm, &ctx) {
            return;
        }
        let delta = self.bot.active_delta();
        let quiesced = match self.engine.on_streaming_complete(
            &crate::bot_core::stage_handlers::StreamingComplete {
                ctx,
                delta: &delta,
                backfill: None,
            },
        ) {
            Ok(q) => q,
            Err(error) => {
                op_error!(domain = pump, %error, "stage StreamingComplete failed — solve skipped");
                return;
            }
        };
        let paths = match self.engine.on_resolve(&Resolve {
            ctx,
            quiesced: &quiesced,
            delta: &delta,
        }) {
            Ok(p) => p,
            Err(error) => {
                op_error!(domain = pump, %error, "stage Resolve failed — solve skipped");
                return;
            }
        };
        match self.engine.on_solve(&Solve {
            ctx,
            paths,
            lineage,
        }) {
            Ok(outcome) => {
                // The block-to-solve leg: header receipt → this solve's
                // completion, measured on the live window's monotonic anchor.
                if let Some(header_at) = header_at {
                    crate::instruments::record(crate::instruments::CensusEvent::BlockSolved {
                        secs: header_at.elapsed().as_secs_f64(),
                    });
                }
                // the engine owns `last_solved_block`. The cursor
                // fact now crosses the seam ON the outcome (the Solved row
                // knows its anchor epoch), so the driver derives the cursor
                // from the product instead of re-poking the seam with
                // `ctx.epoch()`.
                self.control.set_last_solved_block(outcome.solved);
            }
            Err(error) => {
                op_error!(domain = pump, %error, "stage Solve failed");
            }
        }
    }

    /// Drive the Published row: the delivery-to-Python edge for the
    /// quiesce-gated publish (ADR-008 D2).
    pub(super) fn drive_publish(
        &self,
        fsm: &StageMachine,
        ctx: degenbot_substrate::BlockContext,
        gated: &crate::bot_core::GateOutcome,
    ) {
        if self.reorg_flying_stale(fsm, &ctx) {
            return;
        }
        // ADR-041 epoch race: header accept → Published dispatch (succeeds
        // the dissolved `DispatchOwner` drainer's header→solved stamp; the
        // money race ends at this edge — submission/delivery subscribe here).
        // Single-writer: the pump task alone stores `header_ms`.
        let header_ms = self.header_ms.load(std::sync::atomic::Ordering::Relaxed);
        if header_ms != 0 {
            crate::instruments::record(crate::instruments::CensusEvent::HeaderPublished {
                secs: ms_to_secs(wall_ms().saturating_sub(header_ms)),
            });
        }
        if let Err(error) = self.engine.on_publish(&Publish {
            ctx,
            gated: gated.clone(),
        }) {
            op_error!(domain = pump, %error, "stage Publish failed — batch not delivered");
        }
    }

    /// Execute block `prev`'s tombstone verdict — the ONE completion operation
    /// both drivers run; [`TombstoneScope`] is their only difference.
    ///
    /// The operation owns the delivery cutoff, the live-WS completeness
    /// cross-check, the epoch's tombstone record, and the Finalized row. The
    /// per-block tombstoned mark itself belongs to the FSM decision that named
    /// `prev` (`LogDecision::TombstonePrevious`), so no caller can half-execute
    /// a verdict.
    pub(super) async fn execute_tombstone(
        &self,
        fsm: &mut StageMachine,
        prev: u64,
        scope: TombstoneScope,
        parent: &tracing::Span,
        stage_tel: Option<&mut crate::bot_core::stage_telemetry::StageTelemetry>,
    ) {
        if scope == TombstoneScope::Delivery {
            self.bot
                .state_arc()
                .write_at(degenbot_substrate::state_lock::LockSite::Pump)
                .concentrated_liquidity_mut()
                .advance_pump_complete_cutoff(prev);
            if self.ws_completeness_enabled {
                match fsm.completeness_decision(prev) {
                    CompletenessDecision::Verify {
                        block,
                        delivered_log_indices,
                    } => {
                        self.assert_ws_block_complete(block, delivered_log_indices)
                            .instrument(parent.clone())
                            .await;
                    }
                    CompletenessDecision::BackfillOwned => {}
                }
            }
        }
        if let Some(stage_tel) = stage_tel {
            stage_tel.on_tombstone(parent, Epoch::with_generation(prev, fsm.rewind_seq()));
        }
        // A delivery tombstone's block was tracked through its own header, so the
        // open header's metadata is the closest identity a metadata-less
        // predecessor has; a state-only tombstone is a historical block and
        // finalizes only with the metadata its OWN header measured. A block whose
        // header the backfill could not read has none, so its Finalized row is
        // refused rather than minted from `BlockMetadata::default()` — a base fee
        // and timestamp the chain never produced for that block.
        let metadata = match fsm.block_metadata_for(prev) {
            Some(metadata) => Some(metadata),
            None => match scope {
                TombstoneScope::Delivery => Some(fsm.current_metadata()),
                TombstoneScope::StateOnly => None,
            },
        };
        let Some(metadata) = metadata else {
            op_warn!(
                domain = pump,
                block = prev,
                "tombstone: the block has no metadata its own header measured — its Finalized row is refused rather than minted from a default"
            );
            return;
        };
        self.drive_finalize(fsm, fsm.context_for(prev, metadata));
    }

    /// Drive the Finalized row from the finalized block's own header metadata:
    /// stamp the delivery cutoff through `engine.on_finalize`, skipping the row
    /// while a reorg is in flight over stale state. A finalize refusal logs that
    /// the boundary was not stamped.
    pub(super) fn drive_finalize(&self, fsm: &StageMachine, ctx: degenbot_substrate::BlockContext) {
        if self.reorg_flying_stale(fsm, &ctx) {
            return;
        }
        if let Err(error) = self.engine.on_finalize(&Finalize { ctx }) {
            op_error!(domain = pump, %error, "stage Finalize failed — boundary not stamped");
        }
    }

    /// Handle a 60s timeout by backfilling any missed blocks (eager variant).
    pub(super) async fn handle_timeout_eager(&self, fsm: &mut StageMachine) {
        op_warn!(
            domain = pump,
            backfill_timeout_secs = BACKFILL_TIMEOUT_SECS,
            "BlockPump: no activity — attempting backfill"
        );
        let latest_block = match self.ingestor.latest_block().await {
            Ok(n) => n,
            Err(e) => {
                op_error!(domain = pump, %e, "BlockPump: backfill failed — can't get block number");
                return;
            }
        };

        if latest_block > fsm.current_block() {
            if let Err(refusal) = self
                .backfill_range(fsm.current_block() + 1, latest_block, fsm)
                .await
            {
                op_error!(
                    domain = pump,
                    %refusal,
                    "BlockPump: watchdog backfill refused — range not applied"
                );
                return;
            }
            // ADR-028: the cursor + single-writer recovery-anchor advance happen
            // inside the FSM (`on_backfill_range_done`). The driver only reports
            // the engine-side solved boundary.
            fsm.on_backfill_range_done(latest_block);
            // engine owns `last_solved_block` now — mark the backfilled
            // range solved through the engine seam.
            self.control.set_last_solved_block(Epoch::at(latest_block));
        }
    }
}
