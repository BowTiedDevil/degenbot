"""Probes for scripts/hex_strip_decode_gate.py (the strip-then-decode family)."""

from __future__ import annotations

from pathlib import Path

from tests.repo_script import load_script

ROOT = Path(__file__).resolve().parents[1]
SCRIPT = ROOT / "scripts" / "hex_strip_decode_gate.py"


def _gate():
    return load_script("hex_strip_decode_gate", SCRIPT)


def _shapes(source):
    gate = _gate()
    return [
        v.shape for v in gate.scan_lines("planted.rs", gate.blank_comments(source).splitlines())
    ]


def test_the_committed_tree_is_clean():
    violations, stale = _gate().scan()
    assert violations == [], [violation.render() for violation in violations]
    assert stale == [], [allowance.path for allowance in stale]


def test_a_planted_strip_then_decode_fails():
    source = """fn body(t: &str) -> Vec<u8> {
    let b = t.strip_prefix("0x").unwrap_or(t);
    alloy::hex::decode(b).unwrap()
}
"""
    assert _shapes(source) == ["strip-once-then-tolerant-decode (b)"]


def test_a_receiver_first_strip_then_decode_fails():
    source = """fn body(f: &Fixture) -> Vec<u8> {
    alloy::hex::decode(
        f.hex
            .strip_prefix("0x")
            .unwrap_or(&f.hex),
    )
}
"""
    assert _shapes(source) == ["strip-once-then-tolerant-decode"]


def test_a_trim_start_matches_strip_fails():
    source = 'let n = u64::from_str_radix(t.trim_start_matches("0x"), 16);'
    assert _shapes(source) == ["strip-every-repeat"]


def test_a_strip_then_radix_parse_is_not_the_family():
    source = 'let n = u64::from_str_radix(t.strip_prefix("0x").unwrap_or(t), 16).ok()?;'
    assert _shapes(source) == []


def test_a_comment_mentioning_the_pattern_does_not_trip():
    source = '/// The old strip_prefix("0x") plus hex::decode accepted two prefixes.\nfn ok() {}'
    assert _shapes(source) == []


def test_a_stale_allowance_fails():
    gate = _gate()
    allowance = gate.Allowance("nowhere.rs", "needle", "reason")
    violations, stale = gate.scan(("rust/crates/foundation/degenbot-core/src",), [allowance])
    assert violations == []
    assert stale == [allowance]
