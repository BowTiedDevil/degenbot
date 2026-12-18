//! The backrun strategy — the first [`PendingTxReaction`] implementation.
//!
//! Given a pending transaction's recovered pool post-states, [`BackrunStrategy`]
//! admits the pools that settle through a supported quote, walks the anchored
//! connector graph for WETH-closing cycles, solves them against the fresh
//! workspace, and prices the best candidate into the wallet-true bid the
//! driver simulates and submits.

use std::collections::HashSet;

use crate::backrun::ObserveReason;
use crate::backrun_engine::{BackrunHopRef, BackrunSolver, LaneCandidate, LaneFamily, PathReject};
use crate::cmd_executor_adapter::{CmdExecutorAdapter, CmdExecutorOutcome};
use crate::execution_context::ExecutionContext;
use crate::project_candidate;
use alloy::primitives::{address, Address, Bytes, U256};
use degenbot_executor::composers::EncodeOptions;
use degenbot_executor::encoders::V4_FEE_ENCODER_MAX;
use degenbot_executor::grammar_ledger::{Bribe, FundingSource, InitialCapital, ProfitCapture};
use degenbot_pathfinding::PoolKind;
use degenbot_pools::state::slot_layout;
use degenbot_pools::TickInfo;
use degenbot_rpc::provider::AlloyProvider;
use degenbot_simulation::sim::evm2::frame_replay::{read_view_word, Evm2ScratchEvm};
use degenbot_simulation::sim::evm2::handle::Evm2ScratchDb;
use degenbot_simulation::sim::journal_pools::{
    PoolFamily, PoolFamilyTag, PoolPostKind, PoolPostState, TypedPoolPost,
};
use degenbot_substrate::connector_index::{V2ConnectorIndex, V2Edge, V3Edge};
use degenbot_substrate::pool_ingress::{
    AdmissionOrigin, IngressDecline, PoolAdmission, PoolIngress, V2Identity, V2State, V3Identity,
    V3State, V4Identity, V4State, VerifyLevel,
};
use hashbrown::HashMap as HbMap;

use crate::anchored_dfs::{resolve_hop, AnchorPool, DfsCycle, ResolvedHop};
use crate::frame_pipeline::{BidEconomics, DiscoverTrace, SolveTrace, StageEvent, StageTrace};
use crate::market_context::MarketContext;
use crate::pending_tx::{ComposedIntent, FrameContext, FrameProduct, GateInput, PendingTxReaction};

use crate::execution_context::ETHEREUM_WETH as WETH;

/// The canonical mainnet USDC address — a supported per-frame quote.
pub const USDC: Address = address!("a0b86991c6218b36c1d19d4a2e9eb0ce3606eb48");
/// The canonical mainnet USDT address — a supported per-frame quote.
pub const USDT: Address = address!("dac17f958d2ee523a2206206994597c13d831ec7");
/// The per-frame quote set: every affected pool may settle its drift cycle
/// in any of these, selected by the touched token's edge degree. Outside
/// the set, a pool keeps its truthful no-quote skip.
pub const SUPPORTED_QUOTES: [Address; 3] = [WETH, USDC, USDT];

/// The composed bundle's bid economics: what the builder gets and the bips
/// the on-chain config word speaks.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct NetBid {
    /// The executor config's bribe bips for THIS bundle: bips of the true
    /// profit delta paid on-chain to the block builder (0 = keep all).
    pub bribe_bips: u16,
    /// The resulting on-chain bribe, `bribe_bips` of gross.
    pub bid_wei: U256,
    /// What lands in executor custody if the bundle lands.
    pub keep_wei: U256,
}

/// The wallet's keep over the gas burn: gas plus 5% margin.
fn wallet_keep(wallet_gas_cost_wei: u128) -> u128 {
    wallet_gas_cost_wei.saturating_mul(105) / 100
}

/// Bid sizing from the wallet's truth: the wallet funds ONLY the bundle's
/// gas — the on-chain bribe is drawn from flash proceeds inside the tx and
/// the un-bribed remainder parks in executor custody (the owner recovers
/// it). Viable only when the solved gross covers `wallet_gas_cost_wei`
/// plus margin; the bribe then takes everything the wallet does not need
/// to keep, capped by `max_bribe_bips` (competitiveness ceiling) and
/// `bid_cap_wei` (per-bundle cap). `None` = the wallet cannot break even —
/// no bid.
///
/// # Panics
///
/// Never: the bips cap keeps the `u16` conversion in range.
#[must_use]
pub fn net_bid(
    gross: u128,
    wallet_gas_cost_wei: u128,
    max_bribe_bips: u16,
    bid_cap_wei: u128,
) -> Option<NetBid> {
    let keep_needed = wallet_keep(wallet_gas_cost_wei);
    if gross <= keep_needed {
        return None;
    }
    let bid_target = (gross - keep_needed).min(bid_cap_wei);
    let bips_cap = u128::from(max_bribe_bips.min(10_000));
    let raw_bips = bid_target.checked_mul(10_000)? / gross;
    let bips = u16::try_from(raw_bips.min(bips_cap)).unwrap_or(u16::MAX);
    let bid_wei = U256::from(bips) * U256::from(gross) / U256::from(10_000u16);
    Some(NetBid {
        bribe_bips: bips,
        bid_wei,
        keep_wei: U256::from(gross) - bid_wei,
    })
}

/// The built-in command policy used at the strategy ceiling and again at the
/// wallet-true net-bid share.
#[must_use]
pub const fn backrun_encode_options(bribe_bips: u16) -> EncodeOptions {
    EncodeOptions {
        use_v4_batch: false,
        // Ordinary validation: the built-in production policy grants the
        // `SelfFund` seed an in-path-flash stream may declare.
        initial_capital: InitialCapital::Held,
        funding: FundingSource::InPathFlash,
        capture: ProfitCapture::Custody,
        bribe: Bribe::Some {
            bips: bribe_bips,
            recipient_idx: 0,
        },
    }
}

#[expect(
    clippy::panic,
    reason = "a ledger rejection is a process-fatal invariant failure"
)]
fn cmd_executor_bytes(
    outcome: CmdExecutorOutcome,
    trace: &mut StageTrace,
) -> Option<alloy::primitives::Bytes> {
    match outcome {
        CmdExecutorOutcome::Encoded(bytes) => Some(bytes),
        CmdExecutorOutcome::Declined(decline) => {
            trace.push(StageEvent::ComposeDecline {
                reason: decline.label(),
            });
            None
        }
        CmdExecutorOutcome::Rejected(rejection) => {
            panic!("cmd_executor ledger validation rejected a derived plan: {rejection:?}")
        }
    }
}

// ─────────────────────────────────────────────────────────────────────────
// Workspace admission (frame-scoped scope; replayed state verbatim)
// ─────────────────────────────────────────────────────────────────────────

