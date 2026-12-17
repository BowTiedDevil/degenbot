#!/usr/bin/env python3
"""Live pattern gate: the strip-then-tolerant-decode hex family.

Boundary 21 routed every hand-rolled hex read onto the strict readers in
`degenbot_core::hex_utils`. This gate keeps the family from regrowing: it scans
the live `rust/crates` sources for the TWO shapes that re-open it, because both
spend the family's one prefix rule and hand the residue to a decoder that strips
a prefix of its own.

Shape A -- strip ALL repeats. `text.trim_start_matches("0x")` removes every
leading `0x`, so the malformed `0x0xdead` arrives at the parser as `dead`: the
value the text never carried.

Shape B -- strip once, then a tolerant decode. `text.strip_prefix("0x")`
followed by `alloy::hex::decode` / `hex::decode` / `B256::from_str` /
`U256::from_str` / `.parse::<B256>()` and their kin accepts two prefixes for the
same reason: the decoder strips one of its own. The sanctioned shape is the
family's own `degenbot_core::hex_utils::strip_hex_prefix` (or one of the family's
readers), which refuses the second prefix instead of trimming it into validity.

A strip followed by a RADIX parse (`from_str_radix`, including ruint's
`U256::from_str_radix`) is not this family: the radix loop refuses `x`, so a
second prefix refuses without a helper. Nor is a strip whose result only builds a
string key or answers a length/emptiness test: nothing decodes.

Exceptions are DATA, not silent allowances: `load_allowances` reads the companion
inventory, and a row that no longer matches a violation fails the run, so the
list cannot rot into a blanket waiver.

    python3 scripts/hex_strip_decode_gate.py            # exit 1 on a violation
    python3 scripts/hex_strip_decode_gate.py --verbose  # list every scanned file
"""

from __future__ import annotations

import argparse
import re
import sys
from dataclasses import dataclass
from pathlib import Path

ROOT = Path(__file__).resolve().parents[1]
# The census population: the crate tree boundary 21 swept. `rust/tools` is a
# separate population of recorders and probes, and is not this gate's subject.
SCAN_ROOTS = ("rust/crates",)
SUFFIXES = (".rs",)
ALLOWANCES_PATH = "scripts/hex-strip-decode-exceptions.txt"

# Build output, caches, and vendored trees never carry gate evidence.
SKIP_DIRS = frozenset({".git", "__pycache__", "node_modules", "target"})

# Shape A: the literal that strips every repeat.
_TRIM_ALL = re.compile(r"""trim_start_matches\(\s*["']0[xX]["']""")

# Shape B's first half: a hand-rolled single-prefix strip.
_STRIP_ONE = re.compile(r"""strip_prefix\(\s*["']0[xX]["']""")

# Shape B's second half: a decoder that strips a prefix of its own, or a family
# reader that owns a prefix rule. `from_str_radix` is deliberately ABSENT -- the
# radix loop refuses `x`, so it is the strict shape. `decode_hex`,
# `parse_hex_body` and `parse_hex_digits` are absent for the same reason.
_TOLERANT_DECODERS = (
    "hex::decode",
    "B256::from_str",
    "Address::from_str",
    "U256::from_str(",
    "I256::from_str(",
    "parse_checksummed",
    ".parse::<B256>",
    ".parse::<Address>",
    ".parse::<U256>",
    "parse_hex_quantity",
    "parse_hex_or_decimal",
    "parse_prefixed_quantity",
)

_FN_HEADER = re.compile(r"^\s*(?:pub(?:\([^)]*\))?\s+)?(?:async\s+)?fn\s")
_LET_BINDING = re.compile(r"\blet\s+(?:mut\s+)?([A-Za-z_][A-Za-z0-9_]*)")
# How far past the strip a bound body is followed: a bound body is used within a
# few statements of its binding, and a wider window only drags unrelated reads in.
_FLOW_WINDOW = 60
# How far ABOVE the strip its `let` may sit: a chained receiver spreads the
# binding over a handful of continuation lines.
_BINDING_LOOKUP = 8


@dataclass(frozen=True)
class Violation:
    """One strip-then-tolerant-decode shape, as the file spells it.

    `needle` is the strip's own line; `detail` is the line that hands the
    stripped body to the decoder when they are different lines, so a rendering
    names both ends of the flow a reviewer has to read.
    """

    path: str
    line: int
    shape: str
    needle: str
    detail: str = ""

    def render(self) -> str:
        flow = f" -> {self.detail}" if self.detail else ""
        return f"{self.path}:{self.line}: {self.shape}: {self.needle}{flow}"


