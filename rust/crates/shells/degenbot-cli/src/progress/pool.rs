//! Pool-update progress renderer (ADR-051 D9).
//!
//! The core emits structured events on the ingest telemetry target; this
//! module turns them into a phase-aware terminal bar (or throttled stderr
//! lines when stderr is not a terminal). The renderer never owns command
//! semantics: it observes events and paints the current state.

use std::collections::BTreeMap;
use std::fmt::Write as _;
use std::io::{IsTerminal as _, Write};
use std::sync::{Arc, Condvar, Mutex};
use std::thread::JoinHandle;
use std::time::{Duration, Instant};

use degenbot_cli_core::pool_progress as contract;
use indicatif::{MultiProgress, ProgressBar, ProgressStyle};

use super::Fields;

const SPINNER_TICK_MS: u64 = 80;
const MIN_DRAW_INTERVAL_MS: u64 = 50;
const DEFAULT_LOG_INTERVAL: Duration = Duration::from_secs(10);
const DEFAULT_HEARTBEAT_INTERVAL: Duration = Duration::from_secs(10);

/// One parsed pool-update progress event.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(super) enum PoolEvent {
    RunStart {
        mode: String,
        target: String,
        chains: Vec<i64>,
    },
    ChainPrepare {
        chain_id: i64,
        target: String,
    },
    ChainPrepared {
        chain_id: i64,
    },
    ChainStart {
        chain_id: i64,
        mode: String,
        target: String,
    },
    ChainDone {
        chain_id: i64,
        outcome: String,
        elapsed_ms: u64,
        ready: u64,
        total: u64,
        incomplete: u64,
    },
    ExchangeStart {
        chain_id: i64,
        exchange_id: i64,
        exchange: String,
    },
    CensusProgress {
        chain_id: i64,
        exchange_id: i64,
        exchange: String,
        read: u64,
        total: u64,
    },
    CensusDone {
        chain_id: i64,
        exchange_id: i64,
        exchange: String,
        committed: u64,
        candidates: u64,
    },
    CatchUpStart {
        chain_id: i64,
        exchange_id: i64,
        exchange: String,
        from_block: u64,
        through_block: u64,
        head_block: u64,
    },
    CatchUpCommit {
        chain_id: i64,
        exchange_id: i64,
        exchange: String,
        through_block: u64,
        head_block: u64,
        complete: bool,
    },
    SnapshotStart {
        chain_id: i64,
        exchange_id: i64,
        exchange: String,
        pin: u64,
        subjects: u64,
        total: u64,
        ready: u64,
        pending: u64,
    },
    SnapshotRead {
        chain_id: i64,
        pin: u64,
        stage: String,
        done: u64,
        total: u64,
    },
    SnapshotCommit {
        chain_id: i64,
        exchange_id: i64,
        exchange: String,
        pin: u64,
        subjects: u64,
        elapsed_ms: u64,
    },
    SnapshotAbort {
        chain_id: i64,
        exchange_id: i64,
        exchange: String,
        pin: u64,
        subjects: u64,
        elapsed_ms: u64,
        reason: String,
    },
    State {
        chain_id: i64,
        exchange_id: i64,
        exchange: String,
        total: u64,
        ready: u64,
        pending: u64,
        incomplete: u64,
    },
    ExchangeDone {
        chain_id: i64,
        exchange_id: i64,
        exchange: String,
        outcome: String,
        elapsed_ms: u64,
        ready: u64,
        total: u64,
        incomplete: u64,
    },
    Idle {
        chain_id: i64,
        exchange_id: i64,
        exchange: String,
        head: u64,
    },
}

impl PoolEvent {
    /// Parse one structured event from the tracing fields. A missing required
    /// field makes the event unrecognised, never a half-rendered progress line.
    #[expect(
        clippy::too_many_lines,
        reason = "one parser arm per event keeps the field contract in one auditable match"
    )]
    pub(super) fn from_fields(fields: &Fields) -> Option<Self> {
        let event = fields.get(contract::EVENT_FIELD)?;
        match event {
            contract::RUN_START => Some(Self::RunStart {
                mode: fields.get("mode")?.to_string(),
                target: fields.get("target")?.to_string(),
                chains: parse_chains(fields.get("chains")?)?,
            }),
            contract::CHAIN_PREPARE => Some(Self::ChainPrepare {
                chain_id: fields.i64("chain_id")?,
                target: fields.get("target")?.to_string(),
            }),
            contract::CHAIN_PREPARED => Some(Self::ChainPrepared {
                chain_id: fields.i64("chain_id")?,
            }),
            contract::CHAIN_START => Some(Self::ChainStart {
                chain_id: fields.i64("chain_id")?,
                mode: fields.get("mode")?.to_string(),
                target: fields.get("target")?.to_string(),
            }),
            contract::CHAIN_DONE => Some(Self::ChainDone {
                chain_id: fields.i64("chain_id")?,
                outcome: fields.get("outcome")?.to_string(),
                elapsed_ms: fields.u64("elapsed_ms")?,
                ready: fields.u64("ready")?,
                total: fields.u64("total")?,
                incomplete: fields.u64("incomplete")?,
            }),
            contract::EXCHANGE_START => Some(Self::ExchangeStart {
                chain_id: fields.i64("chain_id")?,
                exchange_id: fields.i64("exchange_id")?,
                exchange: fields.get("exchange")?.to_string(),
            }),
            contract::CENSUS_PROGRESS => Some(Self::CensusProgress {
                chain_id: fields.i64("chain_id")?,
                exchange_id: fields.i64("exchange_id")?,
                exchange: fields.get("exchange")?.to_string(),
                read: fields.u64("read")?,
                total: fields.u64("total")?,
            }),
            contract::CENSUS_DONE => Some(Self::CensusDone {
                chain_id: fields.i64("chain_id")?,
                exchange_id: fields.i64("exchange_id")?,
                exchange: fields.get("exchange")?.to_string(),
                committed: fields.u64("committed")?,
                candidates: fields.u64("candidates")?,
            }),
            contract::CATCH_UP_START => Some(Self::CatchUpStart {
                chain_id: fields.i64("chain_id")?,
                exchange_id: fields.i64("exchange_id")?,
                exchange: fields.get("exchange")?.to_string(),
                from_block: fields.u64("from_block")?,
                through_block: fields.u64("through_block")?,
                head_block: fields.u64("head_block")?,
            }),
            contract::CATCH_UP_COMMIT => Some(Self::CatchUpCommit {
                chain_id: fields.i64("chain_id")?,
                exchange_id: fields.i64("exchange_id")?,
                exchange: fields.get("exchange")?.to_string(),
                through_block: fields.u64("through_block")?,
                head_block: fields.u64("head_block")?,
                complete: fields.bool("complete")?,
            }),
            contract::SNAPSHOT_START => Some(Self::SnapshotStart {
                chain_id: fields.i64("chain_id")?,
                exchange_id: fields.i64("exchange_id")?,
                exchange: fields.get("exchange")?.to_string(),
                pin: fields.u64("pin")?,
                subjects: fields.u64("subjects")?,
                total: fields.u64("total")?,
                ready: fields.u64("ready")?,
                pending: fields.u64("pending")?,
            }),
            contract::SNAPSHOT_READ => Some(Self::SnapshotRead {
                chain_id: fields.i64("chain_id")?,
                pin: fields.u64("pin")?,
                stage: fields.get("stage")?.to_string(),
                done: fields.u64("done")?,
                total: fields.u64("total")?,
            }),
            contract::SNAPSHOT_COMMIT => Some(Self::SnapshotCommit {
                chain_id: fields.i64("chain_id")?,
                exchange_id: fields.i64("exchange_id")?,
                exchange: fields.get("exchange")?.to_string(),
                pin: fields.u64("pin")?,
                subjects: fields.u64("subjects")?,
                elapsed_ms: fields.u64("elapsed_ms")?,
            }),
            contract::SNAPSHOT_ABORT => Some(Self::SnapshotAbort {
                chain_id: fields.i64("chain_id")?,
                exchange_id: fields.i64("exchange_id")?,
                exchange: fields.get("exchange")?.to_string(),
                pin: fields.u64("pin")?,
                subjects: fields.u64("subjects")?,
                elapsed_ms: fields.u64("elapsed_ms")?,
                reason: fields.get("reason")?.to_string(),
            }),
            contract::STATE => Some(Self::State {
                chain_id: fields.i64("chain_id")?,
                exchange_id: fields.i64("exchange_id")?,
                exchange: fields.get("exchange")?.to_string(),
                total: fields.u64("total")?,
                ready: fields.u64("ready")?,
                pending: fields.u64("pending")?,
                incomplete: fields.u64("incomplete")?,
            }),
            contract::EXCHANGE_DONE => Some(Self::ExchangeDone {
                chain_id: fields.i64("chain_id")?,
                exchange_id: fields.i64("exchange_id")?,
                exchange: fields.get("exchange")?.to_string(),
                outcome: fields.get("outcome")?.to_string(),
                elapsed_ms: fields.u64("elapsed_ms")?,
                ready: fields.u64("ready")?,
                total: fields.u64("total")?,
                incomplete: fields.u64("incomplete")?,
            }),
            contract::IDLE => Some(Self::Idle {
                chain_id: fields.i64("chain_id")?,
                exchange_id: fields.i64("exchange_id")?,
                exchange: fields.get("exchange")?.to_string(),
                head: fields.u64("head")?,
            }),
            _ => None,
        }
    }
}

