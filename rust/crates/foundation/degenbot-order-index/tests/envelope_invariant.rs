//! Invariant + Spike S1/S2 checks for the convex-hull [`EnvelopeIndex`],
//! which must satisfy the same top-K contract as `ScanTopK`.

#![cfg(feature = "envelope")]
#![expect(clippy::expect_used)]
use alloy_primitives::{I256, U256};
use proptest::prelude::*;

use degenbot_order_index::{EnvelopeIndex, OrderIndex, OrderIndexError};

mod common;
use common::{brute_top_k, check_topk_and_best, point, Cand};

proptest! {
    /// The headline invariant: `top_k` over the hot set == brute-force global
    /// top-K over the whole set, for a wide spread of gas prices.
    #[test]
    fn topk_matches_brute_force(points in prop::collection::vec(point(), 1..500),
                                x in 0u64..2_000_000_000_000,
                                k in 1usize..12) {
        prop_assert!(check_topk_and_best::<EnvelopeIndex<u64>>(
            &points, U256::from(x), k));
    }

    /// Building the hull by incremental `insert` matches a full `rebuild`
    /// (hull size, argmax, top-3) over a randomized sequence.
    #[test]
    fn incremental_insert_matches_rebuild(points in prop::collection::vec(point(), 1..200)) {
        let unique = common::dedup(&points);
        let mut inc = EnvelopeIndex::<u64>::default();
        for c in &unique {
            inc.insert(c.id, c.gas, c.gross)
                .expect("point within seam guard");
        }
        let mut rbd = EnvelopeIndex::<u64>::default();
        for c in &unique {
            rbd.insert(c.id, c.gas, c.gross)
                .expect("point within seam guard");
            rbd.rebuild(); // force tightening step after each insert
        }
        prop_assert_eq!(inc.hull_len(), rbd.hull_len(), "incremental hull size must match rebuild");
        for x in [0u64, 50_000_000_000, 200_000_000_000, 2_000_000_000_000] {
            let x = U256::from(x);
            prop_assert_eq!(inc.best(x).expect("query in guard"), rbd.best(x).expect("query in guard"), "argmax mismatch at x={}", x);
            prop_assert_eq!(inc.top_k(x, 3).expect("query in guard"), rbd.top_k(x, 3).expect("query in guard"), "top-3 mismatch at x={}", x);
        }
    }
}

/// Pruning effectiveness: with a large concave frontier and hundreds of
/// interior points tucked below it, the hot set must be much smaller than the
/// total — otherwise the envelope buys nothing.
#[test]
fn pruning_shrinks_hot_set_for_dominated_data() {
    // A concave (strictly decreasing-slope) frontier of 5 vertices. X = 2e11.
    let frontier = [
        (0u64, 21_000u64, 1_000_000_000_000_000_000_000u128),
        (1, 100_000, 1_500_000_000_000_000_000_000),
        (2, 1_000_000, 3_000_000_000_000_000_000_000),
        (3, 3_000_000, 4_000_000_000_000_000_000_000),
        (4, 6_000_000, 4_500_000_000_000_000_000_000),
    ];
    let x = U256::from(200_000_000_000u64); // 200 gwei
    let k = 3usize;

    let mut idx = EnvelopeIndex::<u64>::default();
    for (id, gas, gross) in frontier {
        idx.insert(id, U256::from(gas), U256::from(gross))
            .expect("point within seam guard");
    }
    // Hundreds of interior points tucked far below the low-gas edge.
    let mut id = 100u64;
    for gas in (22_000u64..99_000).step_by(150) {
        for _ in 0..4 {
            idx.insert(
                id,
                U256::from(gas),
                U256::from(1_000_000_000_000_000_000u128),
            )
            .expect("point within seam guard");
            id += 1;
        }
    }
    let total = idx.len();
    assert!(total > 1000, "expected >1000 points, got {total}");
    assert_eq!(idx.hull_len(), 5, "hull must stay the 5 frontier vertices");

    let hot = idx.hot_len(x, k).expect("query within seam guard");
    assert!(
        hot * 10 < total,
        "x={x}: hot={hot} should be << total={total} (dominance pruning)"
    );
}