/// One settlement quote an admitted pool supports: the quote's identity +
/// DB ids for the fan's `(token, quote)` connector lookups.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct AffectedQuote {
    pub quote: Address,
    pub quote_id: u64,
    /// The pool's OTHER token — the discovery fan's token side.
    pub tok_id: u64,
}

/// An affected pool admitted into THIS frame's scope with its replayed
/// post-target state.
#[derive(Debug, Clone)]
pub struct AffectedPool {
    pub address: Address,
    /// The scope-local workspace id (hop references; dies with the frame).
    pub workspace_pool_id: u64,
    /// The connector-index pool id (discovery exclusion).
    pub index_pool_id: u64,
    pub token0: Address,
    pub token1: Address,
    /// The supported quotes the pool trades (a subset of
    /// [`SUPPORTED_QUOTES`]; empty keeps the truthful no-quote skip). The
    /// discovery fan picks per frame by edge degree.
    pub quotes: Vec<AffectedQuote>,
    pub family: LaneFamily,
}

/// The supported-quote orientations of an admitted pool: one entry per
/// [`SUPPORTED_QUOTES`] member the pool trades, with the other side's DB id
/// for the fan. Unjoined ids drop that orientation (no id, no fan).
fn quote_orientations(rt: &MarketContext, token0: Address, token1: Address) -> Vec<AffectedQuote> {
    let mut out = Vec::new();
    for (quote, other) in [(token0, token1), (token1, token0)] {
        if !SUPPORTED_QUOTES.contains(&quote) {
            continue;
        }
        let Some(quote_id) = rt.token_id(quote) else {
            continue;
        };
        let Some(tok_id) = rt.token_id(other) else {
            continue;
        };
        out.push(AffectedQuote {
            quote,
            quote_id,
            tok_id,
        });
    }
    out
}

/// The frame workspace's typed admit-once owner: every pool entering the
/// frame-scoped [`BackrunSolver`] passes through this guard, which answers an
/// already-admitted pool's workspace id before re-admitting it. A second
/// `admit` of the same address declines as `AlreadyRegistered` and would drop
/// the cycle; the guard turns that duplicate into a typed reuse instead.
pub struct WorkspaceAdmission<'a> {
    solver: &'a mut BackrunSolver,
}

/// How one pool entered the frame workspace through [`WorkspaceAdmission`].
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum AdmittedPool {
    /// The pool was already in the frame workspace; the id is the existing one.
    Reused(u64),
    /// The pool was freshly admitted; the id is the new workspace id.
    Admitted(u64),
}

impl AdmittedPool {
    /// The workspace pool id this outcome answered.
    #[must_use]
    pub const fn workspace_pool_id(self) -> u64 {
        match self {
            Self::Reused(id) | Self::Admitted(id) => id,
        }
    }
}

impl<'a> WorkspaceAdmission<'a> {
    /// Wrap one frame workspace as its admission owner.
    #[must_use]
    pub fn new(solver: &'a mut BackrunSolver) -> Self {
        Self { solver }
    }

    /// The already-admitted workspace id for `address`, if any.
    #[must_use]
    pub fn registered_pool_id(&self, address: &Address) -> Option<u64> {
        self.solver.registered_pool_id(address)
    }

    /// Admit `address` once: answer the existing workspace id when the frame
    /// already holds the pool, otherwise admit through the ingress.
    ///
    /// # Errors
    ///
    /// Returns the ingress's typed [`IngressDecline`] for a fresh admission
    /// that refused; a pool already in the workspace never reaches the
    /// ingress's duplicate-registration door.
    pub async fn admit_once(
        &mut self,
        ingress: &PoolIngress,
        address: Address,
        admission: PoolAdmission,
        verify: VerifyLevel,
        head: u64,
    ) -> Result<AdmittedPool, IngressDecline> {
        if let Some(id) = self.solver.registered_pool_id(&address) {
            return Ok(AdmittedPool::Reused(id));
        }
        let id = self.solver.admit(ingress, admission, verify, head).await?;
        Ok(AdmittedPool::Admitted(id))
    }
}

/// Admit every typed extracted post-state into the frame's fresh workspace
/// scope. Returns the affected pools that BOTH admitted AND trade a supported
/// quote (`SUPPORTED_QUOTES`: WETH, USDC, or USDT).
#[must_use]
pub fn admit_extracted(
    rt: &MarketContext,
    solver: &mut BackrunSolver,
    states: &[PoolPostState],
    seed_block: u64,
    trace: &mut StageTrace,
) -> Vec<AffectedPool> {
    degenbot_core::runtime::get_runtime().block_on(admit_extracted_verified(
        rt,
        solver,
        states,
        seed_block,
        &mut *trace,
    ))
}

