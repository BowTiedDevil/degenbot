use super::{
    op_error, op_info, op_warn, stance, stream, Arc, AtomicBool, BlockPump, Bot, Duration,
    LoudStopPolicy, PumpControl, QuiesceParams, SessionEndFacts, StageHandlers, StreamExt,
    SubscribeState, Watchdog, WsEvent, WsIngestor, DEFAULT_BACKFILL_CHUNK_SIZE,
};

/// How a snapshot→WS gap close ended — the three outcomes the resume path must
/// tell apart.
///
/// A failed fetch was always distinguishable (`Err`); a live stream that DIED
/// mid-backfill was not, so it reported the no-op success and the pump resumed
/// over a range it never applied. The stream end is its own arm so the caller
/// refuses on it exactly as it refuses an `Err`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum GapClose {
    /// `S+1..=W` was buffered into pool state; this many blocks were applied.
    Applied(u64),
    /// There was no gap to close (cold start, `S == 0`, `S >= W`).
    NotNeeded,
    /// The live stream ended at `at` before the gap closed: `unapplied` blocks
    /// of `S+1..=at` never reached pool state. The caller must NOT drive the
    /// live loop — the same refusal an `Err` takes.
    StreamEnded { unapplied: u64, at: u64 },
}

impl GapClose {
    /// The refusal this close carries, if the resume must abort.
    ///
    /// `Applied`/`NotNeeded` close the gap. `StreamEnded` does not: the bytes of
    /// `S+1..=at` are unapplied, so a live loop from `at` would run over stale
    /// pool state.
    pub(crate) fn refusal(&self) -> Option<String> {
        match self {
            Self::Applied(_) | Self::NotNeeded => None,
            Self::StreamEnded { unapplied, at } => Some(format!(
                "the live stream ended at block {at} with the {unapplied}-block gap S+1..={at} UNAPPLIED"
            )),
        }
    }
}

impl BlockPump {
    /// Open the WS subscriptions and observe until the first complete block.
    ///
    /// Answers the [`SubscribeState`](super::SubscribeState) boundary token — the
    /// first observed block W and the live stream — which is the argument
    /// [`start_from_snapshot`](Self::start_from_snapshot) consumes, so no caller
    /// can begin processing without a subscribe boundary.
    ///
    /// `head_source` is the session hub's ONE head source when the driver's hub
    /// named this pump its owner; the pump then publishes every accepted header
    /// into it. `None` leaves the hub's source to whichever transport owns it.
    ///
    /// During this phase, no events are buffered. The backfill is the sole
    /// authority for blocks S+1..W (inclusive). The subscribe phase only
    /// observes until
    /// both a newHeads notification and a log for the same block arrive,
    /// confirming the logs subscription is live and caught up.
    pub async fn subscribe(
        rpc_url: &str,
        bot: Arc<Bot>,
        engine: Arc<dyn StageHandlers>,
        control: Arc<dyn PumpControl>,
        reorg_coordinator: Arc<crate::bot_core::reorg_coordinator::ReorgCoordinator>,
        shutdown: Arc<AtomicBool>,
        head_source: Option<degenbot_eventhub::HeadSender>,
    ) -> Result<(Self, SubscribeState), String> {
        // Transport connect + subscribe + handshake all live in
        // degenbot-ingestion; the driver receives the fused, re-injected
        // `IngestEvent` stream + keeps the handle for gap-backfill fetching.
        let ingestor = WsIngestor::connect(rpc_url).await?;

        let pump = Self {
            bot,
            engine,
            control,
            reorg_coordinator,
            ingestor,
            head_source,
            shutdown: Arc::clone(&shutdown),
            watchdog: Watchdog::new(),
            #[cfg(any(test, feature = "test-fixtures"))]
            watchdog_ticks: std::sync::atomic::AtomicU64::new(0),
            stage_max_age: Duration::from_secs(
                crate::bot_core::stage_telemetry::STAGE_MAX_AGE_SECS,
            ),
            ws_completeness_enabled: stance::config().pump.ws_completeness,
            ws_drop_reaction: Arc::new(LoudStopPolicy),
            header_ms: std::sync::atomic::AtomicU64::new(0),
            early_slice_ms: stance::config().pump.early_slice_ms,
            quiesce_params: QuiesceParams::from_schema(
                stance::config(),
                stance::config().pump.pump_debounce_ms,
            ),
            stall_window: Duration::from_secs(super::liveness::PUMP_STALL_SECS),
            stall: SessionEndFacts::channel().0,
            #[cfg(any(test, feature = "test-fixtures"))]
            park_gate: None,
        };
        // the dispatcher-side strict decode-miss fault follows the
        // pump's completeness stance (respecting any per-pump opt-out).
        pump.bot
            .dispatcher()
            .set_strict_decode_fault(pump.ws_completeness_enabled);

        // Single-stream handshake - NO resubscribe.
        // The ingestion handshake hands the SAME merged stream onward,
        // re-injecting any logs consumed during header-only polling. One WS,
        // one handoff.
        let boundary = pump
            .ingestor
            .subscribe_with_handshake(Arc::clone(&shutdown))
            .await?;
        Ok((
            pump,
            SubscribeState {
                first_block: boundary.first_block,
                first_timestamp: boundary.first_timestamp,
                combined_stream: Some(boundary.stream),
            },
        ))
    }

