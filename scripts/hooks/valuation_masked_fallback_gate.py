#!/usr/bin/env python3
"""Live boundary gate: valuation-path masked defaults (docs/gates.md 11).

Valuation paths turn read answers into money: a Curve dy input snapshot, an
Aave position's collateral and debt values, a price-oracle answer, a drained
epoch's emitted timestamp. A fallible provider, price, clock, or identity read
whose absence becomes a plausible number is the masked-value defect this gate
watches.

The population is the named valuation paths in
`scripts/hooks/valuation-paths.txt`, a reviewed data file: one
`path<TAB>file|tree<TAB>reason` row per module or tree. Outside those paths an
`unwrap_or` site is unrestricted, which keeps the tree's many honest defaults
untouched. Inside them:

  * `unwrap_or` / `unwrap_or_else` / `unwrap_or_default` is forbidden. The
    absence must travel to the caller as a `Result`, an `Option` it honors, or
    a typed refusal instead of a default.
  * `saturating_add` / `saturating_sub` / `saturating_mul` and their siblings
    carry one reason line at the site:

        // valuation-saturating: a saturated expiry is beyond every u64 timestamp, so the cache is fresh
        timestamp <= updated.saturating_add(BASE_CACHE_EXPIRES)

The marker annotates the nearest saturating operation below it in the same
non-blank block (a trailing comment annotates its own line, and a blank line or
a completed statement ends its reach). A marker that annotates nothing, or whose
reason is a token, fails the run. The scan is comment-and-literal aware so the
prose explaining the defect never trips it.

    scripts/hooks/valuation_masked_fallback_gate.py             # exit 1 on a finding
    scripts/hooks/valuation_masked_fallback_gate.py --verbose   # list every scanned file
    scripts/hooks/valuation_masked_fallback_gate.py --root TREE --paths PATHS  # fixtures

# live-invariant gate (ADR-087 D2): watches the live valuation paths for
# masked-value defaults; not tripwire precedent.
"""

from __future__ import annotations

import argparse
import re
import sys
from dataclasses import dataclass
from pathlib import Path

ROOT = Path(__file__).resolve().parents[2]
PATHS_PATH = "scripts/hooks/valuation-paths.txt"
SATURATING_MARKER = "valuation-saturating:"
MARKER_MIN_REASON = 24
JUSTIFICATION_MIN = 24
SKIP_DIRS = frozenset({".git", "__pycache__", "node_modules", "target"})
SUFFIXES = (".rs",)
PATH_SCOPES = frozenset({"file", "tree"})

FALLBACK = re.compile(r"\bunwrap_or(?:_else|_default)?\s*\(")
SATURATING = re.compile(r"\bsaturating_(?:add|sub|mul|div|pow|rem)\s*\(")


@dataclass(frozen=True)
class PathEntry:
    """One declared valuation path: a source file, or a tree of source files."""

    path: str
    recursive: bool
    justification: str


@dataclass(frozen=True)
class Marker:
    """One `// valuation-saturating:` annotation, as the comment spells it."""

    line: int
    reason: str
    raw: str


@dataclass(frozen=True)
class Site:
    """One fallback or saturating occurrence, by zero-based line."""

    line: int
    token: str


@dataclass(frozen=True)
class Violation:
    """One finding: a masked fallback, an unreasoned saturating op, or a stale marker."""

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
            out[index + 1] = "\n" if text[index + 1] == "\n" else " "
            index += 2
            continue
        index += 1
        if char == quote:
            break
    return index