#[expect(
    clippy::too_many_lines,
    reason = "the V2/V3/V4 admission arms read top-to-bottom per family"
)]
#[must_use]
pub async fn admit_extracted_verified(
    rt: &MarketContext,
    solver: &mut BackrunSolver,
    states: &[PoolPostState],
    seed_block: u64,
    trace: &mut StageTrace,
) -> Vec<AffectedPool> {
    // One admission skip: the pool and the sub-step that refused it.
    fn skip(trace: &mut StageTrace, pool: Address, stage: &'static str) {
        trace.push(StageEvent::ExtractSkip { pool, stage });
    }
    let mut out = Vec::new();
    let Some(idx) = rt.index() else {
        return out;
    };
    let mut admission = WorkspaceAdmission::new(solver);
    for st in states {
        let PoolPostKind::Typed(tp) = &st.kind else {
            // An untyped post-state is observed but never admitted: a V4 half in
            // a frame that also carried typed states (no V4 lane yet), or a
            // family whose own words the frame never touched. The skip NAMES the
            // family, so a trace never records a V4 cause for a V2 frame.
            let reason = match st.family.tag() {
                PoolFamilyTag::V2Pair => "v2-reserves-absent",
                PoolFamilyTag::V3 => "v3-half-unobserved",
                PoolFamilyTag::V4PoolManager => "v4-half-unobserved",
            };
            skip(trace, st.address, reason);
            continue;
        };
        match &st.family {
            PoolFamily::V2Pair => {
                let TypedPoolPost::V2 { reserves } = tp else {
                    continue;
                };
                let Some(edge) = idx.edge_by_address(st.address) else {
                    continue;
                };
                let (Some(token0), Some(token1)) =
                    (rt.token_addr(edge.token0_id), rt.token_addr(edge.token1_id))
                else {
                    skip(trace, st.address, "token-join");
                    continue;
                };
                let (r0, r1) = (
                    u112_to_u128(reserves.reserve0),
                    u112_to_u128(reserves.reserve1),
                );
                let Ok(fees) = edge.fees.resolve() else {
                    skip(trace, st.address, "v2-fee");
                    continue;
                };
                let Ok(pool) = admission
                    .admit_once(
                        rt.ingress(),
                        st.address,
                        PoolAdmission::V2 {
                            identity: V2Identity {
                                address: st.address,
                                token0,
                                token1,
                                variant: edge.variant,
                                factory: edge.factory,
                                stable_swap: edge.stable_swap,
                            },
                            state: V2State {
                                reserve0: r0,
                                reserve1: r1,
                                fees: degenbot_core::fee::V2FeePair::new(fees.token0, fees.token1),
                            },
                        },
                        rt.verify_level(),
                        seed_block,
                    )
                    .await
                else {
                    skip(trace, st.address, "v2-admit");
                    continue;
                };
                let p_id = pool.workspace_pool_id();
                let quotes = quote_orientations(rt, token0, token1);
                if quotes.is_empty() {
                    skip(trace, st.address, "no-supported-quote");
                } else {
                    out.push(AffectedPool {
                        address: st.address,
                        workspace_pool_id: p_id,
                        index_pool_id: edge.pool_id,
                        token0,
                        token1,
                        quotes,
                        family: LaneFamily::V2 { fees },
                    });
                }
            }
            PoolFamily::V3 {
                layout,
                tick_spacing,
                ..
            } => {
                let TypedPoolPost::V3 {
                    sqrt_price_x96,
                    tick,
                    liquidity,
                    touched_ticks,
                } = tp
                else {
                    continue;
                };
                let spacing = *tick_spacing;
                let Some(edge) = idx.v3_edge_by_address(st.address) else {
                    skip(trace, st.address, "v3-edge");
                    continue;
                };
                let (Some(token0), Some(token1)) =
                    (rt.token_addr(edge.token0_id), rt.token_addr(edge.token1_id))
                else {
                    skip(trace, st.address, "token-join");
                    continue;
                };
                // Nothing is fabricated: an incomplete slot0/liquidity set
                // cannot stage (the scope never fills in missing words).
                let (Some(sqrt), Some(tk), Some(liq)) = (*sqrt_price_x96, *tick, *liquidity) else {
                    skip(trace, st.address, "incomplete-slot0-liquidity");
                    continue;
                };
                let mut tick_data = HbMap::default();
                for t in touched_ticks {
                    tick_data.insert(
                        t.tick,
                        TickInfo {
                            liquidity_gross: alloy::primitives::aliases::U128::from(
                                t.liquidity_gross,
                            ),
                            liquidity_net: t.liquidity_net,
                            block: seed_block,
                        },
                    );
                }
                // The replayed journal carries only ticks the target CROSSED;
                // a shallow swap touches none, leaving a map too sparse to
                // build a solver range sequence (every chain anchored on it
                // then rejects `unusable_pool_state`, deficits=1). The ingress
                // stages the rest with `Db → Chain` precedence — the complete
                // per-tick map the pump maintains, else the sparse bootstrap.
                // Replayed touched ticks win (they are the post-frame facts).
                let crossed = touched_ticks.len();
                trace.push(StageEvent::AnchorStage { pool: st.address });
                let p_id = match admission
                    .admit_once(
                        rt.ingress(),
                        st.address,
                        PoolAdmission::V3 {
                            identity: V3Identity {
                                address: st.address,
                                token0,
                                token1,
                                fee: edge.fee,
                                tick_spacing: spacing,
                            },
                            state: V3State::Carried {
                                sqrt_price_x96: sqrt,
                                liquidity: liq,
                                tick: tk,
                            },
                            slot_layout: *layout,
                            origin: AdmissionOrigin::Replay { overlay: tick_data },
                        },
                        rt.verify_level(),
                        seed_block,
                    )
                    .await
                {
                    Ok(pool) => pool.workspace_pool_id(),
                    Err(decline) => {
                        hop_admit_fail(trace, st.address, decline.stage(), &decline.detail());
                        skip(trace, st.address, "v3-ingress");
                        continue;
                    }
                };
                trace.push(StageEvent::AnchorTicks {
                    pool: st.address,
                    layout: *layout,
                    spacing,
                    tick: tk,
                    liquidity: liq,
                    crossed,
                });
                let quotes = quote_orientations(rt, token0, token1);
                if quotes.is_empty() {
                    skip(trace, st.address, "no-supported-quote");
                } else {
                    out.push(AffectedPool {
                        address: st.address,
                        workspace_pool_id: p_id,
                        index_pool_id: edge.pool_id,
                        token0,
                        token1,
                        quotes,
                        family: LaneFamily::V3 { fee: edge.fee },
                    });
                }
            }
            PoolFamily::V4PoolManager { .. } => {
                let TypedPoolPost::V4 {
                    pool_id,
                    sqrt_price_x96,
                    tick,
                    liquidity,
                    touched_ticks,
                } = tp
                else {
                    continue;
                };
                // The index edge carries the key's fee/spacing/hooks and the
                // manager-keyed DB identity; a typed post with no roster edge
                // has no lane (the manager's touched set may name a pool the
                // connector never loaded).
                let Some(edge) = idx.v4_edge_by_pool_hash(*pool_id) else {
                    skip(trace, st.address, "v4-edge");
                    continue;
                };
                // The executor encodes the V4 fee in 2 bytes; a fee past that
                // bound can never compose, so refuse at admission (the gate
                // says no, rather than the composer failing later).
                if edge.fee >= V4_FEE_ENCODER_MAX {
                    skip(trace, st.address, "v4-fee-encoder-overflow");
                    continue;
                }
                // Nothing is fabricated: an incomplete slot0/liquidity set
                // cannot stage (the scope never fills in missing words).
                let (Some(sqrt), Some(tk), Some(liq)) = (*sqrt_price_x96, *tick, *liquidity) else {
                    skip(trace, st.address, "incomplete-slot0-liquidity");
                    continue;
                };
                let mut tick_data = HbMap::default();
                for t in touched_ticks {
                    tick_data.insert(
                        t.tick,
                        TickInfo {
                            liquidity_gross: alloy::primitives::aliases::U128::from(
                                t.liquidity_gross,
                            ),
                            liquidity_net: t.liquidity_net,
                            block: seed_block,
                        },
                    );
                }
                let p_id = match admission
                    .admit_once(
                        rt.ingress(),
                        st.address,
                        PoolAdmission::V4 {
                            identity: V4Identity {
                                manager: st.address,
                                state_view: edge.state_view,
                                pool_id: *pool_id,
                                token0: edge.token0,
                                token1: edge.token1,
                                fee: edge.fee,
                                tick_spacing: edge.tick_spacing,
                                hooks: edge.hooks,
                            },
                            state: V4State {
                                sqrt_price_x96: sqrt,
                                liquidity: liq,
                                tick: tk,
                            },
                            origin: AdmissionOrigin::Replay { overlay: tick_data },
                        },
                        rt.verify_level(),
                        seed_block,
                    )
                    .await
                {
                    Ok(pool) => pool.workspace_pool_id(),
                    Err(decline) => {
                        hop_admit_fail(trace, st.address, decline.stage(), &decline.detail());
                        skip(trace, st.address, "v4-ingress");
                        continue;
                    }
                };
                let quotes = quote_orientations(rt, edge.token0, edge.token1);
                if quotes.is_empty() {
                    skip(trace, st.address, "no-supported-quote");
                } else {
                    out.push(AffectedPool {
                        address: st.address,
                        workspace_pool_id: p_id,
                        index_pool_id: edge.db_pool_id,
                        token0: edge.token0,
                        token1: edge.token1,
                        quotes,
                        family: LaneFamily::V4 {
                            fee: edge.fee,
                            pool_id: *pool_id,
                            tick_spacing: edge.tick_spacing,
                            hooks: edge.hooks,
                        },
                    });
                }
            }
        }
    }
    out
}