fn parse_chains(raw: &str) -> Option<Vec<i64>> {
    if raw.is_empty() {
        return Some(Vec::new());
    }
    raw.split(',')
        .map(|part| part.parse().ok())
        .collect::<Option<Vec<_>>>()
}

#[derive(Debug, Default)]
struct RunInfo {
    mode: String,
    target: String,
    chains: Vec<i64>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Phase {
    Census,
    CatchUp,
    Snapshot,
    Following,
    Done,
}

#[derive(Debug, Clone)]
struct CatchUpState {
    origin: u64,
    from_block: u64,
    through: u64,
    head: u64,
    started: Instant,
    chunks: u64,
}

#[derive(Debug, Clone)]
struct SnapshotState {
    pin: u64,
    batch_subjects: u64,
    session_started: Instant,
    initial_ready: u64,
    last_subphase: Option<(String, u64, u64)>,
}

#[derive(Debug, Clone)]
struct ExchangeState {
    exchange: String,
    phase: Phase,
    census_read: Option<u64>,
    census_total: Option<u64>,
    catch_up: Option<CatchUpState>,
    snapshot: Option<SnapshotState>,
    total: u64,
    ready: u64,
    pending: u64,
    incomplete: u64,
    idle_head: Option<u64>,
}

impl ExchangeState {
    fn new(exchange: String) -> Self {
        Self {
            exchange,
            phase: Phase::Census,
            census_read: None,
            census_total: None,
            catch_up: None,
            snapshot: None,
            total: 0,
            ready: 0,
            pending: 0,
            incomplete: 0,
            idle_head: None,
        }
    }
}

#[derive(Debug, Clone)]
struct ChainState {
    chain_id: i64,
    mode: String,
    target: String,
    preparing: bool,
    started_at: Option<Instant>,
    active_exchange: Option<i64>,
    exchanges: BTreeMap<i64, ExchangeState>,
}

impl ChainState {
    fn new(chain_id: i64, mode: String, target: String) -> Self {
        Self {
            chain_id,
            mode,
            target,
            preparing: false,
            started_at: None,
            active_exchange: None,
            exchanges: BTreeMap::new(),
        }
    }
}

#[derive(Debug)]
struct RenderedLine {
    message: String,
    percent: Option<u64>,
}

#[derive(Debug, Default)]
struct PoolState {
    run: Option<RunInfo>,
    chains: BTreeMap<i64, ChainState>,
}

impl PoolState {
    fn ensure_chain(&mut self, chain_id: i64) -> &mut ChainState {
        let (mode, target) = self
            .run
            .as_ref()
            .map_or((String::new(), String::new()), |run| {
                (run.mode.clone(), run.target.clone())
            });
        self.chains
            .entry(chain_id)
            .or_insert_with(|| ChainState::new(chain_id, mode, target))
    }

    fn exchange_mut(
        &mut self,
        chain_id: i64,
        exchange_id: i64,
        exchange: &str,
    ) -> &mut ExchangeState {
        let chain = self.ensure_chain(chain_id);
        chain.active_exchange = Some(exchange_id);
        let state = chain
            .exchanges
            .entry(exchange_id)
            .or_insert_with(|| ExchangeState::new(exchange.to_string()));
        state.exchange = exchange.to_string();
        state
    }

    fn active_exchange(&mut self, chain_id: i64) -> Option<&mut ExchangeState> {
        let chain = self.chains.get_mut(&chain_id)?;
        let exchange_id = chain.active_exchange?;
        chain.exchanges.get_mut(&exchange_id)
    }

    fn multi_chain(&self) -> bool {
        self.run.as_ref().is_some_and(|run| run.chains.len() > 1) || self.chains.len() > 1
    }

