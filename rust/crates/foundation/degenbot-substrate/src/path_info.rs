//! The command-stream path-info projection: a hop list over `BotState` pool
//! identities becomes the seam's `PathInfo` (the
//! encode-relay flatten).
//!
//! The projection resolves every hop's identity from the shared [`BotState`]
//! and feeds the SAME `PathInfo` to the SAME
//! `degenbot_executor::composers::encode_cmd_stream`, so byte-for-byte
//! encoder parity reduces to "does the projection build identical `HopInfo`
//! field values?" — pinned by the `degenbot-executor` 59-fn golden suite +
//! the `tests/dispatch/` dispatch spy tests.
//!
//! # Unsupported hop families
//!
//! `HopInfo` has only `V2`/`V3`/`V4` variants. The solver's `HopType` enum
//! additionally covers `SolidlyStable`, `BalancerWeighted`, `BalancerStable`,
//! `CurveStableswap` — families with no command-stream encoder arm. The
//! projection returns [`PathInfoBuildError::UnsupportedHopType`] for these; no
//! new encoding capability is added.

use ::degenbot_pools::solve::{HopType, MixedPoolRef};
use degenbot_execution::{HopInfo, PathInfo};
use thiserror::Error;

use crate::executor_hop::{v2_hop, v3_hop, v4_hop};
use crate::BotState;
use degenbot_core::fee::V2Fee;

/// Why [`build_path_info`] could not build a `PathInfo`.
#[derive(Debug, Error)]
pub enum PathInfoBuildError {
    /// A hop's `pool_key` is not registered in the associated `BotState`.
    #[error("pool_id {pool_id} is not registered in the associated BotState")]
    PoolNotRegistered { pool_id: u64 },
    /// The hop's family has no command-stream encoder arm (Solidly /
    /// Balancer / Curve).
    #[error(
        "hop_type {hop_type:?} (pool_id {pool_id}) is not supported by the command-stream encoder"
    )]
    UnsupportedHopType { hop_type: HopType, pool_id: u64 },
}

/// Build the `PathInfo` for a hop list straight off the shared
/// core — the ENGINE-LOCK-FREE form: the inline-sim hook runs
/// in the SOLVE WORKER while the calling cycle holds the engine `Mutex`, so
/// it must NEVER re-enter the engine lock. The projection resolves every
/// hop's identity from the core (engine-then-core discipline: the caller
/// takes the core read directly, holding no engine state).
///
/// # Errors
/// A hop's pool identity is unregistered (or its family has no encoder arm)
/// — the exact [`PathInfoBuildError`] the engine-side projection raises.
pub fn build_path_info(
    core: &BotState,
    pools: &[MixedPoolRef],
) -> Result<PathInfo, PathInfoBuildError> {
    let mut hops = Vec::with_capacity(pools.len());
    for pool_ref in pools {
        hops.push(build_hop_info(core, pool_ref)?);
    }
    Ok(PathInfo::new(hops))
}