/// U112 → u128 (lossless; the workspace re-validates the uint112 class).
///
/// Two 64-bit limbs ARE the `u128`, so the widening is total: there is no
/// failure arm that could stand in a reserve value the pool does not hold.
fn u112_to_u128(v: alloy::primitives::aliases::U112) -> u128 {
    let [lo, hi] = v.into_limbs();
    u128::from(lo) | (u128::from(hi) << 64)
}
// ─────────────────────────────────────────────────────────────────────────
// Same-chain-view reads (connector state; raw-RPC fallback only)
// ─────────────────────────────────────────────────────────────────────────

/// V2 reserves read through the frame-replay chain view (slot 8). A
/// both-zero reserves word reads through as `None` (the caller falls back or
/// skips); a half-zero pair is returned as `Some((0, n))`.
fn view_v2_reserves(
    scratch: &mut Evm2ScratchEvm<Evm2ScratchDb<'_>>,
    pool: Address,
) -> Option<(u128, u128)> {
    let word = read_view_word(
        scratch.ext_mut(),
        pool,
        U256::from(slot_layout::V2_RESERVES_SLOT),
    )?;
    let parts = slot_layout::decode_v2_reserves_word(word);
    (parts.reserve0 != alloy::primitives::aliases::U112::ZERO
        || parts.reserve1 != alloy::primitives::aliases::U112::ZERO)
        .then(|| (u112_to_u128(parts.reserve0), u112_to_u128(parts.reserve1)))
}

// ─────────────────────────────────────────────────────────────────────────
// Discovery + solve
// ─────────────────────────────────────────────────────────────────────────

/// One declared chain's solve verdict — hop pools + the typed reject — for
/// the JSONL `solve` event. `evaluated` means the envelope gate let the solve
/// run and it returned a result (even one below the incumbent); `profit_wei`
/// then carries that value so sub-incumbent outcomes stay legible.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ChainOutcome {
    /// The hop pool addresses in traversal order.
    pub pools: Vec<Address>,
    /// Whether [`BackrunSolver::evaluate_verdict`] returned `Ok`.
    pub evaluated: bool,
    /// The solved profit in wei when evaluated.
    pub profit_wei: Option<u128>,
    /// The typed reject when not evaluated.
    pub reject: Option<PathReject>,
}

/// Solve stats for the JSONL trace + the composed candidate.
#[derive(Debug, Default, Clone, PartialEq, Eq)]
pub struct SolveStats {
    /// The anchored walker's WETH-entry chains declared / envelope-evaluated
    /// (any depth — 2-hop parity cycles included).
    pub dfs_declared: usize,
    pub dfs_evaluated: usize,
    pub best: Option<LaneCandidate>,
    /// A non-WETH quote fan had connectors but no priceable WETH
    /// normalization lane, so its candidates were refused (the frame's
    /// truthful `non_base_quote` observation when nothing else composed).
    pub non_base_quote_dropped: bool,
    /// The per-chain outcomes behind `dfs_declared` / `dfs_evaluated`.
    pub chains: Vec<ChainOutcome>,
}

/// Evaluate the anchored walker's chains (bounded by the operator's
/// `cycle_max_hops`) through the SAME declare/evaluate/envelope gate as the
/// fans (wei floor vs wei profit),
/// keeping the best. The chains arrive anchor-first in traversal order;
/// selection across fans, quotes, and walker chains still compares wei
/// downstream — this function only bundles the walker surface's counts.
pub fn solve_dfs_chains(
    solver: &mut BackrunSolver,
    chains: &[Vec<BackrunHopRef>],
    gas_floor_wei: U256,
) -> SolveStats {
    let mut stats = SolveStats::default();
    for chain in chains {
        let pools: Vec<Address> = chain.iter().map(|h| h.pool).collect();
        let idx = solver.declare_hops(chain);
        stats.dfs_declared += 1;
        let res = match solver.evaluate_verdict(idx, gas_floor_wei) {
            Ok(res) => res,
            Err(reject) => {
                stats.chains.push(ChainOutcome {
                    pools,
                    evaluated: false,
                    profit_wei: None,
                    reject: Some(reject),
                });
                continue;
            }
        };
        stats.dfs_evaluated += 1;
        let profit = res.profit.to::<u128>();
        stats.chains.push(ChainOutcome {
            pools,
            evaluated: true,
            profit_wei: Some(profit),
            reject: None,
        });
        if stats.best.as_ref().is_some_and(|b| b.profit >= profit) {
            continue;
        }
        stats.best = Some(LaneCandidate {
            path_id: u64::try_from(idx).unwrap_or(u64::MAX),
            hops: chain.clone(),
            optimal_input: res.optimal_input.to::<u128>(),
            hop_outputs: res.hop_outputs.iter().map(|v| v.to::<u128>()).collect(),
            consumed_inputs: res.consumed_inputs.iter().map(|v| v.to::<u128>()).collect(),
            profit,
        });
    }
    stats
}

/// Admit one walker hop's pool at the frame's chain view (raw-RPC fallback)
/// and return its workspace id. A pool whose state reads as unusable
/// (zero reserves, incomplete slot0/liquidity) is skipped, never guessed.
async fn admit_hop_pool(
    rt: &MarketContext,
    admission: &mut WorkspaceAdmission<'_>,
    scratch: &mut Evm2ScratchEvm<Evm2ScratchDb<'_>>,
    provider: &AlloyProvider,
    hop: &ResolvedHop,
    head: u64,
    trace: &mut StageTrace,
) -> Option<u64> {
    let outcome = match hop {
        ResolvedHop::V2(e) => {
            admit_hop_v2(rt, admission, scratch, provider, e, head, trace).await?
        }
        ResolvedHop::V3(e) => admit_hop_v3(rt, admission, e, head, trace).await?,
    };
    if let AdmittedPool::Reused(id) = outcome {
        trace.push(StageEvent::HopReuse {
            pool: *hop.address(),
            workspace_pool_id: id,
        });
    }
    Some(outcome.workspace_pool_id())
}

