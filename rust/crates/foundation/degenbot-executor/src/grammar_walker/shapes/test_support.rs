//! Shared fixtures for the per-shape walk probes.
//!
//! Mirrors `tests/command_stream_bytepin.rs` (addresses, hop builders, amount sets,
//! option matrix, FNV-1a hash) so each shape file pins the same stream space
//! at per-file granularity. Test-only; compiled under `cfg(test)` via
//! `shapes.rs`.
#![expect(
    clippy::cast_possible_truncation,
    reason = "fixture hop indices are structurally 0..2"
)]
#![expect(clippy::doc_markdown, reason = "plan-step / ADR identifiers in docs")]
#![expect(
    clippy::unreadable_literal,
    reason = "amount literals intentionally mirror the command_stream fixtures"
)]

use crate::composers::{encode_cmd_stream, EncodeContext, EncodeOptions, EncodeRequest};
use crate::grammar_ledger::Prot;
use alloy::primitives::{address, Address};
use degenbot_execution::{HopInfo, PathInfo, V2HopInfo, V3HopInfo, V4HopInfo};

pub const WETH: Address = address!("C02aaA39b223FE8D0A0e5C4F27eAD9083C756Cc2");
pub const USDC: Address = address!("A0b86991c6218b36c1D19D4a2e9Eb0cE3606eB48");
pub const WBTC: Address = address!("2260FAC5E5542a773Aa44fBCfeDf7C193bc2C599");
pub const PM: Address = address!("000000000004444c5dc75cB358380D2e3dE08A90");
pub const EXECUTOR: Address = address!("DeAd0000000000000000000000000000000000Be");

pub fn v2(in_t: Address, out_t: Address, idx: u8) -> HopInfo {
    HopInfo::V2(V2HopInfo {
        pool_address: Address::from([0xA0 + idx; 20]),
        token0_address: in_t,
        token1_address: out_t,
        fee: 30,
        zfo: true,
    })
}

pub fn v3(in_t: Address, out_t: Address, idx: u8) -> HopInfo {
    HopInfo::V3(V3HopInfo {
        pool_address: Address::from([0xB0 + idx; 20]),
        token0_address: in_t,
        token1_address: out_t,
        fee: 3000,
        zfo: true,
    })
}

pub fn v4(in_t: Address, out_t: Address, idx: u8) -> HopInfo {
    HopInfo::V4(V4HopInfo {
        pool_manager_address: PM,
        pool_id_hex: format!("0x{idx:02x}"),
        currency0_address: in_t,
        currency1_address: out_t,
        fee: 500,
        tick_spacing: 10,
        hook_address: Address::ZERO,
        zfo: true,
    })
}

/// FNV-1a 64-bit (deterministic across runs/processes — no RandomState).
pub fn fnv1a(bytes: &[u8]) -> u64 {
    let mut h: u64 = 0xcbf2_9ce4_8422_2325;
    for &b in bytes {
        h ^= u64::from(b);
        h = h.wrapping_mul(0x100000001b3);
    }
    h
}

/// The frozen amount sets (optimal_input, hop_outputs, consumed_inputs) —
/// same four as the command_stream fixture.
pub fn configs() -> Vec<(u128, Vec<u128>, Vec<u128>)> {
    vec![
        (
            1_000_000_000_000_000_000,
            vec![1_000_000_000_000_000_000; 3],
            vec![999_999_999_999_999_999; 3],
        ),
        (
            1_000_000_000_000_000_000,
            vec![1_000_000_000_000_000_000; 3],
            vec![1_000_000_000_000_000_000; 3],
        ),
        (
            2u128.pow(95),
            vec![2u128.pow(95); 3],
            vec![2u128.pow(95) - 1; 3],
        ),
        (
            2u128.pow(95),
            vec![2u128.pow(95); 3],
            vec![2u128.pow(95); 3],
        ),
    ]
}

/// The frozen option matrix (same labels as the command_stream fixture).
pub fn opts() -> Vec<(&'static str, EncodeOptions)> {
    vec![
        ("base", EncodeOptions::default()),
        (
            "erc6909",
            EncodeOptions {
                capture: crate::grammar_ledger::ProfitCapture::Erc6909,
                use_v4_batch: false,
                ..Default::default()
            },
        ),
        (
            "batch",
            EncodeOptions {
                use_v4_batch: true,
                ..Default::default()
            },
        ),
    ]
}

/// Build the token-cycle hops for a protocol combo (WETH→USDC→WBTC).
pub fn build_hops(combo: &[Prot]) -> Vec<HopInfo> {
    let cycle = [WETH, USDC, WBTC];
    (0..combo.len())
        .map(|i| {
            let (in_t, out_t) = (cycle[i % 3], cycle[(i + 1) % 3]);
            match combo[i] {
                Prot::V2 => v2(in_t, out_t, i as u8),
                Prot::V3 => v3(in_t, out_t, i as u8),
                Prot::V4 => v4(in_t, out_t, i as u8),
            }
        })
        .collect()
}

/// Encode through the public seam and pin the true outcome per ADR-030:
/// stream → `{:016x}` FNV-1a hash, a routine Decline → `None`, a fatal
/// validator Reject (panics) → `Reject`.
#[expect(clippy::too_many_arguments)]
pub fn entry_line(
    family: &str,
    path: PathInfo,
    optimal: u128,
    out: &[u128],
    consumed: &[u128],
    label: &str,
    ci: usize,
    opt: EncodeOptions,
) -> String {
    let ctx = EncodeContext::new(EXECUTOR, PM, WETH);
    let req = EncodeRequest::new(path, optimal, out.to_vec(), consumed.to_vec(), opt);
    let call = || encode_cmd_stream(&ctx, &req);
    match std::panic::catch_unwind(call) {
        Ok(Some(b)) => format!("{family}_{label}_{ci} {:016x}", fnv1a(&b)),
        Ok(None) => format!("{family}_{label}_{ci} None"),
        Err(payload) if is_validator_reject(&payload) => {
            format!("{family}_{label}_{ci} Reject")
        }
        Err(payload) => std::panic::resume_unwind(payload),
    }
}

/// Whether a caught panic is ADR-030's fatal validator Reject, whose payload
/// the encoder states verbatim. Any other panic is a walker/arithmetic/fixture
/// regression that the golden harness must let fail instead of pinning as
/// `Reject`.
fn is_validator_reject(payload: &Box<dyn std::any::Any + Send>) -> bool {
    const REJECT_PREFIX: &str = "executor derivation REJECT (a latent bug, ADR-030)";
    payload
        .downcast_ref::<&str>()
        .is_some_and(|text| text.starts_with(REJECT_PREFIX))
        || payload
            .downcast_ref::<String>()
            .is_some_and(|text| text.starts_with(REJECT_PREFIX))
}

#[cfg(test)]
#[expect(clippy::panic, clippy::unwrap_used)]
mod tests {
    use super::is_validator_reject;

    #[test]
    fn only_the_validator_reject_panic_is_pinned_as_reject() {
        let validator = std::panic::catch_unwind(|| {
            panic!("executor derivation REJECT (a latent bug, ADR-030): boom")
        })
        .unwrap_err();
        assert!(is_validator_reject(&validator));

        let walker = std::panic::catch_unwind(|| panic!("index out of bounds")).unwrap_err();
        assert!(
            !is_validator_reject(&walker),
            "a walker panic must propagate, never be pinned as Reject"
        );
    }
}
