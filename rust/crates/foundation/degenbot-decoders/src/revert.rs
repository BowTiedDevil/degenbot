//! Revert-data taxonomy: classify raw simulation revert return-data into a
//! short stable label.
//!
//! Pure bytes→label transform (no I/O, never panics). Used by the `[sim]`
//! summary to break the `N failed` bucket down by root cause, and by the
//! executor + Simulation paths to tally reverts by canonical error name.
//!
//! This is a sibling decode concern to the event-log decoders
//! (`v2_sync_decoder`, …): both hand-slice EVM bytes into a structured
//! result. The taxonomy lives here (not under the executor or Simulation)
//! so *both* paths consume it without either depending on the other.
//!
//! # Parity gate (`docs/architecture/parity-gate.md`)
//!
//! Every revert category produces a **stable label string** — pinned by the
//! `revert::tests::classify_revert_corpus` fixture corpus covering every
//! category + the truncation / empty / undecodable edge cases. The corpus was
//! captured from the Python `classify_revert` porting oracle, which has since
//! been retired; [`classify_revert`] is now the sole implementation and these
//! fixtures are its contract.

use alloy::hex;
use alloy::primitives::U256;

/// The Solidity `Error(string)` selector — `keccak256("Error(string)")[:4]`.
pub const ERROR_STRING_SELECTOR: &str = "08c379a0";

/// The Solidity `Panic(uint256)` selector — `keccak256("Panic(uint256)")[:4]`.
pub const PANIC_SELECTOR: &str = "4e487b71";

/// Selector (8 lowercase hex chars) → full custom-error signature for the V4
/// `PoolManager` revert selectors. The label drops the params (everything
/// before the first `(`), so `InsufficientProfit(1,2)` and
/// `InsufficientProfit(3,4)` tally together. Each signature is the canonical
/// one declared by `v4-core/src/libraries/Pool.sol`, so a row's selector is
/// exactly `keccak256(signature)[..4]` — the invariant
/// `tests::every_selector_hashes_from_its_stated_signature` pins. Ported from
/// the Python `_V4_REVERT_SELECTORS`, which has since been retired with the
/// rest of the porting oracle.
pub const V4_REVERT_SELECTORS: &[(&str, &str)] = &[
    ("5212cba1", "CurrencyNotSettled()"),
    ("486aa307", "PoolNotInitialized()"),
    ("1e048e1d", "InvalidHookResponse()"),
    ("7c9c6e8f", "PriceLimitAlreadyExceeded(uint160,uint160)"),
    ("9e4d7cc7", "PriceLimitOutOfBounds(uint160)"),
    ("5090d6c6", "AlreadyUnlocked()"),
    ("54e3ca0d", "ManagerLocked()"),
];

/// Selector → full custom-error signature for the `cmd_executor` revert
/// selectors (legacy bare-assert labels + Vyper 0.5.0a3+ custom errors). The
/// custom-error rows state the canonical ABI signature from
/// `rust/crates/foundation/degenbot-executor/releases/v2/contract.vy`, so their selectors hash from it; the
/// two legacy rows carry a bare reason string that predates the
/// `Error(string)` envelope and has no ABI preimage (cited in
/// `tests::LEGACY_NON_ABI_SELECTORS`). Ported from the Python
/// `_EXECUTOR_REVERT_SELECTORS`, which has since been retired with the rest of
/// the porting oracle.
pub const EXECUTOR_REVERT_SELECTORS: &[(&str, &str)] = &[
    // Legacy (bare assert — pre-Vyper-0.5.0a3 reason string, no ABI preimage)
    ("4b9dfc58", "!OWNER"),
    ("49494100", "IIA(insufficient-input-amount)"),
    // Custom errors (Vyper 0.5.0a3+)
    ("8e4a23d6", "Unauthorized(address)"),
    ("b028a63a", "InvalidCallback(address)"),
    ("cf479181", "InsufficientBalance(uint256,uint256)"),
    ("4e88422a", "InsufficientProfit(uint256,uint256)"),
    ("83276224", "InvalidCommand(uint256)"),
    ("60ef0bb0", "BipsTooHigh(uint256)"),
    ("a61be9f0", "InvalidMsgValue(uint256)"),
    ("e5b6bf32", "NotPlainEthTransfer()"),
];