/// Admit one walker V2 hop: the frame-replay scratch serves a connector the
/// replay already touched, and a cold connector misses to the raw RPC. Both a
/// failed scratch read AND a failed RPC read are admission failures — the
/// sub-step that refused is traced so a declined hop is legible.
async fn admit_hop_v2(
    rt: &MarketContext,
    admission: &mut WorkspaceAdmission<'_>,
    scratch: &mut Evm2ScratchEvm<Evm2ScratchDb<'_>>,
    provider: &AlloyProvider,
    edge: &V2Edge,
    head: u64,
    trace: &mut StageTrace,
) -> Option<AdmittedPool> {
    let address = edge.address;
    let reserves = match view_v2_reserves(scratch, address) {
        Some(r) => r,
        None => match degenbot_rpc::abi::V2Reserves::read(provider, address, None).await {
            // The read's validating decode bounds both words to the pair's
            // `uint112` field, which fits `u128`: these widen the snapshot's
            // width rather than re-check the answer's.
            Ok(reserves) => (
                reserves.reserve0.to::<u128>(),
                reserves.reserve1.to::<u128>(),
            ),
            Err(err) => {
                hop_admit_fail(trace, address, "reserves-rpc", &err.to_string());
                return None;
            }
        },
    };
    let (Some(token0), Some(token1)) =
        (rt.token_addr(edge.token0_id), rt.token_addr(edge.token1_id))
    else {
        hop_admit_fail(trace, address, "token-join", "V2 token id unresolved");
        return None;
    };
    match admission
        .admit_once(
            rt.ingress(),
            address,
            PoolAdmission::V2 {
                identity: V2Identity {
                    address,
                    token0,
                    token1,
                    variant: edge.variant,
                    factory: edge.factory,
                    stable_swap: edge.stable_swap,
                },
                state: V2State {
                    reserve0: reserves.0,
                    reserve1: reserves.1,
                    fees: edge.fees,
                },
            },
            rt.verify_level(),
            head,
        )
        .await
    {
        Ok(outcome) => Some(outcome),
        Err(reason) => {
            hop_admit_fail(trace, address, reason.stage(), &reason.detail());
            None
        }
    }
}

/// Admit one walker V3 hop at head: the ingress reads the pool's `slot0` /
/// `liquidity` scalars and stages the tick map, so this lane never reads a tick
/// word.
async fn admit_hop_v3(
    rt: &MarketContext,
    admission: &mut WorkspaceAdmission<'_>,
    edge: &V3Edge,
    head: u64,
    trace: &mut StageTrace,
) -> Option<AdmittedPool> {
    let address = edge.address;
    let (Some(token0), Some(token1)) =
        (rt.token_addr(edge.token0_id), rt.token_addr(edge.token1_id))
    else {
        hop_admit_fail(trace, address, "token-join", "V3 token id unresolved");
        return None;
    };
    match admission
        .admit_once(
            rt.ingress(),
            address,
            PoolAdmission::V3 {
                identity: V3Identity {
                    address,
                    token0,
                    token1,
                    fee: edge.fee,
                    tick_spacing: edge.tick_spacing,
                },
                state: V3State::Chain,
                slot_layout: edge.layout,
                origin: AdmissionOrigin::Explicit,
            },
            rt.verify_level(),
            head,
        )
        .await
    {
        Ok(outcome) => Some(outcome),
        Err(reject) => {
            // The refused step, not one lumped label: a Db read failure, an
            // archive RPC failure, a width refusal, and an AlreadyRegistered
            // duplicate will not share a line.
            hop_admit_fail(trace, address, reject.stage(), &reject.detail());
            None
        }
    }
}

/// One record per failed hop admission: the exact hop pool + the sub-step
/// that refused it. A declined admission otherwise leaves the chain visibly
/// undeclared (and the solve 100% `unusable_pool_state`) with no cause. The
/// frame module renders the record to the capture.
fn hop_admit_fail(trace: &mut StageTrace, pool: Address, stage: &str, detail: &str) {
    trace.push(StageEvent::HopFail {
        pool,
        stage: stage.to_string(),
        detail: detail.to_string(),
    });
}

/// One WETH-entry cycle hop resolved against the frame: the workspace pool id
/// already admitted (or freshly admitted) for this cycle, its canonical token
/// order, and its lane family. [`cycle_refs`] orients each hop to the
/// traversal from these alone.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct CycleHop {
    pub workspace_pool_id: u64,
    pub pool: Address,
    pub token0: Address,
    pub token1: Address,
    pub family: LaneFamily,
}

/// The executable hop refs of one WETH-entry cycle from its resolved pools in
/// traversal order (`hops[0]` consumes WETH). Each ref's `zfo` orients its
/// canonical token order to the traversal; `None` unless every hop straddles
/// its neighbour and the traversal closes back on WETH.
#[must_use]
pub fn cycle_refs(hops: &[CycleHop], weth: Address) -> Option<Vec<BackrunHopRef>> {
    if hops.is_empty() {
        return None;
    }
    let last = hops.len() - 1;
    let mut in_addr = weth;
    let mut out = Vec::with_capacity(hops.len());
    for (i, h) in hops.iter().enumerate() {
        let zfo = h.token0 == in_addr;
        if !zfo && h.token1 != in_addr {
            return None;
        }
        let out_addr = if zfo { h.token1 } else { h.token0 };
        out.push(BackrunHopRef {
            pool_id: h.workspace_pool_id,
            pool: h.pool,
            token0: h.token0,
            token1: h.token1,
            zfo,
            family: h.family,
        });
        if i == last {
            if out_addr != weth {
                return None;
            }
        } else {
            in_addr = out_addr;
        }
    }
    Some(out)
}

/// The touched pins a cycle carries: how many of its hop pools anchor a
/// touched pool this frame. The per-cycle companion to the frame's pin
/// count, so a cycle riding several touched pools is legible in the trace.
#[must_use]
pub fn cycle_touched_legs(cycle: &DfsCycle, touched: &[AnchorPool]) -> usize {
    cycle
        .pools
        .iter()
        .filter(|key| {
            touched
                .iter()
                .any(|a| a.pool_id == key.0 && a.pool_kind == key.1)
        })
        .count()
}

/// One admissible WETH-entry cycle's walker outcome: the executable chain
/// (when the pool resolution closed) and the admission counters.
#[derive(Debug, Default)]
struct CycleWalk {
    chain: Option<Vec<BackrunHopRef>>,
    admitted: usize,
    unsupported_hop: usize,
    missing_hop: usize,
}