    fn render_chain(&self, chain_id: i64) -> Option<RenderedLine> {
        let chain = self.chains.get(&chain_id)?;
        let prefix = if self.multi_chain() {
            format!("chain {} · ", chain.chain_id)
        } else {
            String::new()
        };
        if chain.preparing {
            return Some(RenderedLine {
                message: format!(
                    "{prefix}preparing chain {} · target {}",
                    chain.chain_id, chain.target
                ),
                percent: None,
            });
        }
        let Some(exchange_id) = chain.active_exchange else {
            if chain.started_at.is_some() {
                return Some(RenderedLine {
                    message: format!(
                        "{prefix}starting chain {} · target {}",
                        chain.chain_id, chain.target
                    ),
                    percent: None,
                });
            }
            return None;
        };
        let exchange = chain.exchanges.get(&exchange_id)?;
        render_exchange(chain, exchange, &prefix, Instant::now())
    }
}

impl PoolState {
    #[expect(
        clippy::too_many_lines,
        reason = "one event match is the renderer's state machine; keeping it in one place makes phase transitions auditable"
    )]
    #[expect(clippy::assigning_clones)]
    fn apply_event(&mut self, event: &PoolEvent, now: Instant) -> Effect {
        let mut effect = Effect::default();
        match event {
            PoolEvent::RunStart {
                mode,
                target,
                chains,
            } => {
                self.run = Some(RunInfo {
                    mode: mode.clone(),
                    target: target.clone(),
                    chains: chains.clone(),
                });
                let chain_label = if chains.len() == 1 {
                    format!("chain {}", chains[0])
                } else {
                    format!(
                        "chains {}",
                        chains
                            .iter()
                            .map(ToString::to_string)
                            .collect::<Vec<_>>()
                            .join(", ")
                    )
                };
                effect.header = Some(format!(
                    "pool update · {chain_label} · {mode} · target {target}"
                ));
            }
            PoolEvent::ChainPrepare { chain_id, target } => {
                let chain = self.ensure_chain(*chain_id);
                chain.target.clone_from(target);
                chain.preparing = true;
                effect.draw_chain = Some(*chain_id);
                effect.force_draw = true;
                effect.force_log = true;
            }
            PoolEvent::ChainPrepared { chain_id } => {
                if let Some(chain) = self.chains.get_mut(chain_id) {
                    chain.preparing = false;
                }
                effect.remove_bar = Some(*chain_id);
            }
            PoolEvent::ChainStart {
                chain_id,
                mode,
                target,
            } => {
                let chain = self.ensure_chain(*chain_id);
                chain.mode = mode.clone();
                chain.target = target.clone();
                chain.preparing = false;
                chain.started_at = Some(now);
                effect.draw_chain = Some(*chain_id);
                effect.force_draw = true;
                effect.force_log = true;
            }
            PoolEvent::ChainDone {
                chain_id,
                outcome,
                elapsed_ms,
                ready,
                total,
                incomplete,
            } => {
                if let Some(chain) = self.chains.get_mut(chain_id) {
                    chain.active_exchange = None;
                }
                let symbol = outcome_symbol(outcome);
                let detail = if *incomplete == 0 {
                    format!("{} / {} pool(s) ready", fmt_num(*ready), fmt_num(*total))
                } else {
                    format!(
                        "{} / {} pool(s) ready, {} incomplete",
                        fmt_num(*ready),
                        fmt_num(*total),
                        fmt_num(*incomplete)
                    )
                };
                effect.milestones.push(format!(
                    "{symbol} chain {chain_id} · {outcome} · {detail} · {}",
                    format_elapsed_ms(*elapsed_ms)
                ));
                effect.remove_bar = Some(*chain_id);
            }
            PoolEvent::ExchangeStart {
                chain_id,
                exchange_id,
                exchange,
            } => {
                let state = self.exchange_mut(*chain_id, *exchange_id, exchange);
                state.phase = Phase::Census;
                state.census_read = Some(0);
                state.census_total = None;
                effect.draw_chain = Some(*chain_id);
                effect.force_draw = true;
                effect.force_log = true;
            }
            PoolEvent::CensusProgress {
                chain_id,
                exchange_id,
                exchange,
                read,
                total,
            } => {
                let state = self.exchange_mut(*chain_id, *exchange_id, exchange);
                state.phase = Phase::Census;
                state.census_read = Some(*read);
                state.census_total = Some(*total);
                effect.draw_chain = Some(*chain_id);
            }
            PoolEvent::CensusDone {
                chain_id,
                exchange_id,
                exchange,
                committed,
                candidates,
            } => {
                let state = self.exchange_mut(*chain_id, *exchange_id, exchange);
                state.census_read = Some(*committed);
                state.census_total = Some(committed.saturating_add(*candidates));
                effect.milestones.push(format!(
                    "census {exchange} · {} committed · {} candidate(s) missing",
                    fmt_num(*committed),
                    fmt_num(*candidates)
                ));
                effect.draw_chain = Some(*chain_id);
                effect.force_draw = true;
            }
            PoolEvent::CatchUpStart {
                chain_id,
                exchange_id,
                exchange,
                from_block,
                through_block,
                head_block,
            } => {
                let state = self.exchange_mut(*chain_id, *exchange_id, exchange);
                let new_phase = state.phase != Phase::CatchUp || state.catch_up.is_none();
                if new_phase {
                    state.catch_up = Some(CatchUpState {
                        origin: *from_block,
                        from_block: *from_block,
                        through: *through_block,
                        head: *head_block,
                        started: now,
                        chunks: 0,
                    });
                } else if let Some(catch_up) = &mut state.catch_up {
                    catch_up.from_block = *from_block;
                    catch_up.through = *through_block;
                    catch_up.head = *head_block;
                }
                state.phase = Phase::CatchUp;
                effect.draw_chain = Some(*chain_id);
                effect.force_draw = new_phase;
                effect.force_log = new_phase;
            }
            PoolEvent::CatchUpCommit {
                chain_id,
                exchange_id,
                exchange,
                through_block,
                head_block,
                complete,
            } => {
                let state = self.exchange_mut(*chain_id, *exchange_id, exchange);
                state.phase = Phase::CatchUp;
                let chunks = if let Some(catch_up) = &mut state.catch_up {
                    catch_up.through = *through_block;
                    catch_up.head = *head_block;
                    catch_up.chunks = catch_up.chunks.saturating_add(1);
                    catch_up.chunks
                } else {
                    1
                };
                if *complete && chunks > 1 {
                    effect.milestones.push(format!(
                        "✓ catch-up {exchange} · reached block {} · {} chunk(s)",
                        fmt_num(*through_block),
                        fmt_num(chunks)
                    ));
                }
                effect.draw_chain = Some(*chain_id);
                effect.force_draw = true;
                effect.force_log = effect.milestones.is_empty();
            }
            PoolEvent::SnapshotStart {
                chain_id,
                exchange_id,
                exchange,
                pin,
                subjects,
                total,
                ready,
                pending,
            } => {
                let state = self.exchange_mut(*chain_id, *exchange_id, exchange);
                state.phase = Phase::Snapshot;
                state.total = *total;
                state.ready = *ready;
                state.pending = *pending;
                state.incomplete = total.saturating_sub(*ready);
                if let Some(snapshot) = &mut state.snapshot {
                    snapshot.pin = *pin;
                    snapshot.batch_subjects = *subjects;
                    snapshot.last_subphase = None;
                } else {
                    state.snapshot = Some(SnapshotState {
                        pin: *pin,
                        batch_subjects: *subjects,
                        session_started: now,
                        initial_ready: *ready,
                        last_subphase: None,
                    });
                }
                effect.draw_chain = Some(*chain_id);
                effect.force_draw = true;
                effect.force_log = true;
            }
            PoolEvent::SnapshotRead {
                chain_id,
                pin,
                stage,
                done,
                total,
            } => {
                let previous_stage = self
                    .active_exchange(*chain_id)
                    .and_then(|state| state.snapshot.as_ref())
                    .and_then(|snapshot| {
                        snapshot
                            .last_subphase
                            .as_ref()
                            .map(|(stage, _, _)| stage.clone())
                    });
                if let Some(state) = self.active_exchange(*chain_id) {
                    state.phase = Phase::Snapshot;
                    if let Some(snapshot) = &mut state.snapshot {
                        snapshot.pin = *pin;
                        snapshot.last_subphase = Some((stage.clone(), *done, *total));
                    }
                }
                let stage_changed = previous_stage.as_deref() != Some(stage.as_str());
                effect.draw_chain = Some(*chain_id);
                effect.force_draw = stage_changed;
                effect.force_log = stage_changed;
            }
            PoolEvent::SnapshotCommit {
                chain_id,
                exchange_id,
                exchange,
                pin,
                subjects,
                elapsed_ms,
            } => {
                let state = self.exchange_mut(*chain_id, *exchange_id, exchange);
                if let Some(snapshot) = &mut state.snapshot {
                    snapshot.pin = *pin;
                    snapshot.batch_subjects = *subjects;
                    snapshot.last_subphase = None;
                }
                effect.milestones.push(format!(
                    "✓ snapshot {exchange} · {} pool(s) at pin {} · {}",
                    fmt_num(*subjects),
                    fmt_num(*pin),
                    format_elapsed_ms(*elapsed_ms)
                ));
                effect.draw_chain = Some(*chain_id);
                effect.force_draw = true;
            }
            PoolEvent::SnapshotAbort {
                chain_id,
                exchange_id,
                exchange,
                pin,
                subjects,
                elapsed_ms,
                reason,
            } => {
                let state = self.exchange_mut(*chain_id, *exchange_id, exchange);
                if let Some(snapshot) = &mut state.snapshot {
                    snapshot.pin = *pin;
                    snapshot.batch_subjects = *subjects;
                    snapshot.last_subphase = None;
                }
                effect.milestones.push(format!(
                    "✗ snapshot {exchange} · {} pool(s) aborted at pin {} · {} · {reason}",
                    fmt_num(*subjects),
                    fmt_num(*pin),
                    format_elapsed_ms(*elapsed_ms)
                ));
                effect.draw_chain = Some(*chain_id);
                effect.force_draw = true;
            }
            PoolEvent::State {
                chain_id,
                exchange_id,
                exchange,
                total,
                ready,
                pending,
                incomplete,
            } => {
                let state = self.exchange_mut(*chain_id, *exchange_id, exchange);
                state.total = *total;
                state.ready = *ready;
                state.pending = *pending;
                state.incomplete = *incomplete;
                effect.draw_chain = Some(*chain_id);
                effect.force_draw = true;
            }
            PoolEvent::ExchangeDone {
                chain_id,
                exchange_id,
                exchange,
                outcome,
                elapsed_ms,
                ready,
                total,
                incomplete,
            } => {
                if let Some(state) = self
                    .chains
                    .get_mut(chain_id)
                    .and_then(|chain| chain.exchanges.get_mut(exchange_id))
                {
                    state.phase = Phase::Done;
                    state.exchange.clone_from(exchange);
                }
                let symbol = outcome_symbol(outcome);
                let detail = if *incomplete == 0 {
                    format!("{} / {} pool(s) ready", fmt_num(*ready), fmt_num(*total))
                } else {
                    format!(
                        "{outcome} · {} / {} pool(s) ready, {} incomplete",
                        fmt_num(*ready),
                        fmt_num(*total),
                        fmt_num(*incomplete)
                    )
                };
                effect.milestones.push(format!(
                    "{symbol} {exchange} · {detail} · {}",
                    format_elapsed_ms(*elapsed_ms)
                ));
                effect.remove_bar = Some(*chain_id);
            }
            PoolEvent::Idle {
                chain_id,
                exchange_id,
                exchange,
                head,
            } => {
                let state = self.exchange_mut(*chain_id, *exchange_id, exchange);
                state.phase = Phase::Following;
                state.idle_head = Some(*head);
                effect.draw_chain = Some(*chain_id);
                effect.force_draw = true;
                effect.force_log = true;
            }
        }
        effect
    }
}

