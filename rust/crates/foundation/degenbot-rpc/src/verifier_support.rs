//! The verifier suites' shared support: the calldata, storage-slot, and
//! recorded-call helpers that the liquidity-verifier tests in this crate,
//! `degenbot-bot`, and `degenbot-simulation` each carried their own copy of.
//!
//! One home, behind the crate's `test-utils` feature: a library crate's
//! `#[cfg(test)]` is invisible to its consumers' tests, so the feature is the
//! seam (the same one the pending-tx pump's frame injection rides). The three
//! production helpers are re-exported from [`crate::liquidity_verifier`], where
//! the verifier itself spends them; `call_key` and `aggregate_return` are the
//! recorded-cassette shapes and are test support only.
//!
//! The copies this replaces disagreed in one place, and the typed arm won:
//! `tick_calldata` answers `Result`, so a tick outside `int24` is a named
//! refusal rather than a panic. Every copy also spelled `call_key` the same
//! way, so the one spelling is stated here once.

use alloy::primitives::Address;

pub use crate::liquidity_verifier::{tick_calldata, v4_nested_slot, v4_state_base_slot};

/// The recorded-cassette key of one call: the target's lowercased EIP-55
/// checksum, a colon, and the calldata as prefixed hex.
#[must_use]
pub fn call_key(to: Address, calldata: &[u8]) -> String {
    format!(
        "{}:0x{}",
        to.to_checksum(None).to_lowercase(),
        alloy::hex::encode(calldata)
    )
}

/// A Multicall3 `aggregate` return carrying one `(success, data)` tuple per
/// call, as prefixed hex — the recorded shape every verifier suite replays.
#[must_use]
pub fn aggregate_return(results: &[(bool, Vec<u8>)]) -> String {
    let values: Vec<alloy::dyn_abi::DynSolValue> = results
        .iter()
        .map(|(success, data)| {
            alloy::dyn_abi::DynSolValue::Tuple(vec![
                alloy::dyn_abi::DynSolValue::Bool(*success),
                alloy::dyn_abi::DynSolValue::Bytes(data.clone()),
            ])
        })
        .collect();
    alloy::hex::encode(alloy::dyn_abi::DynSolValue::Array(values).abi_encode())
}

#[cfg(test)]
#[expect(clippy::expect_used)]
mod tests {
    use super::*;
    use alloy::primitives::{address, B256};

    const POOL: Address = address!("0000000000000000000000000000000000000001");

    /// The int24 boundary is the typed arm's: the extremes encode, and one tick
    /// past either end is a refusal that NAMES the tick instead of panicking.
    #[test]
    fn tick_calldata_refuses_a_tick_outside_int24_by_name() {
        assert!(tick_calldata(-8_388_608).is_ok(), "int24's minimum encodes");
        assert!(tick_calldata(8_388_607).is_ok(), "int24's maximum encodes");
        for out_of_range in [8_388_608, -8_388_609] {
            let refusal =
                tick_calldata(out_of_range).expect_err("a tick outside int24 cannot be encoded");
            let message = refusal.to_string();
            assert!(
                message.contains(&out_of_range.to_string()),
                "the refusal names the tick: {message}"
            );
        }
    }

    /// One spelling of a recorded call: lowercased checksum, colon, prefixed hex.
    #[test]
    fn call_key_is_the_lowercased_checksum_and_prefixed_hex() {
        assert_eq!(
            call_key(POOL, &[0xde, 0xad, 0xbe, 0xef]),
            format!(
                "{}:0xdeadbeef",
                "0x0000000000000000000000000000000000000001"
            )
        );
    }

    /// One tuple per call, in input order, with the success flag first.
    #[test]
    fn aggregate_return_carries_one_tuple_per_call_in_order() {
        let encoded = aggregate_return(&[(true, vec![0xaa]), (false, vec![])]);
        assert!(
            !encoded.starts_with("0x"),
            "the recorded value is bare hex, exactly as the cassette map stores it: {encoded}"
        );
        let expected = alloy::hex::encode(
            alloy::dyn_abi::DynSolValue::Array(vec![
                alloy::dyn_abi::DynSolValue::Tuple(vec![
                    alloy::dyn_abi::DynSolValue::Bool(true),
                    alloy::dyn_abi::DynSolValue::Bytes(vec![0xaa]),
                ]),
                alloy::dyn_abi::DynSolValue::Tuple(vec![
                    alloy::dyn_abi::DynSolValue::Bool(false),
                    alloy::dyn_abi::DynSolValue::Bytes(vec![]),
                ]),
            ])
            .abi_encode(),
        );
        assert_eq!(encoded, expected);
    }

    /// The V4 slot arithmetic: the base is per pool id and stable, and a nested
    /// key — including a negative one — lands in its own slot.
    #[test]
    fn v4_slots_are_pool_scoped_and_key_distinct() {
        let a = B256::with_last_byte(0x0a);
        let b = B256::with_last_byte(0x0b);
        assert_eq!(v4_state_base_slot(a), v4_state_base_slot(a));
        assert_ne!(v4_state_base_slot(a), v4_state_base_slot(b));

        let base = v4_state_base_slot(a);
        assert_ne!(v4_nested_slot(0, base), v4_nested_slot(1, base));
        assert_ne!(
            v4_nested_slot(-1, base),
            v4_nested_slot(1, base),
            "a negative key is sign-extended, not truncated"
        );
    }

    /// The helpers are the ones the verifier itself spends: the re-exported
    /// `tick_calldata` is the production encoding, so a suite replaying a
    /// cassette and the verifier issuing the call cannot disagree about the
    /// bytes a recorded answer is keyed by.
    #[test]
    fn the_reexported_tick_calldata_is_the_verifier_call() {
        use alloy::sol_types::SolCall;

        let encoded = tick_calldata(120).expect("an int24 tick encodes");
        let verifier_call = crate::abi::IUniswapV3Pool::ticksCall {
            tick: 120_i32.try_into().expect("120 is an int24 tick"),
        }
        .abi_encode();
        assert_eq!(
            encoded.as_ref(),
            verifier_call.as_slice(),
            "the support encoding is the verifier's own call"
        );
    }
}