/// Resolve every hop of one WETH-entry cycle against the frame's workspace. A
/// hop whose pool the frame already admitted (a touched pool) reuses its
/// workspace id; every other hop is admitted from its index edge through the
/// same [`admit_hop_pool`] ingress admission the mids use. A cycle whose resolution fails
/// (unresolvable hop, unadmittable pool, non-closing traversal) yields no
/// chain, never a guess.
#[expect(
    clippy::too_many_arguments,
    reason = "the workspace, index, solver, and provider are distinct seams the pipeline threads"
)]
async fn cycle_chain(
    rt: &MarketContext,
    idx: &V2ConnectorIndex,
    affected: &HbMap<u64, &AffectedPool>,
    cycle: &DfsCycle,
    weth_id: u64,
    scratch: &mut Evm2ScratchEvm<Evm2ScratchDb<'_>>,
    solver: &mut BackrunSolver,
    provider: &AlloyProvider,
    head: u64,
    trace: &mut StageTrace,
) -> CycleWalk {
    let mut walk = CycleWalk::default();
    let Some(weth_addr) = rt.token_addr(weth_id) else {
        return walk;
    };
    let mut admission = WorkspaceAdmission::new(solver);
    let mut hops = Vec::with_capacity(cycle.pools.len());
    for key in &cycle.pools {
        if let Some(a) = affected.get(&key.0) {
            hops.push(CycleHop {
                workspace_pool_id: a.workspace_pool_id,
                pool: a.address,
                token0: a.token0,
                token1: a.token1,
                family: a.family,
            });
            continue;
        }
        let h = match resolve_hop(idx, *key) {
            Ok(Some(h)) => h,
            Ok(None) => {
                walk.missing_hop += 1;
                trace.push(StageEvent::MissingHop {
                    pool_id: key.0,
                    kind: format!("{:?}", key.1),
                });
                return walk;
            }
            Err(hop) => {
                walk.unsupported_hop += 1;
                trace.push(StageEvent::UnsupportedHop {
                    pool_id: hop.pool_id,
                    kind: format!("{:?}", hop.kind),
                });
                return walk;
            }
        };
        let (Some(token0), Some(token1)) =
            (rt.token_addr(h.token0_id()), rt.token_addr(h.token1_id()))
        else {
            return walk;
        };
        let Some(ws) = admit_hop_pool(rt, &mut admission, scratch, provider, &h, head, trace).await
        else {
            return walk;
        };
        walk.admitted += 1;
        let pool_address = *h.address();
        hops.push(CycleHop {
            workspace_pool_id: ws,
            pool: pool_address,
            token0,
            token1,
            family: match h {
                ResolvedHop::V2(e) => {
                    let Ok(fees) = e.fees.resolve() else {
                        trace.push(StageEvent::ExtractSkip {
                            pool: pool_address,
                            stage: "v2-fee",
                        });
                        return walk;
                    };
                    LaneFamily::V2 { fees }
                }
                ResolvedHop::V3(e) => LaneFamily::V3 { fee: e.fee },
            },
        });
    }
    walk.chain = cycle_refs(&hops, weth_addr);
    walk
}

// ─────────────────────────────────────────────────────────────────────────
// The backrun strategy (the pending-tx seam's first implementation)
// ─────────────────────────────────────────────────────────────────────────

/// The wallet-true net-bid artifact the decision stage recomposes over a
/// composed candidate, plus the refusal evidence the gate arms read: what
/// the frame produced, and why it may have produced nothing.
#[derive(Default)]
struct NetArtifact {
    bid: Option<NetBidArtifact>,
    /// The solved gross could not cover the wallet's gas plus margin.
    net_gated: bool,
    /// Fixture mode: the frame answered the would-it-bid question without
    /// a live sim.
    fixture_composed: bool,
}

/// A bid-able artifact: the composed bytes, their wallet economics, and the net
/// bid the recompose requested. One value, so no consumer re-checks that the
/// bytes and their economics arrived together.
struct NetBidArtifact {
    calldata: Bytes,
    economics: BidEconomics,
    requested_bid: U256,
}

/// One strategy that reacts to observed pending transactions by backrunning
/// them: it settles a target's pool-state dislocation through a supported
/// quote and bids the surplus.
#[derive(Debug)]
pub struct BackrunStrategy {
    cmd_executor: CmdExecutorAdapter,
}

impl BackrunStrategy {
    #[must_use]
    pub fn new(context: ExecutionContext) -> Self {
        Self {
            cmd_executor: CmdExecutorAdapter::new(context),
        }
    }

    /// The wallet-true net artifact: the ceiling candidate recomposed at the
    /// wallet's breakeven bips. Fixture mode skips the live sim but still
    /// answers whether the frame WOULD have bid.
    fn recompose_net_bid(
        &self,
        cx: &mut FrameContext<'_>,
        best: &LaneCandidate,
        fixture_mode: bool,
        sim_ok: bool,
        max_bundle_wei: U256,
        bribe_bips: u16,
    ) -> NetArtifact {
        if fixture_mode {
            // Historical mode: the live bundle sim is skipped. The wallet
            // gate still runs: whether the frame WOULD have bid is part of
            // the historical answer.
            let cap = u128::try_from(max_bundle_wei).unwrap_or(u128::MAX);
            let net_gated =
                net_bid(best.profit, cx.pl.wallet_gas_cost(), bribe_bips, cap).is_none();
            return NetArtifact {
                net_gated,
                fixture_composed: true,
                ..NetArtifact::default()
            };
        }
        if !sim_ok {
            // The driver's sim verdict stands; nothing recomposes.
            return NetArtifact::default();
        }
        // The wallet economics gate: the wallet funds only the gas (the
        // bribe is drawn from flash proceeds on-chain).
        let wallet_gas_cost = cx.pl.wallet_gas_cost();
        let bid_cap_wei = u128::try_from(max_bundle_wei).unwrap_or(u128::MAX);
        let Some(nb) = net_bid(best.profit, wallet_gas_cost, bribe_bips, bid_cap_wei) else {
            cx.trace.push(StageEvent::NetGateRefusal {
                gross_profit_wei: best.profit,
                wallet_gas_cost_wei: wallet_gas_cost,
            });
            return NetArtifact {
                net_gated: true,
                ..NetArtifact::default()
            };
        };
        // Re-compose the config word with the wallet-true bips. The
        // recomposed bips are only LOWER than the ceiling the sim passed: a
        // smaller bribe strictly eases the executor on-chain profit check,
        // so the passed sim stays valid.
        let (path, result) = project_candidate(best);
        let outcome =
            self.cmd_executor
                .compose(&path, &result, backrun_encode_options(nb.bribe_bips));
        match cmd_executor_bytes(outcome, cx.trace) {
            Some(cd_net) => NetArtifact {
                bid: Some(NetBidArtifact {
                    calldata: cd_net,
                    economics: BidEconomics {
                        gross_profit_wei: best.profit,
                        wallet_gas_cost_wei: wallet_gas_cost,
                        bribe_bips: nb.bribe_bips,
                    },
                    requested_bid: nb.bid_wei.max(U256::from(1)),
                }),
                net_gated: false,
                fixture_composed: false,
            },
            None => NetArtifact::default(),
        }
    }
}

/// The pools one frame admitted into its fresh workspace.
pub type BackrunAffected = Vec<AffectedPool>;

