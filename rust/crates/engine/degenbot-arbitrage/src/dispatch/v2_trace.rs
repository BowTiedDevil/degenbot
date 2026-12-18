//! The V2-calc reserves probe: the env-gated diagnostic that logs the path's
//! first V2 hop's packed `getReserves()` word from the session's settled view
//! immediately before a candidate path's sim.
//!
//! [`v2_calc_trace`] hangs off the fan-out's per-candidate loop
//! ([`super::fanout::simulate_fanout`]); the parent module owns the why.

use degenbot_core::diag;
use degenbot_execution::HopInfo;

use crate::SimulatePath;

/// `the V2-calc probe` env-gated diagnostic: immediately before each
/// candidate path's sim, read the first V2 hop's reserves word from the
/// session's settled view and log the decoded `reserve0`/`reserve1` plus the
/// hop's token orientation. The loop stops at the first V2 hop, so a
/// multi-V2-hop path logs only that hop. `_v2_get_amount_out` (`V2_SWAP_CALC`,
/// cmd 0x21) reads exactly this word via `getReserves()`, so the logged values
/// are the ground truth for what the sim's V2 output is computed from: a
/// reserves word that no on-chain block holds (synthetic / cached-intra-block /
/// polluted) surfaces here even though every DB layer below the `CacheDB`
/// forwards on-chain state.
///
/// The output is emitted at `debug` level, so it is gated behind the tracing
/// filter (`RUST_LOG=...=debug` / `=trace`) rather than appearing on stderr by
/// default — the `debug` level is the gate.
///
/// The probe reads through the engine's session (ADR-089 cutover: the evm2
/// handle is the only handle).
pub(super) fn v2_calc_trace(
    handle: &mut degenbot_simulation::sim::evm2::handle::Evm2BlockSimHandle<'_>,
    sim_path: &SimulatePath,
) {
    let mut session = handle.session();
    v2_calc_trace_body(&mut session, sim_path);
}

/// The session verb the probe needs (the evm2 session exposes it over its
/// slot table).
trait V2ReservesReader {
    /// The engine's read-error type.
    type Error: std::fmt::Display;
    /// Read + decode the pair's packed reserves word.
    fn read_v2_reserves(
        &mut self,
        pair: alloy::primitives::Address,
    ) -> Result<degenbot_pools::V2ReservesParts, Self::Error>;
}

impl V2ReservesReader for degenbot_simulation::sim::evm2::session::Evm2SimSession<'_, '_> {
    type Error = degenbot_simulation::sim::evm2::session::Evm2SimError;
    fn read_v2_reserves(
        &mut self,
        pair: alloy::primitives::Address,
    ) -> Result<degenbot_pools::V2ReservesParts, Self::Error> {
        Self::read_v2_reserves(self, pair)
    }
}

/// The probe body, generic over a session exposing `read_v2_reserves` over
/// its slot table.
fn v2_calc_trace_body<S: V2ReservesReader>(session: &mut S, sim_path: &SimulatePath) {
    for hop in &sim_path.path_info.hops {
        if let HopInfo::V2(v2) = hop {
            let reserves = match session.read_v2_reserves(v2.pool_address) {
                Ok(reserves) => reserves,
                Err(e) => {
                    diag!(domain = sim, path_id = sim_path.candidate_id.path_id(),
                        deployment_id = sim_path.candidate_id.deployment_id().value(),
                        pair = ?v2.pool_address,
                        %e,
                        "pair reserves read failed"
                    );
                    break;
                }
            };
            diag!(domain = sim, path_id = sim_path.candidate_id.path_id(),
                deployment_id = sim_path.candidate_id.deployment_id().value(),
                pair = ?v2.pool_address,
                token0 = ?v2.token0_address,
                token1 = ?v2.token1_address,
                zfo = v2.zfo,
                fee = v2.fee,
                reserve0 = reserves.reserve0.to::<u128>(),
                reserve1 = reserves.reserve1.to::<u128>(),
                "pair reserves before path execute"
            );
            break;
        }
    }
}