/// Resolve one registered hop to its encoder descriptor.
///
/// `pool_ref.pool_key` is the `BotState` `pool_id` (set by the engine's
/// `arb_engine::solve_cycle` registration projection: `pool_key: hop.pool_id`).
fn build_hop_info(core: &BotState, pool_ref: &MixedPoolRef) -> Result<HopInfo, PathInfoBuildError> {
    match pool_ref.hop_type {
        HopType::V2 => match core.pool_entry(pool_ref.pool_key) {
            Some(degenbot_pools::PoolEntry::V2(pool)) => {
                let id = &pool.0;
                // The Python `build_hops_from_pools` computes
                // `fee = int(pool.fee_token0 * 10000)` where the Python
                // `fee_token0` is the FEE fraction `Fraction(denom - gamma, denom)`
                // derived from the Rust retained ratio (see
                // `v2_liquidity_pool.py` — `self._fee_token0 = Fraction(denom - gamma, denom)`).
                // `int()` truncates toward zero; both operands are non-negative so
                // this is floor division. The projection matches by construction,
                // and the conversion is total: the identity's `FeeRatio` bound is
                // exactly the bound a legal charge needs.
                let retained = if pool_ref.zero_for_one {
                    id.fee_token0
                } else {
                    id.fee_token1
                };
                let fee = V2Fee::from_retained(retained);
                Ok(v2_hop(
                    id.address,
                    id.token0,
                    id.token1,
                    fee,
                    pool_ref.zero_for_one,
                ))
            }
            // Aerodrome V2 volatile routes through the V2 solver lane but
            // registers an `AerodromeV2PoolIdentity`; its fee is already the
            // charged `V2Fee` fraction (unidirectional). A stable pool claims
            // the Solidly lane and has no V2 encoder arm.
            Some(degenbot_pools::PoolEntry::AerodromeV2(pool)) if !pool.0.stable => {
                let id = &pool.0;
                Ok(v2_hop(
                    id.address,
                    id.token0,
                    id.token1,
                    id.fee,
                    pool_ref.zero_for_one,
                ))
            }
            Some(degenbot_pools::PoolEntry::AerodromeV2(_)) => {
                Err(PathInfoBuildError::UnsupportedHopType {
                    hop_type: HopType::SolidlyStable,
                    pool_id: pool_ref.pool_key,
                })
            }
            _ => Err(PathInfoBuildError::PoolNotRegistered {
                pool_id: pool_ref.pool_key,
            }),
        },
        HopType::V3 => {
            let id = core
                .pool_slice::<degenbot_pools::V3PoolIdentity>(pool_ref.pool_key)
                .ok_or(PathInfoBuildError::PoolNotRegistered {
                    pool_id: pool_ref.pool_key,
                })?;
            Ok(v3_hop(
                id.address,
                id.token0,
                id.token1,
                id.fee,
                pool_ref.zero_for_one,
            ))
        }
        HopType::V4 => {
            let id = core
                .pool_slice::<degenbot_pools::V4PoolIdentity>(pool_ref.pool_key)
                .ok_or(PathInfoBuildError::PoolNotRegistered {
                    pool_id: pool_ref.pool_key,
                })?;
            Ok(v4_hop(
                id.pool_manager,
                alloy::primitives::B256::new(id.pool_id),
                id.pool_key.currency0,
                id.pool_key.currency1,
                id.pool_key.fee,
                id.pool_key.tick_spacing,
                id.pool_key.hooks,
                pool_ref.zero_for_one,
            ))
        }
        HopType::SolidlyStable
        | HopType::BalancerWeighted
        | HopType::BalancerStable
        | HopType::CurveStableswap => Err(PathInfoBuildError::UnsupportedHopType {
            hop_type: pool_ref.hop_type,
            pool_id: pool_ref.pool_key,
        }),
    }
}

#[cfg(test)]
#[expect(
    clippy::expect_used,
    clippy::panic,
    reason = "tests assert on known-valid fixtures"
)]
mod tests {
    use super::*;
    use alloy::primitives::Address;
    use degenbot_pools::{DexVariant, RegisterAerodromeV2PoolParams};

    /// An Aerodrome V2 volatile pool routes through the V2 solver engine
    /// (`HopType::V2`) while its registered identity is an
    /// `AerodromeV2PoolIdentity`: the projection must resolve that identity,
    /// not report the pool unregistered.
    #[test]
    fn aerodrome_volatile_projects_its_registered_identity_as_a_v2_hop() {
        let pool_address = Address::from([0xae; 20]);
        let token0 = Address::from([0x01; 20]);
        let token1 = Address::from([0x02; 20]);
        let mut core = BotState::new();
        let pool_id = core
            .register_aerodrome_pool(&RegisterAerodromeV2PoolParams {
                token0_decimals: 6,
                token1_decimals: 18,
                address: pool_address,
                token0,
                token1,
                factory: Address::from([0xaf; 20]),
                variant: DexVariant::AerodromeV2Volatile,
                stable: false,
                fee: degenbot_core::fee::V2Fee::new(3, 1_000).expect("valid fee"),
                reserve0: alloy::primitives::aliases::U112::from(1_000_000u64),
                reserve1: alloy::primitives::aliases::U112::from(2_000_000u64),
                update_block: 0,
            })
            .expect("fixture registers");

        let pools = [MixedPoolRef {
            hop_type: HopType::V2,
            pool_key: pool_id,
            zero_for_one: false,
        }];
        let info = build_path_info(&core, &pools).expect("volatile AerodromeV2 projects");

        let HopInfo::V2(hop) = &info.hops[0] else {
            panic!("expected a V2 hop descriptor");
        };
        assert_eq!(hop.pool_address, pool_address);
        assert_eq!(hop.token0_address, token0);
        assert_eq!(hop.token1_address, token1);
        assert_eq!(hop.fee, 30, "3/1000 charged fraction is 30 bips");
        assert!(!hop.zfo);
    }

    /// A hop's family has no command-stream encoder arm: the projection
    /// refuses rather than silently dropping the hop.
    #[test]
    fn unsupported_hop_type_is_refused_by_the_encoder_projection() {
        let core = crate::BotState::new();
        let pools = [MixedPoolRef {
            hop_type: HopType::SolidlyStable,
            pool_key: 0,
            zero_for_one: true,
        }];
        assert!(matches!(
            build_path_info(&core, &pools),
            Err(PathInfoBuildError::UnsupportedHopType {
                hop_type: HopType::SolidlyStable,
                pool_id: 0,
            })
        ));
    }
}