/// The discovery output for one frame: the WETH-closing chains to solve, plus
/// whether a supported-quote fan was dropped for lack of a WETH lane.
pub struct BackrunIntents {
    pub chains: Vec<Vec<BackrunHopRef>>,
    /// Per-chain touched-pool count, aligned with `chains`, so the solve
    /// trace reports how many of a chain's hops pinned a touched pool.
    pub touched_legs: Vec<usize>,
    pub non_base_quote_dropped: bool,
    /// `true` when the context carries no discovery graph or WETH join: the
    /// frame ran no discovery at all and is observed with `no_candidate`.
    pub bailed: bool,
}

impl BackrunIntents {
    fn bailed() -> Self {
        Self {
            chains: Vec::new(),
            touched_legs: Vec::new(),
            non_base_quote_dropped: false,
            bailed: true,
        }
    }
}

/// The solved frame: the aggregate solve stats behind the best candidate.
pub struct BackrunEvaluated {
    pub stats: SolveStats,
}

impl PendingTxReaction for BackrunStrategy {
    type Affected = BackrunAffected;
    type Intents = BackrunIntents;
    type Evaluated = BackrunEvaluated;

    fn name(&self) -> &'static str {
        "backrun"
    }

    fn affected_is_empty(affected: &Self::Affected) -> bool {
        affected.is_empty()
    }

    async fn admit(
        &mut self,
        cx: &mut FrameContext<'_>,
        ctx: &MarketContext,
        workspace: &mut BackrunSolver,
        states: &[PoolPostState],
    ) -> Self::Affected {
        admit_extracted_verified(ctx, workspace, states, cx.head, cx.trace).await
    }

    #[expect(clippy::too_many_lines)]
    async fn discover(
        &mut self,
        cx: &mut FrameContext<'_>,
        ctx: &MarketContext,
        workspace: &mut BackrunSolver,
        scratch: &mut Evm2ScratchEvm<Evm2ScratchDb<'_>>,
        provider: &AlloyProvider,
        affected: &Self::Affected,
    ) -> Self::Intents {
        let Some(idx) = ctx.index() else {
            return BackrunIntents::bailed();
        };
        let Some(weth_id) = ctx.token_id(WETH) else {
            return BackrunIntents::bailed();
        };
        // Every cycle this instance admits is staked in WETH, so an unknown
        // settlement token leaves nothing admissible. Discovery is per-frame
        // over the touched set; WETH gates cycle admission, not pool
        // membership, since a touched pool with no WETH quote is still a
        // legal mid-cycle hop.
        let mut non_base_quote_dropped = false;
        let mut dfs_chains: Vec<Vec<BackrunHopRef>> = Vec::new();
        let mut chain_touched_legs: Vec<usize> = Vec::new();
        let mut dfs_cycles = 0usize;
        let mut non_weth_cycles = 0usize;
        let mut connectors_seen = 0usize;
        let mut unsupported_hop = 0usize;
        let mut missing_hop = 0usize;
        let mut duplicate_cycles = 0usize;
        let mut non_chaining_cycles = 0usize;
        let mut touched: Vec<AnchorPool> = Vec::with_capacity(affected.len());
        let mut admitted_cycles: Vec<DfsCycle> = Vec::new();
        if let Some(graph) = ctx.dfs() {
            // Every touched pool pins on BOTH of its token pairs: a pool with
            // no WETH quote is still a legal mid-cycle hop.
            for a in affected {
                let (Some(token0_id), Some(token1_id)) =
                    (ctx.token_id(a.token0), ctx.token_id(a.token1))
                else {
                    continue;
                };
                touched.push(AnchorPool {
                    pool_id: a.index_pool_id,
                    pool_kind: PoolKind::from(a.family.tag()),
                    token_a_id: token0_id,
                    token_b_id: token1_id,
                });
            }

            // Cycle hop cap: the pin plus up to `cycle_max_hops - 1`
            // connectors (operator-set, minimum 2). Admission rotates each
            // cycle to its WETH stake entry; a no-WETH cycle is refused before
            // it can consume a cap slot.
            let (cycles, refusals) = graph.weth_entry_cycles_with_refusals(
                &touched,
                weth_id,
                ctx.connector_cap.max(1),
                ctx.cycle_max_hops,
            );
            non_weth_cycles = refusals.transform;
            duplicate_cycles = refusals.duplicate_pool;
            non_chaining_cycles = refusals.non_chaining;
            dfs_cycles = cycles.len() + refusals.transform;
            admitted_cycles = cycles;
            let mut affected_by_index: HbMap<u64, &AffectedPool> =
                HbMap::with_capacity(affected.len());
            for a in affected {
                affected_by_index.insert(a.index_pool_id, a);
            }

            // Each WETH-entry directed cycle solves once, whichever touched
            // pool anchored its discovery.
            let mut solved: HashSet<Vec<(u64, bool)>> = HashSet::new();
            for cycle in &admitted_cycles {
                let walk = cycle_chain(
                    ctx,
                    idx,
                    &affected_by_index,
                    cycle,
                    weth_id,
                    scratch,
                    workspace,
                    provider,
                    cx.head,
                    cx.trace,
                )
                .await;
                connectors_seen += walk.admitted;
                unsupported_hop += walk.unsupported_hop;
                missing_hop += walk.missing_hop;
                let Some(chain) = walk.chain else {
                    continue;
                };
                if !solved.insert(chain.iter().map(|h| (h.pool_id, h.zfo)).collect()) {
                    continue;
                }
                chain_touched_legs.push(cycle_touched_legs(cycle, &touched));
                dfs_chains.push(chain);
            }

            // The non-base-quote label is now a cycle-level verdict: it may
            // fire only when no WETH-entered cycle was admitted at all.
            let has_non_weth_quote_pool = affected
                .iter()
                .any(|a| a.quotes.iter().all(|q| q.quote != WETH));
            non_base_quote_dropped = has_non_weth_quote_pool && admitted_cycles.is_empty();
        }
        cx.trace.push(StageEvent::Discover(DiscoverTrace {
            connectors: connectors_seen,
            dfs_cycles,
            dfs_chains: dfs_chains.len(),
            unsupported_hop,
            missing_hop,
            duplicate_cycles,
            non_chaining_cycles,
            affected: affected.len(),
            non_weth_cycles,
            non_base_quote_dropped,
            cycle_max_hops: ctx.cycle_max_hops,
            touched_pools: touched.len(),
            cycles_with_multi_touched: admitted_cycles
                .iter()
                .filter(|c| cycle_touched_legs(c, &touched) > 1)
                .count(),
        }));
        BackrunIntents {
            chains: dfs_chains,
            touched_legs: chain_touched_legs,
            non_base_quote_dropped,
            bailed: false,
        }
    }

    fn evaluate(
        &mut self,
        cx: &mut FrameContext<'_>,
        workspace: &mut BackrunSolver,
        intents: Self::Intents,
    ) -> Self::Evaluated {
        if intents.bailed {
            return BackrunEvaluated {
                stats: SolveStats::default(),
            };
        }
        let mut aggregate = SolveStats::default();
        if !intents.chains.is_empty() {
            let mut dfs_stats = solve_dfs_chains(workspace, &intents.chains, cx.pl.gas_floor_wei);
            aggregate.dfs_declared += dfs_stats.dfs_declared;
            aggregate.dfs_evaluated += dfs_stats.dfs_evaluated;
            if dfs_stats.best.as_ref().is_some_and(|b| {
                aggregate
                    .best
                    .as_ref()
                    .is_none_or(|best| b.profit > best.profit)
            }) {
                aggregate.best = dfs_stats.best.take();
            }
            aggregate.chains.append(&mut dfs_stats.chains);
        }
        aggregate.non_base_quote_dropped |= intents.non_base_quote_dropped;
        // The frame module renders the solve event from this evidence; the
        // stage reports the stats plus the per-chain touched-leg counts.
        cx.trace.push(StageEvent::Solve(SolveTrace {
            touched_legs: intents.touched_legs,
            stats: aggregate.clone(),
        }));
        BackrunEvaluated { stats: aggregate }
    }

    fn compose(
        &mut self,
        cx: &mut FrameContext<'_>,
        evaluated: &Self::Evaluated,
    ) -> Option<ComposedIntent> {
        let best = evaluated.stats.best.clone()?;
        let (path, result) = project_candidate(&best);
        let outcome =
            self.cmd_executor
                .compose(&path, &result, backrun_encode_options(cx.pl.bribe_bips));
        cmd_executor_bytes(outcome, cx.trace).map(|sim_calldata| ComposedIntent {
            sim_calldata,
            profit_wei: best.profit,
            optimal_input_wei: best.optimal_input,
        })
    }

    fn decide(
        &self,
        cx: &mut FrameContext<'_>,
        gate: &GateInput<'_, Self::Evaluated>,
    ) -> FrameProduct {
        let knobs = cx.knobs;
        let pl = cx.pl;
        let GateInput {
            evaluated,
            composed,
            sim_ok,
            spent,
        } = *gate;
        let net = match evaluated.stats.best.as_ref() {
            // The net artifact is born only over a composed candidate.
            Some(best) if composed.is_some() => self.recompose_net_bid(
                cx,
                best,
                pl.fixture_mode,
                sim_ok,
                knobs.max_bundle_wei,
                pl.bribe_bips,
            ),
            _ => NetArtifact::default(),
        };
        // A present stop file drops the frame before any gate answer or bid;
        // the net artifact above is already sized, so the stop file preempts
        // bidding, not that probe.
        if knobs.stop_file.exists() {
            return FrameProduct::Dropped {
                reason: ObserveReason::KillSwitch,
            };
        }
        // The gate reads only inputs born in this stage: the recomposed net
        // bid, the driver's real simulation verdict, and the live knobs. No
        // target classification exists here — a frame that reached the
        // decision stage is actionable by construction.
        let Some(bid) = net.bid else {
            let reason = if net.net_gated {
                ObserveReason::NetAfterGasUnprofitable
            } else if net.fixture_composed {
                ObserveReason::SimSkippedFixtureMode
            } else if composed.is_some() {
                // A composed candidate the bundle sim rejected: forward the
                // real verdict instead of masking it as "no candidate".
                ObserveReason::SimGateFailed
            } else {
                // The observe label tells the truth: a frame that never
                // composed a candidate must not read as "the sim rejected our
                // work".
                ObserveReason::NoCandidate.honest(
                    evaluated.stats.non_base_quote_dropped,
                    evaluated.stats.best.is_some(),
                )
            };
            return FrameProduct::Observed { reason };
        };
        if !knobs.bid_mode_legal() {
            return FrameProduct::Observed {
                reason: ObserveReason::ObserveOnly,
            };
        }
        let bid_wei = bid.requested_bid.min(knobs.max_bundle_wei);
        if spent + bid_wei > knobs.budget_wei {
            return FrameProduct::Observed {
                reason: ObserveReason::BudgetExhausted,
            };
        }
        FrameProduct::Bidding {
            calldata: bid.calldata,
            economics: bid.economics,
            requested_bid: bid.requested_bid,
            bid_wei,
        }
    }
}