@dataclass(frozen=True)
class Allowance:
    """A named allowance: the file, the spelled needle, and why it is safe."""

    path: str
    needle: str
    reason: str

    def matches(self, violation: Violation) -> bool:
        """A row excuses one violation of one file, quoted from either end."""
        if violation.path != self.path:
            return False
        return self.needle in violation.needle or (
            bool(violation.detail) and self.needle in violation.detail
        )


def blank_comments(text: str) -> str:
    """Replace Rust comments with spaces, preserving line and column numbers.

    A comment that MENTIONS the pattern is prose, not code: the family's own doc
    comments explain `trim_start_matches("0x")` at length, and a scanner that read
    them as code would fail on its own documentation. String and char literals are
    preserved (the pattern lives inside one), so the lexer tracks them to know
    when `//` opens a comment.
    """
    out: list[str] = []
    index = 0
    length = len(text)
    while index < length:
        char = text[index]
        if char == "/" and text.startswith("//", index):
            while index < length and text[index] != "\n":
                out.append(" ")
                index += 1
            continue
        if char == "/" and text.startswith("/*", index):
            depth = 0
            while index < length:
                if text.startswith("/*", index):
                    depth += 1
                    out.extend([" ", " "])
                    index += 2
                    continue
                if text.startswith("*/", index):
                    depth -= 1
                    out.extend([" ", " "])
                    index += 2
                    if depth == 0:
                        break
                    continue
                out.append("\n" if text[index] == "\n" else " ")
                index += 1
            continue
        if char == '"':
            index = _consume_quoted(text, index, out, '"')
            continue
        if char == "'" and _is_char_literal(text, index):
            index = _consume_quoted(text, index, out, "'")
            continue
        out.append(char)
        index += 1
    return "".join(out)


def _is_char_literal(text: str, index: int) -> bool:
    """Is the `'` at `index` a char literal rather than a lifetime?"""
    if index + 1 >= len(text):
        return False
    if text[index + 1] == "\\":
        return True
    return index + 2 < len(text) and text[index + 2] == "'"


def _consume_quoted(text: str, index: int, out: list[str], quote: str) -> int:
    """Copy one quoted run verbatim and return the index after it."""
    length = len(text)
    out.append(text[index])
    index += 1
    while index < length:
        char = text[index]
        out.append(char)
        if char == "\\" and index + 1 < length:
            out.append(text[index + 1])
            index += 2
            continue
        index += 1
        if char == quote:
            break
    return index


def iter_sources(roots: tuple[str, ...] = SCAN_ROOTS) -> list[tuple[str, list[str]]]:
    """Every scanned file as `(repo-relative path, comment-blanked lines)`."""
    sources: list[tuple[str, list[str]]] = []
    for root in roots:
        base = ROOT / root
        for path in sorted(base.rglob("*")):
            if not path.is_file() or path.suffix not in SUFFIXES:
                continue
            relative = path.relative_to(ROOT)
            if SKIP_DIRS.intersection(relative.parts[:-1]):
                continue
            text = path.read_text(encoding="utf-8", errors="replace")
            # Only a file mentioning one of the two strip spellings can carry a
            # violation; skipping the character-level comment blanker for the
            # rest keeps the whole-tree gate fast without changing its answers.
            if "strip_prefix" in text or "trim_start_matches" in text:
                lines = blank_comments(text).splitlines()
            else:
                lines = []
            sources.append((relative.as_posix(), lines))
    return sources


def _tolerant_on(line: str) -> bool:
    return any(token in line for token in _TOLERANT_DECODERS)


def _statement_end(lines: list[str], start: int) -> int:
    """The last line of the statement that begins on or before `start`."""
    limit = min(len(lines), start + _BINDING_LOOKUP + 2)
    for index in range(start, limit):
        if ";" in lines[index]:
            return index
    return min(len(lines) - 1, start + 1)


def _statement_start(lines: list[str], index: int) -> int:
    """The first line of the statement the strip sits in.

    A decoder may WRAP the strip (`decode(\n  fixture.strip_prefix("0x")...)`),
    so the window has to reach back to the statement's own opening line. The
    walk stops at a line that ends a previous statement, and at a blank line,
    which is what a comment separates the statement from.
    """
    low = max(0, index - _BINDING_LOOKUP - 2)
    start = index
    while start > low:
        previous = lines[start - 1]
        if ";" in previous or previous.strip().endswith(("{", "}")):
            break
        if not previous.strip():
            start -= 1
            continue
        start -= 1
    return start


def _binding(lines: list[str], start: int) -> str | None:
    """The name a `let` binds the strip's result to, when one does."""
    low = max(0, start - _BINDING_LOOKUP)
    for index in range(start, low - 1, -1):
        match = _LET_BINDING.search(lines[index])
        if match is not None:
            return match.group(1)
        if index != start and ";" in lines[index]:
            return None
    return None