    /// Start the pump from the subscribe boundary — the snapshot→WS gap closes
    /// first, then the live loop begins.
    ///
    /// When the core `BotState` carries a snapshot seed `S` (set by
    /// `Bot::load_snapshot_from_db` or `load_*_from_py`) strictly less than
    /// the first observed WS block `W`, this method first awaits
    /// [`backfill_from_snapshot`](Self::backfill_from_snapshot) with the
    /// pump's own provider — applying `S+1..W` (inclusive) log state under
    /// `BotState::process_backfill_logs` with zero result batches. The Python
    /// `engine_registry.start()` no longer calls the pyo3
    /// `backfill_from_snapshot`; one Python `resume()` invocation drives both.
    ///
    /// When `S` is `None` (cold start) or `S >= W` (snapshot already at/after
    /// the live head), the backfill step is skipped — the live loop anchors
    /// on `W` directly.
    ///
    /// A failed backfill — and equally a live WS stream that ends while the
    /// backfill is still running — aborts the resume: the snapshot→WS gap
    /// `S+1..W` is then UNAPPLIED, so the live loop is never started. A pool is
    /// never admitted over an unclosed gap.
    ///
    /// # Panics
    ///
    /// Panics if `subscribe_state.combined_stream` is `None` (i.e., `subscribe()`
    /// was not called first).
    ///
    /// # Errors
    ///
    /// Returns the backfill's `eth_getLogs` failure message (naming the
    /// offending block range) when the `S+1..W` gap could not be closed. The
    /// pump's own session machine (above this layer) owns the `Abandoned`
    /// landing, which is terminal: the caller stops the session and starts a
    /// new one rather than re-subscribing.
    #[cfg_attr(not(test), expect(dead_code))]
    pub async fn start_from_snapshot(
        &mut self,
        subscribe_state: SubscribeState,
    ) -> Result<(), String> {
        #[expect(clippy::expect_used)] // invariant-guarded (documented)
        let combined = subscribe_state
            .combined_stream
            .expect("resume() called without WS stream — did you call subscribe() first?");
        let first_block = subscribe_state.first_block;
        let (backfill_res, combined) = self.backfill_with_drain(first_block, combined).await;
        // A failed fetch and a stream that died mid-backfill are the same
        // refusal: `S+1..=W` is UNAPPLIED either way, so the live loop must not
        // start. Only a closed gap lets it run.
        let refusal = match &backfill_res {
            Ok(close) => close.refusal(),
            Err(backfill) => Some(backfill.clone()),
        };
        if let Some(refusal) = refusal {
            op_error!(domain = pump, first_block,
                error = %refusal,
                "BlockPump: auto-backfill failed — resume aborted, live loop NOT started (gap not closed)"
            );
            return Err(refusal);
        }
        self.run_with_stream(combined, first_block).await;
        Ok(())
    }