/// A classified revert category. The structured form (a standalone Rust
/// consumer matches on the variant); [`RevertClass::label`] renders the exact
/// Python label string (the parity gate).
///
/// Deliberately classifies *every* revert, even malformed ones — a taxonomy
/// must tally, so the summary always adds up. [`RevertClass::classify`] never
/// panics.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum RevertClass {
    /// Empty return-data (`0x` or empty).
    Empty,
    /// 1–3 bytes of return-data — too short for a 4-byte selector.
    /// Carries the full lowercase hex of the trailing bytes.
    Short(String),
    /// `Panic(uint256 code)` — carries the 256-bit panic code.
    Panic(U256),
    /// `Panic(uint256)` revert whose code word is missing or truncated
    /// (return-data shorter than 4 + 32 bytes).
    PanicUndecodable,
    /// `Error(string)` revert whose length field could not be read
    /// (return-data truncated before the length word).
    ErrorStringUndecodable,
    /// `Error(string)` revert with an empty decoded message.
    ErrorStringEmpty,
    /// `Error(string)` revert — carries the UTF-8-lossy-decoded message.
    ErrorString(String),
    /// A V4 `PoolManager` custom-error selector — carries the params-dropped
    /// base name (e.g. `CurrencyNotSettled`).
    V4Error(&'static str),
    /// A `cmd_executor` custom-error selector — carries the params-dropped
    /// base name (e.g. `InsufficientProfit`).
    ExecutorError(&'static str),
    /// Bare 32-byte numeric revert (Vyper): first 12 bytes all zero.
    NumericRevert,
    /// An unrecognised 4-byte selector — carries the raw selector bytes.
    Unknown([u8; 4]),
}

impl RevertClass {
    /// Classify raw simulation revert return-data into a stable category.
    ///
    /// Never panics: malformed input returns a best-effort variant
    /// (`Short` / `ErrorStringUndecodable` / `Unknown`).
    #[must_use]
    pub fn classify(revert_data: &[u8]) -> Self {
        // Python: hexed = revert_data.hex()  (lowercase, no 0x prefix)
        let hexed = hex::encode(revert_data);
        if hexed.is_empty() {
            return Self::Empty;
        }
        if hexed.len() < 8 {
            // 1–3 bytes: too short for a selector.
            return Self::Short(hexed);
        }
        let selector = &hexed[..8];
        if selector == PANIC_SELECTOR {
            // Panic(uint256 code) — code = bytes[4..36], refused when absent.
            return match panic_code(&hexed) {
                Some(code) => Self::Panic(code),
                None => Self::PanicUndecodable,
            };
        }
        if selector == ERROR_STRING_SELECTOR {
            return classify_error_string(&hexed);
        }
        if let Some(name) = lookup(V4_REVERT_SELECTORS, selector) {
            return Self::V4Error(name);
        }
        if let Some(name) = lookup(EXECUTOR_REVERT_SELECTORS, selector) {
            return Self::ExecutorError(name);
        }
        // Bare 32-byte numeric revert (Vyper): first 12 bytes all zero.
        if hexed.len() >= 64 && hexed.as_bytes()[..24].iter().all(|&c| c == b'0') {
            return Self::NumericRevert;
        }
        Self::Unknown([
            revert_data[0],
            revert_data[1],
            revert_data[2],
            revert_data[3],
        ])
    }

    /// Render the canonical label for this category (the parity gate).
    #[must_use]
    pub fn label(&self) -> String {
        match self {
            Self::Empty => "empty".to_string(),
            Self::Short(h) => format!("short:{h}"),
            Self::Panic(code) => format!("Panic(0x{code:x})"),
            Self::PanicUndecodable => "Panic(undecodable)".to_string(),
            Self::ErrorStringUndecodable => "Error(string:undecodable)".to_string(),
            Self::ErrorStringEmpty => "Error(string:empty)".to_string(),
            Self::ErrorString(msg) => msg.clone(),
            Self::V4Error(name) | Self::ExecutorError(name) => (*name).to_string(),
            Self::NumericRevert => "numeric-revert".to_string(),
            Self::Unknown(sel) => format!("unknown:0x{}", hex::encode(sel)),
        }
    }
}

/// Read the `Panic(uint256)` code from `hexed[8..72]` (bytes 4..36), or
/// `None` when the return-data is shorter than 36 bytes or the word is not
/// valid hex. The caller maps absence to `PanicUndecodable`, never to a
/// plausible code 0.
fn panic_code(hexed: &str) -> Option<U256> {
    if hexed.len() < 72 {
        return None;
    }
    // hexed[8..72] is exactly 64 hex chars (32 bytes) — a 256-bit big-endian.
    U256::from_str_radix(&hexed[8..72], 16).ok()
}

/// Classify an `Error(string)` revert. Python unpacks the standard layout
/// `[sel:4][offset:32][len:32][data:N]` (assumes offset = 0x20 — does NOT read
/// the offset field, matching the oracle exactly).
///
/// - `str_len = int(hexed[72:136], 16)` — the length word (bytes 36..68).
/// - `msg = bytes.fromhex(hexed[136..136 + str_len*2]).decode("utf-8",
///   errors="replace")`, truncated to available.
///
/// Undecodable ⟺ the length-word slice is empty (return-data length ≤ 36
/// bytes / `hexed.len() ≤ 72`), mirroring the Python `ValueError` on
/// `int("", 16)`. An empty decoded message → `Error(string:empty)`.
fn classify_error_string(hexed: &str) -> RevertClass {
    // Python: str_len = int(hexed[8+64 : 8+128], 16) = int(hexed[72:136], 16).
    // The slice clamps to available; empty (len ≤ 72) → ValueError → undecodable.
    let len_slice_end = hexed.len().min(136);
    if len_slice_end <= 72 {
        return RevertClass::ErrorStringUndecodable;
    }
    let len_slice = &hexed[72..len_slice_end];
    let Ok(str_len) = U256::from_str_radix(len_slice, 16) else {
        return RevertClass::ErrorStringUndecodable;
    };
    // Python: msg = bytes.fromhex(hexed[str_start : str_start + str_len*2])
    //   where str_start = 8 + 64 + 64 = 136.
    // str_len*2 as a byte count, clamped to the available bytes (Python slicing
    // clamps; we saturate the U256→usize to avoid overflow on huge lens).
    let str_start = 136_usize;
    if str_start >= hexed.len() {
        // No data bytes at all — empty message.
        return RevertClass::ErrorStringEmpty;
    }
    let take = str_len
        .saturating_mul(U256::from(2_usize))
        .to::<usize>()
        .min(hexed.len() - str_start);
    // The data slice is even-aligned (str_start=136 is even; the whole hexed is
    // even-length), so hex::decode succeeds — matching Python's
    // bytes.fromhex (which would raise ValueError on odd-length, unreachable
    // here). A malformed-but-truncated half is impossible.
    let Ok(msg_bytes) = hex::decode(&hexed[str_start..str_start + take]) else {
        return RevertClass::ErrorStringUndecodable;
    };
    // Python: .decode("utf-8", errors="replace") — U+FFFD per ill-formed byte.
    let msg = String::from_utf8_lossy(&msg_bytes).into_owned();
    if msg.is_empty() {
        RevertClass::ErrorStringEmpty
    } else {
        RevertClass::ErrorString(msg)
    }
}

/// Look up a selector (8 lowercase hex chars) in a `(selector, signature)`
/// table and return the params-dropped base name — the part before the first
/// `(`, or the whole signature if it has no params. Matches Python's
/// `sig.split("(", 1)[0]`.
fn lookup(table: &'static [(&'static str, &'static str)], selector: &str) -> Option<&'static str> {
    table
        .iter()
        .find(|(sel, _)| *sel == selector)
        .map(|(_, sig)| {
            // sig is a &'static str; splitting yields a &'static str substring.
            sig.split('(').next().unwrap_or(sig)
        })
}

/// Convenience: classify revert-data and render the Python label in one call.
///
/// Equivalent to [`RevertClass::classify`]`(...).`[`label`][RevertClass::label].
#[must_use]
pub fn classify_revert(revert_data: &[u8]) -> String {
    RevertClass::classify(revert_data).label()
}

#[cfg(test)]
mod tests {
    use super::*;

    // ── parity gate vs the retired Python `classify_revert` oracle ──────
    //
    // Every fixture's expected label was captured from the Python
    // `classify_revert` porting oracle, which has since been retired (the
    // corpus was validated against the live Python function — 0 mismatches).
    // The fixtures cover every category + the truncation / empty /
    // undecodable / odd-boundary edge cases; they are the contract the Rust
    // taxonomy must meet.

    /// `(revert_data_hex, expected_python_label)` — the parity-gate corpus.
    /// Built at runtime (Rust `&str` has no repeat operator); the strings are
    /// the same bytes the retired Python oracle was run against.
    fn parity_fixtures() -> Vec<(String, &'static str)> {
        let z = |n: usize| "0".repeat(n * 2);
        vec![
            (String::new(), "empty"),
            ("de".to_string(), "short:de"),
            ("deadbe".to_string(), "short:deadbe"),
            ("12345678".to_string(), "unknown:0x12345678"),
            // Panic(uint256)
            (format!("4e487b71{}", z(32)), "Panic(0x0)"),
            (format!("4e487b71{}11", z(31)), "Panic(0x11)"),
            (format!("4e487b71{}1234", z(30)), "Panic(0x1234)"),
            ("4e487b71".to_string(), "Panic(undecodable)"), // len < 72
            (format!("4e487b71{}ff", z(10)), "Panic(undecodable)"), // len 30 < 72
            // Error(string): [sel][offset:32][len:32][data:N]
            (
                format!(
                    "08c379a0{}000000000000000000000000000000000000000000000000000000000000000568656c6c6f{}",
                    z(32), z(21)
                ),
                "hello",
            ),
            (
                format!(
                    "08c379a0{}0000000000000000000000000000000000000000000000000000000000000000",
                    z(32)
                ),
                "Error(string:empty)",
            ),
            ("08c379a0".to_string(), "Error(string:undecodable)"), // len ≤ 72
            (format!("08c379a0{}", z(32)), "Error(string:undecodable)"), // len == 72
            // V4 selectors (params dropped)
            ("5212cba1".to_string(), "CurrencyNotSettled"),
            (format!("486aa307{}", z(32)), "PoolNotInitialized"),
            (
                format!("7c9c6e8f{}{}", z(31) + "ff", z(32)),
                "PriceLimitAlreadyExceeded",
            ),
            (format!("9e4d7cc7{}", z(31) + "01"), "PriceLimitOutOfBounds"),
            ("54e3ca0d".to_string(), "ManagerLocked"),
            // cmd_executor selectors
            (format!("49494100{}", z(32)), "IIA"),
            ("4b9dfc58".to_string(), "!OWNER"), // no "(" in signature
            (format!("8e4a23d6{}", z(32)), "Unauthorized"),
            (format!("4e88422a{}", z(64)), "InsufficientProfit"),
            (format!("83276224{}", "1".repeat(64)), "InvalidCommand"),
            (format!("60ef0bb0{}", z(32)), "BipsTooHigh"),
            ("e5b6bf32".to_string(), "NotPlainEthTransfer"),
            (format!("a61be9f0{}", "f".repeat(64)), "InvalidMsgValue"),
            (format!("cf479181{}", z(64)), "InsufficientBalance"),
            (format!("b028a63a{}", z(32)), "InvalidCallback"),
            // numeric-revert (Vyper bare 32-byte): first 12 bytes all zero
            (z(32), "numeric-revert"),
            (format!("{}1234", z(30)), "numeric-revert"),
            (format!("{}ff", z(31)), "numeric-revert"),
            (format!("00000000{}", z(28)), "numeric-revert"),
            // unknown selectors
            (format!("deadbeef{}", z(32)), "unknown:0xdeadbeef"),
            ("cafebabe".to_string(), "unknown:0xcafebabe"),
            // first 12 bytes NOT all zero → not numeric → unknown (sel 00000000)
            (format!("{}01{}", z(11), z(20)), "unknown:0x00000000"),
        ]
    }

    #[test]
    fn classify_revert_corpus() {
        for (hex_str, expected) in parity_fixtures() {
            let bytes = hex::decode(&hex_str).unwrap_or_default();
            let label = classify_revert(&bytes);
            assert_eq!(
                &label, expected,
                "revert_data=0x{hex_str}: Rust label {label:?} != expected {expected:?}"
            );
        }
    }

    /// Independent per-category expectations: what `classify` must return
    /// for one input of each category, and the label that variant must
    /// render. Both sides are written out from the parity-gate contract by
    /// hand — neither is computed through the other — so a misfiled variant,
    /// a swapped label arm, or a drifted format fails here.
    #[test]
    fn every_category_classifies_to_its_variant_and_renders_its_label() {
        let z = |n: usize| "0".repeat(n * 2);
        let cases: Vec<(String, RevertClass, &str)> = vec![
            (String::new(), RevertClass::Empty, "empty"),
            (
                "de".to_string(),
                RevertClass::Short("de".to_string()),
                "short:de",
            ),
            (
                "4e487b71".to_string(),
                RevertClass::PanicUndecodable,
                "Panic(undecodable)",
            ),
            (
                format!("4e487b71{}", z(32)),
                RevertClass::Panic(U256::ZERO),
                "Panic(0x0)",
            ),
            (
                format!("4e487b71{}11", z(31)),
                RevertClass::Panic(U256::from(0x11)),
                "Panic(0x11)",
            ),
            (
                "08c379a0".to_string(),
                RevertClass::ErrorStringUndecodable,
                "Error(string:undecodable)",
            ),
            (
                format!(
                    "08c379a0{}0000000000000000000000000000000000000000000000000000000000000000",
                    z(32)
                ),
                RevertClass::ErrorStringEmpty,
                "Error(string:empty)",
            ),
            (
                format!(
                    "08c379a0{}000000000000000000000000000000000000000000000000000000000000000568656c6c6f{}",
                    z(32),
                    z(21)
                ),
                RevertClass::ErrorString("hello".to_string()),
                "hello",
            ),
            (
                "5212cba1".to_string(),
                RevertClass::V4Error("CurrencyNotSettled"),
                "CurrencyNotSettled",
            ),
            (
                format!("486aa307{}", z(32)),
                RevertClass::V4Error("PoolNotInitialized"),
                "PoolNotInitialized",
            ),
            (
                "4b9dfc58".to_string(),
                RevertClass::ExecutorError("!OWNER"),
                "!OWNER",
            ),
            (
                format!("4e88422a{}", z(64)),
                RevertClass::ExecutorError("InsufficientProfit"),
                "InsufficientProfit",
            ),
            (z(32), RevertClass::NumericRevert, "numeric-revert"),
            (
                format!("deadbeef{}", z(32)),
                RevertClass::Unknown([0xde, 0xad, 0xbe, 0xef]),
                "unknown:0xdeadbeef",
            ),
        ];
        for (hex_str, expected_variant, expected_label) in cases {
            let bytes = hex::decode(&hex_str).unwrap_or_default();
            let variant = RevertClass::classify(&bytes);
            assert_eq!(
                variant, expected_variant,
                "classify(0x{hex_str}) must yield {expected_variant:?}"
            );
            assert_eq!(
                variant.label(),
                expected_label,
                "{expected_variant:?} must render {expected_label:?}"
            );
        }
    }

    // ── selector-table integrity ────────────────────────────────────────
    //
    // A transposed digit in a selector column silently reclassifies every
    // revert of that error as `unknown:0x...`, so each row is checked against
    // `keccak256` of the signature it states.

    /// Rows whose reason string predates Vyper's `Error(string)` envelope: no
    /// ABI preimage exists, so the selector was recorded from observed revert
    /// data. Every other row must hash from its stated signature; citing a row
    /// here is the only exemption, and a cited selector must still be a row.
    const LEGACY_NON_ABI_SELECTORS: &[&str] = &["4b9dfc58", "49494100"];

    const TABLES: &[(&str, &[(&str, &str)])] = &[
        ("V4", V4_REVERT_SELECTORS),
        ("executor", EXECUTOR_REVERT_SELECTORS),
    ];

    /// `keccak256(preimage)[..4]` in the tables' 8-lowercase-hex form.
    fn selector_of(preimage: &str) -> String {
        hex::encode(&alloy::primitives::keccak256(preimage.as_bytes())[..4])
    }

    #[test]
    fn every_selector_hashes_from_its_stated_signature() {
        for (table_name, table) in TABLES {
            for (selector, signature) in *table {
                if LEGACY_NON_ABI_SELECTORS.contains(selector) {
                    continue;
                }
                assert_eq!(
                    selector_of(signature),
                    *selector,
                    "{table_name} row {signature:?}: selector {selector} is not \
                     keccak256(signature)[..4] — it can never match a real revert"
                );
            }
        }
    }

    #[test]
    fn legacy_selector_citations_name_table_rows() {
        for cited in LEGACY_NON_ABI_SELECTORS {
            assert!(
                EXECUTOR_REVERT_SELECTORS
                    .iter()
                    .any(|(selector, _)| selector == cited),
                "cited non-ABI selector {cited} is not an executor table row"
            );
        }
    }

    #[test]
    fn selector_tables_are_well_formed() {
        let mut seen: std::collections::HashMap<&str, &str> = std::collections::HashMap::new();
        for (table_name, table) in TABLES {
            for (selector, signature) in *table {
                assert!(
                    selector.len() == 8
                        && selector
                            .bytes()
                            .all(|b| b.is_ascii_digit() || (b'a'..=b'f').contains(&b)),
                    "{table_name} row {signature:?}: {selector:?} is not 8 lowercase hex chars"
                );
                let displaced = seen.insert(*selector, *signature);
                assert!(
                    displaced.is_none(),
                    "{table_name} row {signature:?}: selector {selector} already maps to \
                     {displaced:?} — the later row is unreachable"
                );
            }
        }
    }

    #[test]
    fn truncated_panic_payload_is_undecodable_not_panic_zero() {
        assert_eq!(
            RevertClass::classify(&[0x4e, 0x48, 0x7b, 0x71]),
            RevertClass::PanicUndecodable
        );
        assert_eq!(
            RevertClass::classify(&[0x4e, 0x48, 0x7b, 0x71, 0x00]),
            RevertClass::PanicUndecodable
        );
        let full_zero = hex::decode(format!("4e487b71{}", "00".repeat(32))).unwrap_or_default();
        assert_eq!(
            RevertClass::classify(&full_zero),
            RevertClass::Panic(U256::ZERO)
        );
    }

    #[test]
    fn never_panics_on_malformed_input() {
        // A taxonomy must classify EVERY revert, even malformed ones.
        // Fuzz-ish: every prefix of a panic + a corrupted error-string must
        // yield *some* label, never panic.
        let mut rng_state = 0x1234_5678u64;
        for _ in 0..2048 {
            // poor man's LCG — no rand dep needed for a smoke property.
            rng_state = rng_state
                .wrapping_mul(6_364_136_223_846_793_005)
                .wrapping_add(1);
            let len = (rng_state % 80) as usize;
            let bytes: Vec<u8> = (0..len)
                .map(|i| ((rng_state >> (i % 8)) & 0xff) as u8)
                .collect();
            let label = classify_revert(&bytes);
            assert!(
                !label.is_empty(),
                "every malformed payload still classifies to a non-empty label"
            );
        }
        // Explicit malformed cases pin the taxonomy arms, not just no-panic.
        assert_eq!(classify_revert(&[]), "empty");
        assert_eq!(
            classify_revert(&[0x4e, 0x48, 0x7b, 0x71]),
            "Panic(undecodable)"
        );
        assert_eq!(
            classify_revert(&[0x08, 0xc3, 0x79, 0xa0]),
            "Error(string:undecodable)"
        );
    }
}