/// Spike S1 validation: exact `I256` net + no overflow at the realistic extreme
/// (trillion-token gross ~2^100, high gas, high X).
#[test]
fn s1_extreme_magnitudes_no_panic() {
    let gross = U256::from(1u128) << 100;
    let gas = U256::from(1u64) << 26;
    let x = U256::from(1u64) << 60;
    let mut idx = EnvelopeIndex::<u64>::default();
    idx.insert(0, gas, gross).expect("point within seam guard");
    let top = idx.top_k(x, 1).expect("query within seam guard");
    assert_eq!(top, vec![0]);
    assert_eq!(idx.best(x).expect("query within seam guard"), Some(0));
    assert_eq!(idx.len(), 1);
}

/// Differential against `ScanTopK`: same points, same top-K from both impls.
#[test]
fn envelope_matches_scan_topk() {
    let points = common::dedup(&[
        common::Cand {
            id: 0,
            gas: U256::from(21_000),
            gross: U256::from(1_234_567_890u64),
        },
        common::Cand {
            id: 1,
            gas: U256::from(1_000_000),
            gross: U256::from(9_876_543_210u64),
        },
        common::Cand {
            id: 2,
            gas: U256::from(500_000),
            gross: U256::from(4_444_444_444u64),
        },
        common::Cand {
            id: 3,
            gas: U256::from(3_000_000),
            gross: U256::from(2_222_222_222u64),
        },
    ]);
    let x = U256::from(100_000_000_000u64);
    let want = brute_top_k(&points, x, 3);
    let mut env = EnvelopeIndex::<u64>::default();
    for c in &points {
        env.insert(c.id, c.gas, c.gross)
            .expect("point within seam guard");
    }
    assert_eq!(env.top_k(x, 3).expect("query within seam guard"), want);
    assert_eq!(env.best(x).expect("query within seam guard"), Some(want[0]));
    // sanity: brute_top_k is our reference, cross-check directly
    assert_invariant::<EnvelopeIndex<u64>>(&points, x, 3);
}

/// The invariant, as a directly-asserting helper for plain `#[test]`s.
///
/// # Panics
///
/// Panics if the index violates the contract: `top_k` disagrees with the
/// brute-force reference, `best` is not a stored maximizer, or duplicate ids
/// leak into the ranking.
pub fn assert_invariant<I: OrderIndex<u64> + Default>(points: &[Cand], x: U256, k: usize) {
    assert!(check_topk_and_best::<I>(points, x, k));
}

// Differential across random insert/update/remove sequences: the same ops drive
// both `EnvelopeIndex` (incremental) and `ScanTopK` (brute), and they must agree
// after every mutation. Ids pool into a small range so update/remove actually
// hit existing points.
proptest! {
    #[test]
    fn update_remove_matches_scan_topk(
        ops in prop::collection::vec(op_strategy(), 1..150),
        x in 0u64..2_000_000_000_000,
        k in 1usize..8,
    ) {
        use degenbot_order_index::{EnvelopeIndex, ScanTopK};
        let x = U256::from(x);
        let mut env = EnvelopeIndex::<u64>::new();
        let mut scan = ScanTopK::<u64>::new();
        for op in ops {
            match op {
                Op::Insert(id, gas, gross) => {
                    env.insert(id, gas, gross).expect("point within seam guard");
                    scan.insert(id, gas, gross).expect("point within seam guard");
                }
                Op::Update(id, gas, gross) => {
                    prop_assert_eq!(env.update(id, gas, gross).expect("point within seam guard"), scan.update(id, gas, gross).expect("point within seam guard"));
                }
                Op::Remove(id) => {
                    prop_assert_eq!(env.remove(&id), scan.remove(&id));
                }
            }
            prop_assert_eq!(env.len(), scan.len());
            prop_assert_eq!(env.top_k(x, k).expect("query in guard"), scan.top_k(x, k).expect("query in guard"), "top_k diverged after op {:?}", op);
            prop_assert_eq!(env.best(x).expect("query in guard"), scan.best(x).expect("query in guard"), "best diverged after op {:?}", op);
        }
    }
}