def _flows_into_decoder(lines: list[str], binding: str, after: int) -> str | None:
    """The line that hands the stripped body to a tolerant decoder, if any."""
    for index in range(after, min(len(lines), after + _FLOW_WINDOW)):
        line = lines[index]
        if _FN_HEADER.match(line):
            return None
        if re.search(rf"\blet\s+(?:mut\s+)?{re.escape(binding)}\b", line):
            return None
        if re.search(rf"\b{re.escape(binding)}\b", line) and _tolerant_on(line):
            return line.strip()
    return None


def scan_lines(path: str, lines: list[str]) -> list[Violation]:
    """Every family shape this file spells."""
    violations: list[Violation] = []
    for index, line in enumerate(lines):
        if _TRIM_ALL.search(line):
            violations.append(
                Violation(
                    path=path,
                    line=index + 1,
                    shape="strip-every-repeat",
                    needle=line.strip(),
                )
            )
            continue
        strip = _STRIP_ONE.search(line)
        if strip is None:
            continue
        end = _statement_end(lines, index)
        # The same statement: `decode(x.strip_prefix("0x").unwrap_or(x))`, and
        # the receiver-first spelling `decode(\n  x.strip_prefix("0x")...)` too —
        # the decoder may sit on a line above the strip it wraps.
        statement = "\n".join(lines[_statement_start(lines, index) : end + 1])
        if _tolerant_on(statement):
            violations.append(
                Violation(
                    path=path,
                    line=index + 1,
                    shape="strip-once-then-tolerant-decode",
                    needle=line.strip(),
                )
            )
            continue
        # The bound body: `let body = x.strip_prefix(..); ... decode(body)`.
        binding = _binding(lines, index)
        if binding is None:
            continue
        used = _flows_into_decoder(lines, binding, end + 1)
        if used is not None:
            violations.append(
                Violation(
                    path=path,
                    line=index + 1,
                    shape=f"strip-once-then-tolerant-decode ({binding})",
                    needle=line.strip(),
                    detail=used,
                )
            )
    return violations


def load_allowances(path: Path = ROOT / ALLOWANCES_PATH) -> list[Allowance]:
    """The named allowances: `path<TAB>needle<TAB>reason` rows."""
    if not path.is_file():
        return []
    allowances: list[Allowance] = []
    for number, raw in enumerate(path.read_text(encoding="utf-8").splitlines(), start=1):
        if not raw.strip() or raw.lstrip().startswith("#"):
            continue
        fields = raw.split("\t")
        if len(fields) != 3:
            message = f"{ALLOWANCES_PATH}:{number}: expected path<TAB>needle<TAB>reason"
            raise SystemExit(message)
        allowances.append(Allowance(fields[0], fields[1], fields[2].strip()))
    return allowances


def scan(
    roots: tuple[str, ...] = SCAN_ROOTS, allowances: list[Allowance] | None = None
) -> tuple[list[Violation], list[Allowance]]:
    """Every unexcepted violation, plus the allowance rows that matched none."""
    permitted = load_allowances() if allowances is None else allowances
    violations: list[Violation] = []
    matched: set[int] = set()
    for path, lines in iter_sources(roots):
        for violation in scan_lines(path, lines):
            hit = next(
                (
                    position
                    for position, allowance in enumerate(permitted)
                    if allowance.matches(violation)
                ),
                None,
            )
            if hit is None:
                violations.append(violation)
            else:
                matched.add(hit)
    stale = [allowance for position, allowance in enumerate(permitted) if position not in matched]
    return violations, stale


def main(argv: list[str] | None = None) -> int:
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("--verbose", action="store_true", help="list every scanned file")
    arguments = parser.parse_args(argv)
    if arguments.verbose:
        for path, _lines in iter_sources():
            print(path)
    violations, stale = scan()
    for violation in violations:
        print(violation.render())
    for allowance in stale:
        print(
            f"{ALLOWANCES_PATH}: stale allowance {allowance.path}: {allowance.needle} "
            "-- no violation matches it any more"
        )
    if violations or stale:
        print(
            f"hex strip-then-decode gate: {len(violations)} violation(s), "
            f"{len(stale)} stale allowance(s)."
        )
        print(
            "  fix: read hex through degenbot_core::hex_utils (strip_hex_prefix / "
            "decode_hex / parse_hex_body / parse_hex_digits / parse_hex_quantity) "
            "rather than a hand-rolled strip in front of a tolerant decoder; a "
            f"reader that must spell the shape belongs in {ALLOWANCES_PATH} with "
            "its reason, and a row no violation matches is deleted."
        )
        return 1
    print("hex strip-then-decode gate: clean")
    return 0


if __name__ == "__main__":
    sys.exit(main())
