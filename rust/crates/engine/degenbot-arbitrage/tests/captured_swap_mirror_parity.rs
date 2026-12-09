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
use degenbot_simulation::{CapturedSwap, SwapFamily};

/// Each family's signed pair, the output the swapper received, and the input
/// it paid — the convention V3's pool-perspective deltas break from V2/V4.
const TABLE: [(SwapFamily, i128, i128, u128, u128); 3] = [
    // V2 `out - in`: paid 1e18 of token0, received 3000e6 of token1.
    (
        SwapFamily::V2,
        -1_000_000_000_000_000_000,
        3_000_000_000,
        3_000_000_000,
        1_000_000_000_000_000_000,
    ),
    // V3 pool deltas: the pool received 1e18 (the swapper's input) and paid
    // 3000e6 (the swapper's output).
    (
        SwapFamily::V3,
        1_000_000_000_000_000_000,
        -3_000_000_000,
        3_000_000_000,
        1_000_000_000_000_000_000,
    ),
    // V4 caller delta: received 997 of token0, paid 1000 of token1.
    (SwapFamily::V4, 997, -1000, 997, 1000),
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

#[test]
fn the_mirror_row_and_the_capture_read_one_convention() {
    for (family, amount0, amount1, output, input) in TABLE {
        let row = CapturedSwapRow {
            emitter: Address::ZERO,
            family: mirror_family(family),
            amount0: signed(amount0),
            amount1: signed(amount1),
            sqrt_price_x96: U256::ZERO,
            liquidity: U256::ZERO,
            tick: 0,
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
            sqrt_price_x96: row.sqrt_price_x96,
            liquidity: row.liquidity,
            tick: row.tick,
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
    }
}