/// A random mutation: insert (upsert), update (existing), or remove, with ids in
/// a small pool so the operations frequently hit present points.
fn op_strategy() -> impl Strategy<Value = Op> {
    (
        any::<u8>(),
        any::<u64>(),
        21_000u64..12_000_000,
        0u128..(1u128 << 100),
    )
        .prop_map(|(a, id, gas, gross)| {
            let id = id % 40; // small pool
            let gas = U256::from(gas);
            let gross = U256::from(gross);
            match a % 3 {
                0 => Op::Insert(id, gas, gross),
                1 => Op::Update(id, gas, gross),
                _ => Op::Remove(id),
            }
        })
}

/// A single differential mutation.
#[derive(Debug, Clone)]
enum Op {
    Insert(u64, U256, U256),
    Update(u64, U256, U256),
    Remove(u64),
}

// The per-block profit floor: `top_k_floor(X,k,min_net)` returns exactly the
// floored brute-force reference, on both impls.
proptest! {
    #[test]
    fn topk_floor_matches_brute(
        points in prop::collection::vec(point(), 1..200),
        x in 0u64..2_000_000_000_000,
        k in 1usize..8,
        floor_frac in 0u64..100,
    ) {
        use degenbot_order_index::{EnvelopeIndex, ScanTopK};
        let unique = common::dedup(&points);
        let x = U256::from(x);
        // floor as a fraction of the max net (so the floor is meaningful)
        let max_net = unique.iter().map(|c| common::net(c, x)).max().unwrap_or(I256::ZERO);
        let min_net = max_net * I256::unchecked_from(i128::from(floor_frac.min(99))) / I256::unchecked_from(100);
        let want = brute_top_k_floor(&unique, x, k, min_net);

        let mut env = EnvelopeIndex::<u64>::default();
        let mut scan = ScanTopK::<u64>::default();
        for c in &unique { env.insert(c.id, c.gas, c.gross).expect("point in guard"); scan.insert(c.id, c.gas, c.gross).expect("point in guard"); }
        prop_assert!(env.top_k_floor(x, k, min_net).expect("query in guard") == want, "envelope floor mismatch");
        prop_assert!(scan.top_k_floor(x, k, min_net).expect("query in guard") == want, "scan floor mismatch");
    }
}

// Random mutations INTERLEAVED with a sequence of X values —
// the per-block pattern (X changes every block, mutations churn between blocks).
// The hot-range reclassification must track both: after every op and at every
// X, top_k / top_k_floor / best equal the brute ScanTopK reference exactly.
proptest! {
    #[test]
    fn mutation_plus_x_sequence_matches_scan_topk(
        ops in prop::collection::vec(op_strategy(), 1..80),
        xs in prop::collection::vec(0u64..2_000_000_000_000, 1..4),
        k in 1usize..8,
    ) {
        use degenbot_order_index::{EnvelopeIndex, ScanTopK};
        let mut env = EnvelopeIndex::<u64>::new();
        let mut scan = ScanTopK::<u64>::new();
        for op in &ops {
            match op {
                Op::Insert(id, gas, gross) => {
                    env.insert(*id, *gas, *gross).expect("point within seam guard");
                    scan.insert(*id, *gas, *gross).expect("point within seam guard");
                }
                Op::Update(id, gas, gross) => {
                    prop_assert_eq!(env.update(*id, *gas, *gross).expect("point within seam guard"), scan.update(*id, *gas, *gross).expect("point within seam guard"));
                }
                Op::Remove(id) => {
                    prop_assert_eq!(env.remove(id), scan.remove(id));
                }
            }
            for x in &xs {
                let x = U256::from(*x);
                prop_assert_eq!(env.top_k(x, k).expect("query in guard"), scan.top_k(x, k).expect("query in guard"), "top_k diverged at x={} after op {:?}", x, op);
                prop_assert_eq!(env.best(x).expect("query in guard"), scan.best(x).expect("query in guard"), "best diverged at x={} after op {:?}", x, op);
                // Floor at a fraction of the current max net exercises the
                // floor filter across the same X sweep.
                // The zero floor exercises the floor-filter path across the
                // same X sweep (negative-net points must drop out).
                let min_net = I256::ZERO;
                prop_assert_eq!(
                    env.top_k_floor(x, k, min_net).expect("query in guard"),
                    scan.top_k_floor(x, k, min_net).expect("query in guard"),
                    "top_k_floor diverged at x={} after op {:?}",
                    x,
                    op
                );
            }
        }
    }
}