#[cfg(test)]
#[expect(
    clippy::expect_used,
    clippy::panic,
    reason = "unit tests: a refused fixture admission is a loud failure"
)]
mod tests {
    use super::*;
    use alloy::primitives::address;
    use degenbot_core::fee::V2FeePair;
    use degenbot_pools::DexVariant;
    use degenbot_substrate::pool_ingress::{PoolIngress, VerifyLevel};

    const TEST_WETH: Address = address!("c02aaa39b223fe8d0a0e5c4f27ead9083c756cc2");
    const TEST_TOK: Address = address!("0000000000000000000000000000000000000aa1");
    const TEST_POOL: Address = address!("000000000000000000000000000000000000b001");

    fn v2_admission() -> PoolAdmission {
        PoolAdmission::V2 {
            identity: V2Identity {
                address: TEST_POOL,
                token0: TEST_TOK,
                token1: TEST_WETH,
                variant: DexVariant::UniswapV2,
                factory: Address::ZERO,
                stable_swap: false,
            },
            state: V2State {
                reserve0: 500_000,
                reserve1: 1_000,
                fees: V2FeePair::from_discovered(Some(3), Some(3), Some(1_000)),
            },
        }
    }

    #[test]
    fn workspace_admission_admits_a_fresh_pool_once() {
        let ingress = PoolIngress::new(None, None);
        let mut solver = BackrunSolver::new();
        let outcome = degenbot_core::runtime::get_runtime()
            .block_on(WorkspaceAdmission::new(&mut solver).admit_once(
                &ingress,
                TEST_POOL,
                v2_admission(),
                VerifyLevel::default(),
                1,
            ))
            .expect("a fresh pool admits");
        let AdmittedPool::Admitted(id) = outcome else {
            panic!("a fresh pool must report Admitted, got {outcome:?}");
        };
        assert_eq!(
            solver.registered_pool_id(&TEST_POOL),
            Some(id),
            "the fresh workspace id belongs to the admitted pool"
        );
    }

    #[test]
    fn workspace_admission_reuses_an_out_of_order_admitted_pool() {
        let ingress = PoolIngress::new(None, None);
        let mut solver = BackrunSolver::new();
        let direct = degenbot_core::runtime::get_runtime()
            .block_on(solver.admit(&ingress, v2_admission(), VerifyLevel::default(), 1))
            .expect("the out-of-order direct admission lands first");
        let outcome = degenbot_core::runtime::get_runtime()
            .block_on(WorkspaceAdmission::new(&mut solver).admit_once(
                &ingress,
                TEST_POOL,
                v2_admission(),
                VerifyLevel::default(),
                1,
            ))
            .expect("a duplicate answers the existing id, never AlreadyRegistered");
        assert_eq!(
            outcome,
            AdmittedPool::Reused(direct),
            "the guard reuses the pool already in the workspace"
        );
        assert_eq!(solver.registered_pool_id(&TEST_POOL), Some(direct));
    }
}