    /// run the snapshot→WS gap backfill while concurrently
    /// draining `combined`, returning `(backfill_result, combined')` where
    /// `combined'` re-injects every event drained during the backfill ahead
    /// of the still-owned live tail, preserving arrival order.
    ///
    /// Why the drain is not optional: the alloy `logs` subscription buffers
    /// into a small broadcast channel (default capacity 16) that DROPS the
    /// OLDEST messages for a lagging receiver. A backfill that awaits without
    /// polling `combined` therefore loses the freshly-mined live blocks' logs
    /// permanently — the first live block then shows most of its logs missing
    /// and immediately trips the WS-completeness abort (observed live:
    /// `eth_getLogs=44 logs, WS delivered=0` at block 25800995). Both
    /// consumers of the synchronous backfill — the core
    /// [`start_from_snapshot`](Self::start_from_snapshot) AND the pyo3
    /// `PumpState::resume` (which must `block_on` the backfill before
    /// returning so Python's `build_paths` cannot race the per-pool buffer —
    /// MUST go through this helper so the drain discipline has a
    /// single owner.
    ///
    /// # Cancel safety
    ///
    /// **Cancel-safe**: the concurrent drain is the whole point, and the
    /// re-injection is its safety mechanism. `drain_stream_during_backfill`
    /// runs `tokio::select!` over `(&mut backfill, combined.next())`, so each
    /// loop iteration drops the NOT-taken arm's future — the backfill future
    /// on a select that took a stream event, and the `combined.next()` future
    /// on a select that completed the backfill. Dropping either is harmless:
    /// the backfill future is `&mut`-pinned and re-polled on the next lap, and
    /// `StreamExt::next` is the documented-cancel-safe read that consumes
    /// nothing when dropped without producing an item.
    ///
    /// The drained events are not lost across that churn: this method
    /// re-injects every drained event via
    /// `stream::iter(drained).chain(combined)`, ahead of the still-owned live
    /// tail, preserving arrival order. **That re-injection IS the
    /// cancel-safety mechanism** — the hazard this helper exists to defeat is
    /// the alloy `logs` broadcast channel dropping the OLDEST buffered
    /// messages for a lagging receiver (see the module and `resume_*` docs),
    /// and the drain-then-reinject shape means a backfill that outlives the
    /// broadcast buffer still hands every rescued event to the live loop.
    ///
    /// **Caller's obligation, both halves**: the returned stream MUST be the
    /// one the live loop drives. A caller that drops the returned stream (or
    /// drives the original `combined` instead) discards the re-injected prefix —
    /// the drained events would then be lost exactly as if the drain had never
    /// run. Both an `Err` and [`GapClose::StreamEnded`] mean the `S+1..W` gap is
    /// UNAPPLIED: the caller must refuse the resume rather than drive the
    /// stream.
    pub(crate) async fn backfill_with_drain(
        &self,
        first_block: u64,
        combined: stream::BoxStream<'static, WsEvent>,
    ) -> (
        Result<GapClose, String>,
        stream::BoxStream<'static, WsEvent>,
    ) {
        let mut combined = combined;
        let (backfill_res, drained) = self
            .drain_stream_during_backfill(first_block, &mut combined)
            .await;
        let combined = if drained.is_empty() {
            combined
        } else {
            stream::iter(drained).chain(combined).boxed()
        };
        // The applied count is the resume's one success measure: it says how
        // much of `S+1..=W` the live loop starts from. Both consumers (the
        // driver's resume and `start_from_snapshot`) get it here, once.
        if let Ok(GapClose::Applied(applied)) = &backfill_res {
            op_info!(
                domain = pump,
                first_block,
                applied,
                "BlockPump: snapshot→WS gap closed — applied {applied} block(s) before the live loop"
            );
        }
        (backfill_res, combined)
    }

    /// Concurrently drain the live WS stream while the blocking snapshot→WS
    /// gap backfill runs, returning `(backfill_result, drained_events)`.
    ///
    /// Rationale/member-fn boundary: isolating the `&self`-borrowing backfill
    /// future inside this method lets its borrow end on return, so the caller
    /// can then re-borrow `&mut self` for the live loop (see caller). See
    /// [`start_from_snapshot`](Self::start_from_snapshot) for the
    /// broadcast-overflow root cause this drains around.
    async fn drain_stream_during_backfill(
        &self,
        first_block: u64,
        combined: &mut stream::BoxStream<'static, WsEvent>,
    ) -> (Result<GapClose, String>, Vec<WsEvent>) {
        self.drain_with(
            first_block,
            combined,
            self.backfill_to_ws_block(first_block),
        )
        .await
    }