#[derive(Debug, Default)]
struct Effect {
    header: Option<String>,
    milestones: Vec<String>,
    draw_chain: Option<i64>,
    force_draw: bool,
    force_log: bool,
    remove_bar: Option<i64>,
}

fn outcome_symbol(outcome: &str) -> &'static str {
    match outcome {
        "complete" | "no_active_exchanges" => "✓",
        "cancelled" => "■",
        _ => "✗",
    }
}

fn render_exchange(
    chain: &ChainState,
    exchange: &ExchangeState,
    prefix: &str,
    now: Instant,
) -> Option<RenderedLine> {
    match exchange.phase {
        Phase::Census => Some(render_census(chain, exchange, prefix)),
        Phase::CatchUp => Some(render_catch_up(chain, exchange, prefix, now)),
        Phase::Snapshot => Some(render_snapshot(chain, exchange, prefix, now)),
        Phase::Following => Some(RenderedLine {
            message: format!(
                "{prefix}following {} · head {} · idle",
                exchange.exchange,
                fmt_num(exchange.idle_head.unwrap_or_default())
            ),
            percent: None,
        }),
        Phase::Done => None,
    }
}

fn render_census(chain: &ChainState, exchange: &ExchangeState, prefix: &str) -> RenderedLine {
    let _ = chain;
    match (exchange.census_read, exchange.census_total) {
        (Some(read), Some(total)) if total > 0 => {
            let percent = read.saturating_mul(100) / total;
            RenderedLine {
                message: format!(
                    "{prefix}census  {}  {} / {} factories",
                    exchange.exchange,
                    fmt_num(read),
                    fmt_num(total)
                ),
                percent: Some(percent.min(100)),
            }
        }
        _ => RenderedLine {
            message: format!(
                "{prefix}census  {}  enumerating factories",
                exchange.exchange
            ),
            percent: None,
        },
    }
}