def lex(text: str) -> tuple[list[str], list[Marker]]:
    """Split Rust text into comment-and-literal-blanked lines and its markers.

    Column and line numbers never move, so a line index is a finding. A marker
    is read only out of a `//` comment: the trailing comment and the comment
    band directly above the site are the two spellings that annotate it.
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
            at = body.find(SATURATING_MARKER)
            if at != -1:
                markers.append(
                    Marker(
                        line=text.count("\n", 0, index),
                        reason=body[at + len(SATURATING_MARKER) :].strip(),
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
    """Does the marker on `marker_line` reach the saturating site on `site_line`?"""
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
    fallbacks = [
        Site(line=index, token=match.group(0))
        for index, line in enumerate(code_lines)
        for match in FALLBACK.finditer(line)
    ]
    saturating_sites = [
        Site(line=index, token=match.group(0))
        for index, line in enumerate(code_lines)
        for match in SATURATING.finditer(line)
    ]
    violations: list[Violation] = [
        Violation(
            path,
            site.line + 1,
            "masked fallback",
            f"{site.token} on a valuation path; propagate the absence or error "
            "instead of folding it to a default",
        )
        for site in fallbacks
    ]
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
                for position, site in enumerate(saturating_sites)
                if position not in claimed and site.line >= marker.line
            ),
            None,
        )
        if target is None or not reaches(
            marker.line, saturating_sites[target].line, code_lines, raw_lines
        ):
            violations.append(
                Violation(
                    path,
                    marker.line + 1,
                    "stale marker",
                    f"{marker.raw} -- no saturating operation below it in this block",
                )
            )
            continue
        claimed.add(target)
    for position, site in enumerate(saturating_sites):
        if position not in claimed:
            violations.append(
                Violation(
                    path,
                    site.line + 1,
                    "unannotated saturating operation",
                    f"{site.token} needs one `// {SATURATING_MARKER} <why saturation is intended>` "
                    "line at the site",
                )
            )
    return sorted(violations, key=lambda violation: violation.line)


def load_paths(path: Path) -> list[PathEntry]:
    """The declared valuation paths: `path<TAB>scope<TAB>justification` rows."""
    entries: list[PathEntry] = []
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
        if scope not in PATH_SCOPES:
            raise SystemExit(
                f"{path}:{number}: scope {scope!r} is not one of {sorted(PATH_SCOPES)}"
            )
        if len(justification) < JUSTIFICATION_MIN:
            raise SystemExit(
                f"{path}:{number}: {relative} carries no justification -- a row names why "
                "the module is a valuation path"
            )
        entries.append(PathEntry(relative, scope == "tree", justification))
    if not entries:
        raise SystemExit(
            f"{path}: declares no valuation path -- refusing to certify an empty population"
        )
    return entries


def iter_path_files(root: Path, entries: list[PathEntry]) -> list[tuple[str, str]]:
    """Every scanned file as `(repo-relative path, text)`, in path order."""
    sources: list[tuple[str, str]] = []
    for entry in entries:
        base = root / entry.path
        if not base.exists():
            raise SystemExit(f"{PATHS_PATH}: path entry {entry.path!r} does not exist under {root}")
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
            if path.suffix not in SUFFIXES:
                raise SystemExit(f"{PATHS_PATH}: path entry {entry.path!r} names a non-Rust file")
            sources.append((
                relative.as_posix(),
                path.read_text(encoding="utf-8", errors="replace"),
            ))
            entry_sources += 1
        if entry_sources == 0:
            raise SystemExit(
                f"{PATHS_PATH}: path entry {entry.path!r} names no source file under {root} -- a "
                "renamed or moved module must not certify an empty slice of the valuation paths"
            )
    if not sources:
        message = "the valuation paths enumerate no source file -- refusing to certify an empty population"
        raise SystemExit(message)
    return sources


def scan(
    root: Path = ROOT, paths_file: Path | None = None
) -> tuple[list[Violation], list[tuple[str, str]], list[PathEntry]]:
    """Every finding in the valuation paths, plus the scanned sources and paths."""
    entries = load_paths(paths_file if paths_file is not None else root / PATHS_PATH)
    sources = iter_path_files(root, entries)
    violations: list[Violation] = []
    for path, text in sources:
        violations.extend(scan_lines(path, text))
    return (
        sorted(violations, key=lambda violation: (violation.path, violation.line)),
        sources,
        entries,
    )


def main(argv: list[str] | None = None) -> int:
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument(
        "--root", type=Path, default=ROOT, help="the tree the paths are relative to"
    )
    parser.add_argument(
        "--paths",
        type=Path,
        default=None,
        help=f"the path list (default {PATHS_PATH} under --root)",
    )
    parser.add_argument("--verbose", action="store_true", help="list every scanned file")
    arguments = parser.parse_args(argv)
    violations, sources, entries = scan(arguments.root, arguments.paths)
    if arguments.verbose:
        for path, _text in sources:
            print(path)
        for entry in entries:
            print(f"valuation path: {entry.path} -- {entry.justification}")
    if violations:
        for violation in violations:
            print(violation.render(), file=sys.stderr)
        print(
            f"valuation masked-default gate: {len(violations)} finding(s) across "
            f"{len(sources)} file(s) in the valuation paths.",
            file=sys.stderr,
        )
        print(
            "  A fallback in a valuation path invents money value from an absent read. "
            "Propagate the absence or error to the caller (Result, honored Option, or typed "
            "refusal); a saturating operation that is exact carries one "
            f"`// {SATURATING_MARKER} <why>` line at the site.",
            file=sys.stderr,
        )
        return 1
    print(f"valuation masked-default gate: clean ({len(sources)} file(s) in the valuation paths)")
    return 0


if __name__ == "__main__":
    sys.exit(main())