    /// The drain/select itself, over an arbitrary gap-close future.
    ///
    /// The future is a parameter so the resume-path tests can hold the gap open:
    /// a mock provider's `eth_getLogs` resolves too fast to lose the race a real
    /// one loses whenever the WS dies mid-backfill.
    pub(super) async fn drain_with<F>(
        &self,
        first_block: u64,
        combined: &mut stream::BoxStream<'static, WsEvent>,
        backfill: F,
    ) -> (Result<GapClose, String>, Vec<WsEvent>)
    where
        F: std::future::Future<Output = Result<GapClose, String>>,
    {
        let mut drained: Vec<WsEvent> = Vec::new();
        tokio::pin!(backfill);
        loop {
            tokio::select! {
                biased;
                res = &mut backfill => return (res, drained),
                ev = combined.next() => {
                    if let Some(ev) = ev {
                        drained.push(ev);
                    } else {
                        // The live stream died before the gap closed, so the
                        // `S+1..=W` range is UNAPPLIED. That is a refusal, not
                        // the no-op success this arm used to report: a resume on
                        // it drives a live loop over stale pool state.
                        let unapplied = self.unapplied_gap_blocks(first_block);
                        if unapplied == 0 {
                            op_warn!(
                                domain = pump,
                                first_block,
                                "BlockPump: WS stream ended during backfill (no gap to close)"
                            );
                            return (Ok(GapClose::NotNeeded), drained);
                        }
                        op_warn!(
                            domain = pump,
                            first_block,
                            unapplied,
                            "BlockPump: WS stream ended during backfill — the S+1..=W gap is UNAPPLIED"
                        );
                        return (
                            Ok(GapClose::StreamEnded {
                                unapplied,
                                at: first_block,
                            }),
                            drained,
                        );
                    }
                },
            }
        }
    }

    /// How many blocks of the `S+1..=W` gap a stream end leaves unapplied —
    /// the read-only measure `StreamEnded` reports.
    fn unapplied_gap_blocks(&self, ws_block: u64) -> u64 {
        let seed = self
            .bot
            .state_arc()
            .read_at(degenbot_substrate::state_lock::LockSite::Pump)
            .snapshot_seed_block();
        match seed {
            Some(seed) if seed != 0 && seed < ws_block => ws_block - seed,
            _ => 0,
        }
    }

    /// Close the snapshot→WS gap by buffering `eth_getLogs(S+1..W)` (inclusive)
    /// into the
    /// core `BotState`'s per-pool backfill buffer (no solve, no `on_send`).
    ///
    /// This is the SYNCHRONOUSLY-awaitable half of `start_from_snapshot` —
    /// `PumpState::resume` `block_on`s it BEFORE spawning the live loop so
    /// Python's `build_paths` (which drains the per-pool backfill buffer via
    /// `apply_backfill_buffer_v3`) cannot race the backfill. Running the
    /// backfill inside the spawned `start_from_snapshot` task lets `resume`
    /// return immediately, so an active pool's burn is not yet buffered when
    /// `build_paths` drains → `VerificationMismatchError` at post-drain
    /// verify.
    ///
    /// Three outcomes, because two of them used to look alike: `NotNeeded` when
    /// `S` is unset (cold start), `S >= W` (catch-up snapshot), or `S == 0` —
    /// there is no gap to close; `Applied(n)` when the `S+1..=W` range was
    /// buffered; `StreamEnded { unapplied, at }` when the live stream died
    /// first. The last is a FAILED resume rather than a degraded one — `S+1..=W`
    /// is unapplied, so the caller must refuse and NOT start the live loop. An
    /// `Err` is the fetch path's own refusal, refused the same way.
    ///
    /// # Errors
    ///
    /// Returns `Err(String)` if a chunk's `eth_getLogs` call fails (message
    /// includes the offending block range + provider error).
    pub(crate) async fn backfill_to_ws_block(&self, ws_block: u64) -> Result<GapClose, String> {
        let s = self
            .bot
            .state_arc()
            .read_at(degenbot_substrate::state_lock::LockSite::Pump)
            .snapshot_seed_block();
        let Some(seed) = s else {
            return Ok(GapClose::NotNeeded);
        };
        if seed == 0 || ws_block == 0 || seed >= ws_block {
            return Ok(GapClose::NotNeeded);
        }
        op_info!(
            domain = pump,
            seed,
            ws_block,
            "BlockPump: auto-backfill from snapshot block to WS block before resume"
        );
        self.backfill_from_snapshot(ws_block, DEFAULT_BACKFILL_CHUNK_SIZE)
            .await
            .map(|applied| {
                if applied == 0 {
                    GapClose::NotNeeded
                } else {
                    GapClose::Applied(applied)
                }
            })
    }
}
