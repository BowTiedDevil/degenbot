//! The bot-side mirror row carries the same field meanings as the engine's
//! capture: one table states each family's signed pair, the mirror row and the
//! capture are built from it, and the capture's family-aware output/input side
//! is read from those very numbers.
//!
//! The parity lives in this crate because `degenbot-bot` cannot depend on
//! `degenbot-simulation` (ADR-019 D7) while this crate can name both, so the
//! two declarations cannot be merged and must instead be held to one table.
//! Re-tagging a family, re-normalizing an amount, or flipping a sign on either
//! side moves an assertion here.

use alloy::primitives::{Address, I256, U256};
use degenbot_bot::arb_engine::{CapturedSwapRow, InlineSwapFamily};
use degenbot_simulation::{CapturedSwap, PostSwapScalars, PostSwapState, SwapFamily};

/// `sqrtPriceX96` of a 1:1 price (2^96) — a u128, the width the tree's other
/// Q96 fixtures use; the capture stores it in a `U256`.
const SQRT_PRICE_1_1: u128 = 79_228_162_514_264_337_593_543_950_336;

type TableRow = (
    SwapFamily,
    i128,
    i128,
    u128,
    u128,
    Option<(u128, u128, i32)>,
);

/// Each family's signed pair, the output the swapper received, the input it
/// paid, and the post-swap state its event states — the convention V3's
/// pool-perspective deltas break from V2/V4, and the one row that states no
/// post-swap state at all (V2). `None` is ABSENCE, never a zeroed measurement.
const TABLE: [TableRow; 3] = [
    // V2 `out - in`: paid 1e18 of token0, received 3000e6 of token1.
    (
        SwapFamily::V2,
        -1_000_000_000_000_000_000,
        3_000_000_000,
        3_000_000_000,
        1_000_000_000_000_000_000,
        None,
    ),
    // V3 pool deltas: the pool received 1e18 (the swapper's input) and paid
    // 3000e6 (the swapper's output).
    (
        SwapFamily::V3,
        1_000_000_000_000_000_000,
        -3_000_000_000,
        3_000_000_000,
        1_000_000_000_000_000_000,
        Some((SQRT_PRICE_1_1, 1_000_000_000_000, -7)),
    ),
    // V4 caller delta: received 997 of token0, paid 1000 of token1.
    (
        SwapFamily::V4,
        997,
        -1000,
        997,
        1000,
        Some((SQRT_PRICE_1_1, 500_000, 42)),
    ),
];

fn mirror_family(family: SwapFamily) -> InlineSwapFamily {
    match family {
        SwapFamily::V2 => InlineSwapFamily::V2,
        SwapFamily::V3 => InlineSwapFamily::V3,
        SwapFamily::V4 => InlineSwapFamily::V4,
    }
}

#[expect(clippy::expect_used)] // the table's literals fit their signed widths
fn signed(value: i128) -> I256 {
    I256::try_from(value).expect("a table literal fits i256")
}

/// The mirror row is FLAT (plain words) while the capture states its post-swap
/// state as a family-tagged payload, so the two sides' scalar spellings differ
/// by one rule, stated here once: a capture that states no post-swap state
/// (V2) projects onto the row's zero stand-in, and a capture that states one
/// projects its words verbatim.
fn row_scalars(state: Option<(u128, u128, i32)>) -> (U256, U256, i32) {
    state.map_or((U256::ZERO, U256::ZERO, 0), |(sqrt, liquidity, tick)| {
        (U256::from(sqrt), U256::from(liquidity), tick)
    })
}

#[test]
fn the_mirror_row_and_the_capture_read_one_convention() {
    for (family, amount0, amount1, output, input, state) in TABLE {
        let (sqrt_price_x96, liquidity, tick) = row_scalars(state);
        let row = CapturedSwapRow {
            emitter: Address::ZERO,
            family: mirror_family(family),
            amount0: signed(amount0),
            amount1: signed(amount1),
            sqrt_price_x96,
            liquidity,
            tick,
        };

        // The mirror restates the capture: one family tag, the same signed
        // pair, no normalization on either side.
        assert_eq!(
            row.family.as_tag(),
            family.as_tag(),
            "the mirror and the capture spell one family tag"
        );
        let capture = CapturedSwap {
            emitter: row.emitter,
            family,
            amount0: row.amount0,
            amount1: row.amount1,
            // One table drives both: the capture's family-tagged state is the
            // row's flat triple spelled as absence (V2) or measurement.
            state: state.map_or(PostSwapState::AmountsOnly, |(sqrt, liquidity, tick)| {
                PostSwapState::Concentrated(PostSwapScalars {
                    sqrt_price_x96: U256::from(sqrt),
                    liquidity: U256::from(liquidity),
                    tick,
                })
            }),
        };
        assert_eq!(
            capture.amount0, row.amount0,
            "{family:?}: the mirror's amount0 is the capture's amount0"
        );
        assert_eq!(
            capture.amount1, row.amount1,
            "{family:?}: the mirror's amount1 is the capture's amount1"
        );

        // One convention over those numbers: the swapper-received side and the
        // paid side, per family.
        assert_eq!(
            capture.output_amount(),
            Some(U256::from(output)),
            "{family:?}: the received side of ({amount0}, {amount1})"
        );
        assert_eq!(
            capture.input_amount(),
            Some(U256::from(input)),
            "{family:?}: the paid side of ({amount0}, {amount1})"
        );

        // Field parity on the post-swap state: the capture's payload and the
        // row's words agree, and ABSENCE survives the projection (a V2 row's
        // zero stand-in is not a measurement on the capture side).
        assert_eq!(
            capture.post_swap_scalars(),
            state.map(|(sqrt, liquidity, tick)| PostSwapScalars {
                sqrt_price_x96: U256::from(sqrt),
                liquidity: U256::from(liquidity),
                tick,
            }),
            "{family:?}: the capture states the row's scalars, or states none"
        );
        assert_eq!(
            capture.state == PostSwapState::AmountsOnly,
            state.is_none(),
            "{family:?}: absence is the same fact on both sides"
        );
    }
}