fn render_catch_up(
    chain: &ChainState,
    exchange: &ExchangeState,
    prefix: &str,
    now: Instant,
) -> RenderedLine {
    let Some(catch_up) = &exchange.catch_up else {
        return RenderedLine {
            message: format!("{prefix}catch-up  {}", exchange.exchange),
            percent: None,
        };
    };
    let elapsed = now.duration_since(catch_up.started).as_secs_f64();
    let scanned = catch_up.through.saturating_sub(catch_up.origin);
    let span = catch_up.head.saturating_sub(catch_up.origin);
    let rate = if elapsed > 0.0 {
        per_second(scanned, elapsed)
    } else {
        0.0
    };
    let rate_text = if rate > 0.0 {
        format!(" · {} blk/s", format_rate(rate))
    } else {
        String::new()
    };
    if chain.mode == "follow" || span == 0 {
        return RenderedLine {
            message: format!(
                "{prefix}catch-up  {}  blocks {} → {} · head {}{rate_text}",
                exchange.exchange,
                fmt_num(catch_up.from_block),
                fmt_num(catch_up.through),
                fmt_num(catch_up.head)
            ),
            percent: None,
        };
    }
    let percent = scanned.saturating_mul(100) / span;
    let remaining = catch_up.head.saturating_sub(catch_up.through);
    let eta = if rate > 0.0 {
        format!(" · ETA {}", format_seconds(eta_seconds(remaining, rate)))
    } else {
        String::new()
    };
    RenderedLine {
        message: format!(
            "{prefix}catch-up  {}  blocks {} / {}{rate_text}{eta}",
            exchange.exchange,
            fmt_num(catch_up.through),
            fmt_num(catch_up.head)
        ),
        percent: Some(percent.min(100)),
    }
}

fn render_snapshot(
    chain: &ChainState,
    exchange: &ExchangeState,
    prefix: &str,
    now: Instant,
) -> RenderedLine {
    let _ = chain;
    let Some(snapshot) = &exchange.snapshot else {
        return RenderedLine {
            message: format!("{prefix}snapshot  {}", exchange.exchange),
            percent: None,
        };
    };
    let percent = exchange
        .ready
        .saturating_mul(100)
        .checked_div(exchange.total)
        .map(|percent| percent.min(100));
    let elapsed = now.duration_since(snapshot.session_started).as_secs_f64();
    let completed = exchange.ready.saturating_sub(snapshot.initial_ready);
    let rate = if elapsed > 0.0 && completed > 0 {
        per_second(completed, elapsed)
    } else {
        0.0
    };
    let rate_text = if rate > 0.0 {
        format!(" · {} pools/s", format_rate(rate))
    } else {
        String::new()
    };
    let eta = if rate > 0.0 && exchange.total > exchange.ready {
        format!(
            " · ETA {}",
            format_seconds(eta_seconds(exchange.total - exchange.ready, rate))
        )
    } else {
        String::new()
    };
    let subphase = snapshot
        .last_subphase
        .as_ref()
        .map_or_else(String::new, |(stage, done, total)| {
            format!(" · {}", format_subphase(stage, *done, *total))
        });
    RenderedLine {
        message: format!(
            "{prefix}snapshot  {}  ready {} / {} pool(s) · batch {} at pin {}{rate_text}{eta}{subphase}",
            exchange.exchange,
            fmt_num(exchange.ready),
            fmt_num(exchange.total),
            fmt_num(snapshot.batch_subjects),
            fmt_num(snapshot.pin)
        ),
        percent,
    }
}

fn format_subphase(stage: &str, done: u64, total: u64) -> String {
    let unit = match stage {
        "bitmap" => "bitmap words",
        "bounds" => "bounds",
        "scalars" => "scalars",
        "states" => "states",
        "fees" => "fees",
        "ticks" => "ticks",
        other => other,
    };
    if total > 0 {
        format!("{unit} {} / {}", fmt_num(done), fmt_num(total))
    } else {
        format!("{unit} {}", fmt_num(done))
    }
}

fn fmt_num(value: u64) -> String {
    let digits = value.to_string();
    let mut out = String::with_capacity(digits.len() + digits.len() / 3);
    for (index, ch) in digits.chars().enumerate() {
        if index > 0 && (digits.len() - index).is_multiple_of(3) {
            out.push(',');
        }
        out.push(ch);
    }
    out
}

fn format_rate(value: f64) -> String {
    if value >= 1_000.0 {
        format!("{:.1}k", value / 1_000.0)
    } else if value >= 10.0 {
        format!("{value:.0}")
    } else {
        format!("{value:.1}")
    }
}

#[expect(
    clippy::cast_precision_loss,
    reason = "progress rates and ETA are approximate display values"
)]
fn per_second(units: u64, seconds: f64) -> f64 {
    units as f64 / seconds
}

#[expect(
    clippy::cast_precision_loss,
    reason = "progress ETA is an approximate display value"
)]
fn eta_seconds(remaining: u64, rate: f64) -> f64 {
    remaining as f64 / rate
}

#[expect(
    clippy::cast_possible_truncation,
    clippy::cast_sign_loss,
    reason = "ETA is rounded to whole display seconds after the positive/finite check"
)]
fn rounded_seconds(seconds: f64) -> u64 {
    seconds.round() as u64
}

fn format_seconds(seconds: f64) -> String {
    if !seconds.is_finite() || seconds <= 0.0 {
        return String::from("0s");
    }
    format_whole_seconds(rounded_seconds(seconds))
}

fn format_whole_seconds(seconds: u64) -> String {
    if seconds >= 3_600 {
        format!("{}h{:02}m", seconds / 3_600, (seconds % 3_600) / 60)
    } else if seconds >= 60 {
        format!("{}m{:02}s", seconds / 60, seconds % 60)
    } else {
        format!("{seconds}s")
    }
}

fn format_elapsed_ms(ms: u64) -> String {
    if ms < 1_000 {
        return format!("{ms}ms");
    }
    format_whole_seconds(ms / 1_000)
}

fn format_elapsed(duration: Duration) -> String {
    format_whole_seconds(duration.as_secs())
}

