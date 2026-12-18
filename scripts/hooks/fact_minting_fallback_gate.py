#!/usr/bin/env python3
"""Live boundary gate: the fact-minting fabricated default (docs/gates.md 10).

`unwrap_or` / `unwrap_or_else` / `unwrap_or_default` is a fine combinator nearly
everywhere: a counter's first block, a config value's documented default, a lazy
constructor, a display placeholder. The defect this gate exists for is narrower
than the combinator -- a FALLIBLE READ whose absence becomes a PLAUSIBLE DOMAIN
VALUE at a fact-minting boundary: a chain id that becomes 0, a block timestamp
that becomes `Some(0)`, token decimals that become 18, a liquidity clock that
becomes 0. The invented value is indistinguishable from a measurement to every
later reader, so a failed read prices a pool, an epoch or a swap against a number
no node ever answered.

A blanket ban would have to churn the ~1,200 honest sites the tree carries and
would only launder the defect into `map_or`. So the population is the BOUNDARY,
not the combinator:

  * ZONE -- `scripts/hooks/fact-minting-zone.txt`, a data file reviewed like
    code, names the modules that register facts, mint pool keys, or price
    inputs. One row per entry carries the defect-history reason it is in the
    zone. Every `.rs` under a `tree` row, and every `file` row, is scanned; a
    module outside the zone is unrestricted, so the honest sites everywhere else
    stay untouched.
  * MARKER -- inside the zone a fallback needs one line of reason:

        // fact-fallback: a fetched word carries the bitmap it was fetched by
        let bitmap = fetched.bitmap.unwrap_or(U256::ZERO);

The marker annotates the nearest fallback BELOW it in the same non-blank block (a
trailing comment annotates its own line, and a blank line or a completed
statement ends its reach). The annotation is therefore per SITE: a second
fallback in the same statement needs its own marker, and a marker that annotates
nothing fails the run. An annotation cannot rot into a blanket waiver, and it
cannot be added "just in case".

Why a scanner and not `clippy.toml` disallowed-methods: `disallowed_methods` is a
restriction lint, allow-by-default, so a zone module could turn it on with a
`#![deny]`. What it cannot do is make the allowance SAY WHY at the site, nor fail
a waiver-shaped `#[allow]` that carries no reason -- which is the whole review
value here. The compiled lint contract (`just lint-rust-check`) stays the
boundary for everything else; this gate owns the zone list and the reason.

The scan is comment-and-literal aware: comment bodies are replaced by spaces
before a fallback is looked for, and the marker is read out of the comment, so
the defect's own prose -- these doc comments name `unwrap_or(0)` at length -- is
not a finding. String and char literal bodies are blanked for the same reason, so
a message about a fallback is not a fallback.

    scripts/hooks/fact_minting_fallback_gate.py             # exit 1 on a finding
    scripts/hooks/fact_minting_fallback_gate.py --verbose   # list every scanned file
    scripts/hooks/fact_minting_fallback_gate.py --root TREE --zone ZONE  # fixtures

# live-invariant gate (ADR-087 D2): watches the live fallback sites of the fact-minting zone against their reasons; not tripwire precedent.
"""

from __future__ import annotations

import argparse
import re
import sys
from dataclasses import dataclass
from pathlib import Path

ROOT = Path(__file__).resolve().parents[2]
ZONE_PATH = "scripts/hooks/fact-minting-zone.txt"
MARKER = "fact-fallback:"
# A reason is one line; a marker followed by a token like "ok" is not a reason.
MARKER_MIN_REASON = 24
JUSTIFICATION_MIN = 24
SKIP_DIRS = frozenset({".git", "__pycache__", "node_modules", "target"})
SUFFIXES = (".rs",)
ZONE_SCOPES = frozenset({"file", "tree"})

# The three fallback combinators, and deliberately NOT `unwrap_or_insert*`: a
# mutating insert is not a value invented from absence. One match per occurrence.
FALLBACK = re.compile(r"\bunwrap_or(?:_else|_default)?\s*\(")


@dataclass(frozen=True)
class ZoneEntry:
    """One declared population: a file, or every source file under a directory."""

    path: str
    recursive: bool
    justification: str


@dataclass(frozen=True)
class Marker:
    """One `// fact-fallback:` annotation, as the comment spells it."""

    line: int
    reason: str
    raw: str


@dataclass(frozen=True)
class Site:
    """One fallback occurrence, by zero-based line."""

    line: int
    token: str