#[test]
fn seam_guard_refuses_out_of_range_points_and_queries() {
    use degenbot_order_index::{GAS_CAP, GROSS_CAP, X_CAP};
    let mut idx = EnvelopeIndex::<u64>::default();
    assert!(matches!(
        idx.insert(0, GAS_CAP + U256::from(1u64), U256::ZERO),
        Err(OrderIndexError::GasExceedsCap { .. })
    ));
    assert!(matches!(
        idx.insert(1, U256::ZERO, GROSS_CAP + U256::from(1u64)),
        Err(OrderIndexError::GrossExceedsCap { .. })
    ));
    let above = GROSS_CAP + U256::from(1u64);
    let above_again = GROSS_CAP + U256::from(2u64);
    assert!(idx.insert(2, U256::ZERO, above).is_err());
    assert!(idx.insert(3, U256::ZERO, above_again).is_err());
    assert_eq!(
        idx.len(),
        0,
        "refused points must not collapse into a clamped key"
    );
    assert!(matches!(
        idx.top_k(X_CAP + U256::from(1u64), 1),
        Err(OrderIndexError::GasPriceExceedsCap { .. })
    ));
    assert!(matches!(
        idx.best(X_CAP + U256::from(1u64)),
        Err(OrderIndexError::GasPriceExceedsCap { .. })
    ));
    assert!(matches!(
        idx.hot_len(X_CAP + U256::from(1u64), 1),
        Err(OrderIndexError::GasPriceExceedsCap { .. })
    ));
}

#[test]
fn top_k_never_silently_drops_ids_across_gas_moves() {
    let mut idx = EnvelopeIndex::<u64>::default();
    for id in 0u64..8 {
        idx.insert(
            id,
            U256::from(21_000u64 + id * 1_000),
            U256::from(1_000_000u64),
        )
        .expect("point within seam guard");
    }
    for id in 0u64..8 {
        idx.update(
            id,
            U256::from(21_000u64 + ((id * 3) % 8) * 1_000),
            U256::from(1_000_000u64 + id),
        )
        .expect("update within seam guard");
        let ranked = idx
            .top_k(U256::from(1u64), 8)
            .expect("query within seam guard");
        assert_eq!(
            ranked.len(),
            idx.len(),
            "lossless top-k must retain every live id after gas-bucket moves"
        );
    }
}

/// Brute-force reference for the floored top-K.
fn brute_top_k_floor(points: &[common::Cand], x: U256, k: usize, min_net: I256) -> Vec<u64> {
    let mut ranked: Vec<(I256, u64)> = points
        .iter()
        .map(|c| (common::net(c, x), c.id))
        .filter(|(n, _)| *n >= min_net)
        .collect();
    ranked.sort_by(|a, b| b.0.cmp(&a.0).then(a.1.cmp(&b.1)));
    ranked.truncate(k);
    ranked.into_iter().map(|(_, id)| id).collect()
}