struct LogShared {
    out: Box<dyn Write + Send>,
    last_line: Option<String>,
    last_update: Instant,
}

impl LogShared {
    fn write_line(&mut self, line: &str) {
        let now = Instant::now();
        self.last_line = Some(line.to_string());
        self.last_update = now;
        let _ = writeln!(self.out, "{line}");
        let _ = self.out.flush();
    }
}

struct Heartbeat {
    stop: Arc<(Mutex<bool>, Condvar)>,
    handle: Option<JoinHandle<()>>,
}

impl Drop for Heartbeat {
    fn drop(&mut self) {
        let (lock, cvar) = &*self.stop;
        if let Ok(mut stop) = lock.lock() {
            *stop = true;
            cvar.notify_all();
        }
        if let Some(handle) = self.handle.take() {
            let _ = handle.join();
        }
    }
}

fn spawn_heartbeat(shared: Arc<Mutex<LogShared>>, interval: Duration) -> Heartbeat {
    degenbot_core::worker_census::register(degenbot_core::worker_census::WorkerCensusEntry {
        resource: "cli_progress_heartbeat",
        kind: "std progress heartbeat thread (non-TTY pool-update liveness)",
        count: 1,
        thread_name: "degenbot-cli-progress",
        sizing: "at most one per console invocation (lazy; first pool progress event)",
        binding: "pinned",
    });
    let stop = Arc::new((Mutex::new(false), Condvar::new()));
    let thread_stop = Arc::clone(&stop);
    let handle = std::thread::Builder::new()
        .name(String::from("degenbot-cli-progress"))
        .spawn(move || loop {
            let (lock, cvar) = &*thread_stop;
            let Ok(guard) = lock.lock() else {
                break;
            };
            let guard = match cvar.wait_timeout(guard, interval) {
                Ok((guard, _)) => guard,
                Err(poison) => poison.into_inner().0,
            };
            if *guard {
                break;
            }
            drop(guard);
            let Ok(mut shared) = shared.lock() else {
                break;
            };
            if shared.last_update.elapsed() < interval {
                continue;
            }
            let Some(last_line) = shared.last_line.clone() else {
                continue;
            };
            let since = shared.last_update.elapsed().as_secs();
            let line = format!("{last_line} (still working {since}s)");
            let _ = writeln!(shared.out, "{line}");
            let _ = shared.out.flush();
        })
        .ok();
    Heartbeat { stop, handle }
}

enum Surface {
    Tty {
        multi: MultiProgress,
        bars: BTreeMap<i64, ProgressBar>,
        last_draw: BTreeMap<i64, Instant>,
        unicode: bool,
        color: bool,
    },
    Log {
        shared: Arc<Mutex<LogShared>>,
        last_log: BTreeMap<i64, Instant>,
        heartbeat: Option<Heartbeat>,
        heartbeat_interval: Option<Duration>,
    },
}

impl Surface {
    fn finish(&mut self) {
        match self {
            Self::Tty { multi, bars, .. } => {
                for (_, bar) in std::mem::take(bars) {
                    bar.finish_and_clear();
                    multi.remove(&bar);
                }
                let _ = multi.clear();
            }
            Self::Log {
                shared, heartbeat, ..
            } => {
                heartbeat.take();
                if let Ok(mut shared) = shared.lock() {
                    let _ = shared.out.flush();
                }
            }
        }
    }
}

struct Inner {
    state: PoolState,
    surface: Surface,
}

impl Inner {
    fn write_line(&mut self, line: &str) {
        match &mut self.surface {
            Surface::Tty { multi, .. } => {
                let _ = multi.println(line);
            }
            Surface::Log { shared, .. } => {
                if let Ok(mut shared) = shared.lock() {
                    shared.write_line(line);
                }
            }
        }
    }

    fn publish(&mut self, effect: Effect, config: &RendererConfig) {
        if let Surface::Log {
            shared,
            heartbeat,
            heartbeat_interval,
            ..
        } = &mut self.surface
        {
            if heartbeat.is_none() {
                if let Some(interval) = *heartbeat_interval {
                    *heartbeat = Some(spawn_heartbeat(Arc::clone(shared), interval));
                }
            }
        }
        if let Some(header) = effect.header {
            self.write_line(&header);
        }
        for milestone in effect.milestones {
            self.write_line(&milestone);
        }
        if let Some(chain_id) = effect.remove_bar {
            if let Surface::Tty {
                multi,
                bars,
                last_draw,
                ..
            } = &mut self.surface
            {
                if let Some(bar) = bars.remove(&chain_id) {
                    bar.finish_and_clear();
                    multi.remove(&bar);
                }
                last_draw.remove(&chain_id);
            }
        }
        let Some(chain_id) = effect.draw_chain else {
            return;
        };
        let Some(line) = self.state.render_chain(chain_id) else {
            return;
        };
        match &mut self.surface {
            Surface::Tty {
                multi,
                bars,
                last_draw,
                unicode,
                color,
            } => {
                let now = Instant::now();
                if !effect.force_draw
                    && last_draw
                        .get(&chain_id)
                        .is_some_and(|last| now.duration_since(*last) < config.min_draw)
                {
                    return;
                }
                let bar = bars.entry(chain_id).or_insert_with(|| {
                    let bar = ProgressBar::new(100);
                    bar.enable_steady_tick(Duration::from_millis(SPINNER_TICK_MS));
                    multi.add(bar)
                });
                bar.set_style(progress_style(line.percent.is_some(), *unicode, *color));
                if let Some(percent) = line.percent {
                    bar.set_length(100);
                    bar.set_position(percent.min(100));
                }
                bar.set_message(line.message);
                last_draw.insert(chain_id, now);
            }
            Surface::Log {
                shared, last_log, ..
            } => {
                let now = Instant::now();
                if !effect.force_log
                    && last_log
                        .get(&chain_id)
                        .is_some_and(|last| now.duration_since(*last) < config.log_interval)
                {
                    return;
                }
                let elapsed = self
                    .state
                    .chains
                    .get(&chain_id)
                    .and_then(|chain| chain.started_at)
                    .map_or(Duration::ZERO, |started| now.duration_since(started));
                let mut text = format!("pool update: {}", line.message);
                if let Some(percent) = line.percent {
                    let _ = write!(text, " · {percent}%");
                }
                let _ = write!(text, " · elapsed {}", format_elapsed(elapsed));
                if let Ok(mut shared) = shared.lock() {
                    shared.write_line(&text);
                }
                last_log.insert(chain_id, now);
            }
        }
    }
}