@dataclass(frozen=True)
class Violation:
    """One finding: a naked fallback, or a marker that does not earn its keep."""

    path: str
    line: int
    shape: str
    detail: str

    def render(self) -> str:
        return f"{self.path}:{self.line}: {self.shape}: {self.detail}"


def _is_char_literal(text: str, index: int) -> bool:
    """Is the quote at `index` a char literal rather than a lifetime?"""
    if text[index + 1 : index + 2] == "\\":
        return True
    return index + 2 < len(text) and text[index + 2] == "'"


def _consume_quoted(text: str, index: int, out: list[str], quote: str) -> int:
    """Blank one quoted run and return the index after the closing quote."""
    out[index] = " "
    index += 1
    while index < len(text):
        char = text[index]
        out[index] = "\n" if char == "\n" else " "
        if char == "\\" and index + 1 < len(text):
            # A line-continuation escape keeps its newline: the finding's line
            # number is the reviewer's only address for the site.
            out[index + 1] = "\n" if text[index + 1] == "\n" else " "
            index += 2
            continue
        index += 1
        if char == quote:
            break
    return index


def lex(text: str) -> tuple[list[str], list[Marker]]:
    """Split Rust text into comment-and-literal-blanked lines and its markers.

    Column and line numbers never move, so a line index is a finding. A marker is
    read only out of a `//` comment: the two spellings that read as an annotation
    next to the line they excuse are the trailing comment and the comment band
    directly above.
    """
    out = list(text)
    markers: list[Marker] = []
    index = 0
    length = len(text)
    while index < length:
        char = text[index]
        if text.startswith("//", index):
            end = text.find("\n", index)
            end = length if end == -1 else end
            body = text[index + 2 : end]
            at = body.find(MARKER)
            if at != -1:
                markers.append(
                    Marker(
                        line=text.count("\n", 0, index),
                        reason=body[at + len(MARKER) :].strip(),
                        raw=body.strip(),
                    )
                )
            for position in range(index, end):
                out[position] = " "
            index = end
            continue
        if text.startswith("/*", index):
            depth = 0
            while index < length:
                if text.startswith("/*", index):
                    depth += 1
                    out[index] = out[index + 1] = " "
                    index += 2
                    continue
                if text.startswith("*/", index):
                    depth -= 1
                    out[index] = out[index + 1] = " "
                    index += 2
                    if depth == 0:
                        break
                    continue
                out[index] = "\n" if text[index] == "\n" else " "
                index += 1
            continue
        if char == '"':
            index = _consume_quoted(text, index, out, '"')
            continue
        if char == "'" and _is_char_literal(text, index):
            index = _consume_quoted(text, index, out, "'")
            continue
        index += 1
    return "".join(out).split("\n"), markers


def reaches(marker_line: int, site_line: int, code_lines: list[str], raw_lines: list[str]) -> bool:
    """Does the marker on `marker_line` reach the fallback on `site_line`?

    A blank line ends the block, and a completed statement (`;`) ends the
    expression, so a marker annotates the statement it sits on and nothing past
    it. The test reads blanked code: a semicolon inside a comment or a literal is
    not a boundary. A semicolon inside a macro body between a marker and its site
    would end the reach early; the repair is the marker on the site's own line.
    """
    for line in range(marker_line + 1, site_line):
        if not raw_lines[line].strip():
            return False
        if ";" in code_lines[line]:
            return False
    return True


def scan_lines(path: str, text: str) -> list[Violation]:
    """Every finding this source spells, by line."""
    code_lines, markers = lex(text)
    raw_lines = text.split("\n")
    sites = [
        Site(line=index, token=match.group(0))
        for index, line in enumerate(code_lines)
        for match in FALLBACK.finditer(line)
    ]
    violations: list[Violation] = []
    claimed: set[int] = set()
    for marker in markers:
        if len(marker.reason) < MARKER_MIN_REASON:
            violations.append(
                Violation(path, marker.line + 1, "marker without a reason", marker.raw)
            )
            continue
        target = next(
            (
                position
                for position, site in enumerate(sites)
                if position not in claimed and site.line >= marker.line
            ),
            None,
        )
        if target is None or not reaches(marker.line, sites[target].line, code_lines, raw_lines):
            violations.append(
                Violation(
                    path,
                    marker.line + 1,
                    "stale marker",
                    f"{marker.raw} -- no fallback below it in this block",
                )
            )
            continue
        claimed.add(target)
    for position, site in enumerate(sites):
        if position not in claimed:
            violations.append(
                Violation(
                    path,
                    site.line + 1,
                    "unannotated fallback",
                    f"{site.token} with no `// {MARKER} <reason>` above it",
                )
            )
    return sorted(violations, key=lambda violation: violation.line)


def load_zone(path: Path) -> list[ZoneEntry]:
    """The declared zone: `path<TAB>scope<TAB>justification` rows."""
    zone: list[ZoneEntry] = []
    for number, raw in enumerate(path.read_text(encoding="utf-8").splitlines(), start=1):
        if not raw.strip() or raw.lstrip().startswith("#"):
            continue
        fields = raw.split("\t")
        if len(fields) != 3:
            raise SystemExit(
                f"{path}:{number}: expected path, scope and justification as three TAB-separated "
                f"fields, got {len(fields)}"
            )
        relative, scope, justification = (field.strip() for field in fields)
        if scope not in ZONE_SCOPES:
            raise SystemExit(
                f"{path}:{number}: scope {scope!r} is not one of {sorted(ZONE_SCOPES)}"
            )
        if len(justification) < JUSTIFICATION_MIN:
            raise SystemExit(
                f"{path}:{number}: {relative} carries no justification -- a zone entry names why "
                "the defect history puts the module at the fact-minting boundary"
            )
        zone.append(ZoneEntry(relative, scope == "tree", justification))
    if not zone:
        raise SystemExit(
            f"{path}: declares no zone entry -- refusing to certify an empty population"
        )
    return zone


def iter_zone_files(root: Path, zone: list[ZoneEntry]) -> list[tuple[str, str]]:
    """Every scanned file as `(repo-relative path, text)`, in zone order."""
    sources: list[tuple[str, str]] = []
    for entry in zone:
        base = root / entry.path
        if not base.exists():
            raise SystemExit(f"{ZONE_PATH}: zone entry {entry.path!r} does not exist under {root}")
        paths = (
            sorted(path for path in base.rglob("*") if path.is_file() and path.suffix in SUFFIXES)
            if entry.recursive
            else [base]
        )
        entry_sources = 0
        for path in paths:
            relative = path.relative_to(root)
            if SKIP_DIRS.intersection(relative.parts[:-1]):
                continue
            sources.append((
                relative.as_posix(),
                path.read_text(encoding="utf-8", errors="replace"),
            ))
            entry_sources += 1
        if entry_sources == 0:
            raise SystemExit(
                f"{ZONE_PATH}: zone entry {entry.path!r} names no source file under {root} -- a "
                "renamed or moved module must not certify an empty slice of the zone"
            )
    if not sources:
        message = "the zone enumerates no source file -- refusing to certify an empty population"
        raise SystemExit(message)
    return sources


def scan(
    root: Path = ROOT, zone_path: Path | None = None
) -> tuple[list[Violation], list[tuple[str, str]], list[ZoneEntry]]:
    """Every finding in the zone, plus the scanned sources and the zone it read."""
    zone = load_zone(zone_path if zone_path is not None else root / ZONE_PATH)
    sources = iter_zone_files(root, zone)
    violations: list[Violation] = []
    for path, text in sources:
        violations.extend(scan_lines(path, text))
    return sorted(violations, key=lambda violation: (violation.path, violation.line)), sources, zone


def main(argv: list[str] | None = None) -> int:
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("--root", type=Path, default=ROOT, help="the tree the zone is relative to")
    parser.add_argument(
        "--zone", type=Path, default=None, help=f"the zone file (default {ZONE_PATH} under --root)"
    )
    parser.add_argument("--verbose", action="store_true", help="list every scanned file")
    arguments = parser.parse_args(argv)
    violations, sources, zone = scan(arguments.root, arguments.zone)
    if arguments.verbose:
        for path, _text in sources:
            print(path)
        for entry in zone:
            print(f"zone: {entry.path} -- {entry.justification}")
    if violations:
        # The findings and their repair ride the failing stream; the verdict rides
        # stdout, so a caller can read one without the other.
        for violation in violations:
            print(violation.render(), file=sys.stderr)
        print(
            f"fact-minting fallback gate: {len(violations)} finding(s) across "
            f"{len(sources)} file(s) in the zone.",
            file=sys.stderr,
        )
        print(
            "  A fallback in a fact-minting module invents a domain value from a failed read. "
            "Return the absence to the caller and let the registry door refuse, or -- when the "
            f"default is honest -- carry one `// {MARKER} <why this is not a measurement>` line at "
            f"the site, and name the module in {ZONE_PATH} if the boundary belongs there.",
            file=sys.stderr,
        )
        return 1
    print(f"fact-minting fallback gate: clean ({len(sources)} file(s) in the zone)")
    return 0


if __name__ == "__main__":
    sys.exit(main())