fn progress_style(determinate: bool, unicode: bool, color: bool) -> ProgressStyle {
    let template = match (determinate, color) {
        (true, true) => {
            "{spinner:.cyan} {msg} [{wide_bar:.cyan/blue}] {pos:>3}%  {elapsed_precise}"
        }
        (true, false) => "{spinner} {msg} [{wide_bar}] {pos:>3}%  {elapsed_precise}",
        (false, true) => "{spinner:.cyan} {msg}  {elapsed_precise}",
        (false, false) => "{spinner} {msg}  {elapsed_precise}",
    };
    let style = ProgressStyle::with_template(template)
        .unwrap_or_else(|_| ProgressStyle::default_bar())
        .tick_chars(if unicode {
            "⠋⠙⠹⠸⠼⠴⠦⠧⠇⠏ "
        } else {
            "|/-\\ "
        });
    if determinate {
        style.progress_chars(if unicode {
            "█▉▊▋▌▍▎▏  "
        } else {
            "=> "
        })
    } else {
        style
    }
}

/// The pool-update renderer owned by the console painter.
pub(super) struct PoolRenderer {
    inner: Mutex<Inner>,
    config: RendererConfig,
}

#[derive(Debug, Clone, Copy)]
struct RendererConfig {
    min_draw: Duration,
    log_interval: Duration,
}

impl std::fmt::Debug for PoolRenderer {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("PoolRenderer").finish_non_exhaustive()
    }
}

impl PoolRenderer {
    /// The console surface: a multi-bar TTY display when stderr is a terminal,
    /// otherwise throttled plain progress lines on stderr.
    #[must_use]
    pub(super) fn console() -> Self {
        if std::io::stderr().is_terminal() {
            Self::tty(
                MultiProgress::new(),
                unicode_terminal(),
                color_terminal(),
                Duration::from_millis(MIN_DRAW_INTERVAL_MS),
            )
        } else {
            Self::log_with(
                Box::new(std::io::stderr()),
                DEFAULT_LOG_INTERVAL,
                Some(DEFAULT_HEARTBEAT_INTERVAL),
            )
        }
    }

    fn tty(multi: MultiProgress, unicode: bool, color: bool, min_draw: Duration) -> Self {
        Self {
            inner: Mutex::new(Inner {
                state: PoolState::default(),
                surface: Surface::Tty {
                    multi,
                    bars: BTreeMap::new(),
                    last_draw: BTreeMap::new(),
                    unicode,
                    color,
                },
            }),
            config: RendererConfig {
                min_draw,
                log_interval: DEFAULT_LOG_INTERVAL,
            },
        }
    }

    fn log_with(
        out: Box<dyn Write + Send>,
        interval: Duration,
        heartbeat: Option<Duration>,
    ) -> Self {
        let shared = Arc::new(Mutex::new(LogShared {
            out,
            last_line: None,
            last_update: Instant::now(),
        }));
        Self {
            inner: Mutex::new(Inner {
                state: PoolState::default(),
                surface: Surface::Log {
                    shared,
                    last_log: BTreeMap::new(),
                    heartbeat: None,
                    heartbeat_interval: heartbeat,
                },
            }),
            config: RendererConfig {
                min_draw: Duration::ZERO,
                log_interval: interval,
            },
        }
    }

    /// Apply one parsed event to the renderer.
    pub(super) fn handle_event(&self, event: &PoolEvent) {
        let Ok(mut inner) = self.inner.lock() else {
            return;
        };
        let effect = inner.state.apply_event(event, Instant::now());
        inner.publish(effect, &self.config);
    }

    /// Clear every live surface (process exit or command completion).
    pub(super) fn finish(&self) {
        let Ok(mut inner) = self.inner.lock() else {
            return;
        };
        inner.surface.finish();
    }

    #[cfg(test)]
    pub(super) fn with_capture(capture: Arc<Mutex<Vec<u8>>>, interval: Duration) -> Self {
        struct CaptureWriter(Arc<Mutex<Vec<u8>>>);
        impl std::io::Write for CaptureWriter {
            fn write(&mut self, buf: &[u8]) -> std::io::Result<usize> {
                if let Ok(mut out) = self.0.lock() {
                    out.extend_from_slice(buf);
                }
                Ok(buf.len())
            }
            fn flush(&mut self) -> std::io::Result<()> {
                Ok(())
            }
        }
        Self::log_with(Box::new(CaptureWriter(capture)), interval, None)
    }
}

fn unicode_terminal() -> bool {
    std::env::var("TERM").map_or(true, |term| term != "dumb")
}

fn color_terminal() -> bool {
    std::env::var_os("NO_COLOR").is_none()
}

#[cfg(test)]
mod tests {
    #![expect(clippy::unwrap_used, clippy::panic, clippy::too_many_lines)]

    use std::io::Write as _;
    use std::sync::{Arc, Mutex};
    use std::time::Duration;

    use indicatif::{MultiProgress, ProgressDrawTarget};

    use super::{PoolEvent, PoolRenderer, PoolState};

    fn capture_log(interval: Duration) -> (PoolRenderer, Arc<Mutex<Vec<u8>>>) {
        let capture = Arc::new(Mutex::new(Vec::<u8>::new()));
        (
            PoolRenderer::with_capture(Arc::clone(&capture), interval),
            capture,
        )
    }

    fn text(capture: &Arc<Mutex<Vec<u8>>>) -> String {
        String::from_utf8(capture.lock().unwrap().clone()).unwrap()
    }

    fn run_events() -> Vec<PoolEvent> {
        vec![
            PoolEvent::RunStart {
                mode: String::from("one-shot"),
                target: String::from("latest"),
                chains: vec![1],
            },
            PoolEvent::ChainPrepare {
                chain_id: 1,
                target: String::from("latest"),
            },
            PoolEvent::ChainPrepared { chain_id: 1 },
            PoolEvent::ChainStart {
                chain_id: 1,
                mode: String::from("one-shot"),
                target: String::from("latest"),
            },
            PoolEvent::ExchangeStart {
                chain_id: 1,
                exchange_id: 7,
                exchange: String::from("uniswap_v4"),
            },
            PoolEvent::CensusProgress {
                chain_id: 1,
                exchange_id: 7,
                exchange: String::from("uniswap_v4"),
                read: 50,
                total: 100,
            },
            PoolEvent::CensusDone {
                chain_id: 1,
                exchange_id: 7,
                exchange: String::from("uniswap_v4"),
                committed: 100,
                candidates: 0,
            },
            PoolEvent::CatchUpStart {
                chain_id: 1,
                exchange_id: 7,
                exchange: String::from("uniswap_v4"),
                from_block: 100,
                through_block: 300,
                head_block: 500,
            },
            PoolEvent::CatchUpCommit {
                chain_id: 1,
                exchange_id: 7,
                exchange: String::from("uniswap_v4"),
                through_block: 300,
                head_block: 500,
                complete: false,
            },
            PoolEvent::SnapshotStart {
                chain_id: 1,
                exchange_id: 7,
                exchange: String::from("uniswap_v4"),
                pin: 500,
                subjects: 19,
                total: 100,
                ready: 20,
                pending: 80,
            },
            PoolEvent::SnapshotRead {
                chain_id: 1,
                pin: 500,
                stage: String::from("bitmap"),
                done: 5,
                total: 10,
            },
            PoolEvent::State {
                chain_id: 1,
                exchange_id: 7,
                exchange: String::from("uniswap_v4"),
                total: 100,
                ready: 40,
                pending: 60,
                incomplete: 60,
            },
            PoolEvent::SnapshotCommit {
                chain_id: 1,
                exchange_id: 7,
                exchange: String::from("uniswap_v4"),
                pin: 500,
                subjects: 19,
                elapsed_ms: 1_500,
            },
            PoolEvent::ExchangeDone {
                chain_id: 1,
                exchange_id: 7,
                exchange: String::from("uniswap_v4"),
                outcome: String::from("complete"),
                elapsed_ms: 5_000,
                ready: 100,
                total: 100,
                incomplete: 0,
            },
            PoolEvent::ChainDone {
                chain_id: 1,
                outcome: String::from("complete"),
                elapsed_ms: 5_100,
                ready: 100,
                total: 100,
                incomplete: 0,
            },
        ]
    }

    #[test]
    fn log_surface_records_header_phase_progress_and_milestones() {
        let (renderer, capture) = capture_log(Duration::ZERO);
        for event in run_events() {
            renderer.handle_event(&event);
        }
        let output = text(&capture);
        assert!(output.contains("pool update · chain 1 · one-shot · target latest"));
        assert!(output.contains("census  uniswap_v4  50 / 100 factories"));
        assert!(output.contains("catch-up  uniswap_v4"));
        assert!(output.contains("snapshot  uniswap_v4  ready 40 / 100 pool(s)"));
        assert!(output.contains("bitmap words 5 / 10"));
        assert!(output.contains("✓ snapshot uniswap_v4 · 19 pool(s) at pin 500"));
        assert!(output.contains("✓ uniswap_v4 · 100 / 100 pool(s) ready"));
        assert!(output.contains("✓ chain 1 · complete · 100 / 100 pool(s) ready"));
        renderer.finish();
    }

    #[test]
    fn non_tty_progress_throttles_between_milestones() {
        let (renderer, capture) = capture_log(Duration::from_secs(60));
        for event in run_events() {
            renderer.handle_event(&event);
        }
        let output = text(&capture);
        assert!(output.contains("✓ snapshot uniswap_v4 · 19 pool(s) at pin 500"));
        assert!(output.contains("✓ chain 1 · complete"));
        // The census progress update is throttled behind the exchange start.
        assert!(!output.contains("census  uniswap_v4  50 / 100 factories"));
        renderer.finish();
    }

    #[test]
    fn follow_idle_renders_status_without_a_percentage() {
        let (renderer, capture) = capture_log(Duration::ZERO);
        for event in [
            PoolEvent::RunStart {
                mode: String::from("follow"),
                target: String::from("follow"),
                chains: vec![1],
            },
            PoolEvent::ChainStart {
                chain_id: 1,
                mode: String::from("follow"),
                target: String::from("follow"),
            },
            PoolEvent::ExchangeStart {
                chain_id: 1,
                exchange_id: 7,
                exchange: String::from("uniswap_v4"),
            },
            PoolEvent::Idle {
                chain_id: 1,
                exchange_id: 7,
                exchange: String::from("uniswap_v4"),
                head: 500,
            },
        ] {
            renderer.handle_event(&event);
        }
        let output = text(&capture);
        assert!(output.contains("following uniswap_v4 · head 500 · idle"));
        assert!(!output.contains("100%"));
        renderer.finish();
    }

    #[test]
    fn tty_bars_track_percent_and_remove_on_chain_completion() {
        let renderer = PoolRenderer::tty(
            MultiProgress::with_draw_target(ProgressDrawTarget::hidden()),
            false,
            false,
            Duration::ZERO,
        );
        let events = run_events();
        for event in &events[..8] {
            renderer.handle_event(event);
        }
        {
            let inner = renderer.inner.lock().unwrap();
            let super::Surface::Tty { bars, .. } = &inner.surface else {
                panic!("expected tty surface");
            };
            let bar = bars.get(&1).unwrap();
            assert_eq!(bar.position(), 50, "catch-up through 300/500 is 50%");
            assert!(bar.message().contains("catch-up  uniswap_v4"));
        }
        for event in &events[8..] {
            renderer.handle_event(event);
        }
        {
            let inner = renderer.inner.lock().unwrap();
            let super::Surface::Tty { bars, .. } = &inner.surface else {
                panic!("expected tty surface");
            };
            assert!(bars.is_empty(), "a finished chain must clear its row");
        }
    }

    #[test]
    fn state_render_uses_durable_counts_and_percent() {
        let mut state = PoolState::default();
        state.apply_event(
            &PoolEvent::RunStart {
                mode: String::from("one-shot"),
                target: String::from("123"),
                chains: vec![1],
            },
            std::time::Instant::now(),
        );
        state.apply_event(
            &PoolEvent::ChainStart {
                chain_id: 1,
                mode: String::from("one-shot"),
                target: String::from("123"),
            },
            std::time::Instant::now(),
        );
        state.apply_event(
            &PoolEvent::ExchangeStart {
                chain_id: 1,
                exchange_id: 9,
                exchange: String::from("uniswap_v2"),
            },
            std::time::Instant::now(),
        );
        state.apply_event(
            &PoolEvent::SnapshotStart {
                chain_id: 1,
                exchange_id: 9,
                exchange: String::from("uniswap_v2"),
                pin: 123,
                subjects: 5,
                total: 10,
                ready: 4,
                pending: 6,
            },
            std::time::Instant::now(),
        );
        let line = state.render_chain(1).unwrap();
        assert_eq!(line.percent, Some(40));
        assert!(line.message.contains("ready 4 / 10 pool(s)"));
    }

    #[test]
    fn malformed_event_missing_field_is_ignored_by_parser() {
        let fields = super::Fields::default();
        assert!(PoolEvent::from_fields(&fields).is_none());
    }

    #[test]
    fn capture_writer_flushes_through_log_surface() {
        let (renderer, capture) = capture_log(Duration::ZERO);
        renderer.handle_event(&run_events()[0]);
        let mut out = capture.lock().unwrap();
        out.flush().unwrap();
        assert!(!out.is_empty());
    }
}
