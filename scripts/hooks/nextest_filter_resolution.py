#!/usr/bin/env python3
"""Resolve every `test(...)` selector in the nextest profile against real tests.

A per-test override in $nextest.toml exists to grant ONE test a budget the
default bound would fail. When that test is renamed and the selector is not, the
override silently targets nothing and the test it was written for is killed by
the default bound again -- a dead selector reports as a flaky test, in every
lane, on a shared gate. This gate names the dead selector instead.

Scope, stated: `test(<name>)` selectors resolve against an exact `fn <name>`
definition anywhere under the workspace's Rust sources.

Resolution is SOURCE-TEXT, not a build, and that is deliberate in both
directions: a test behind a `cfg` the default feature set omits still counts as
resolving (the nextest recipes enable extra features per package, so a
build-scoped scan would call those filters dead and be wrong), and no filter is
ever reported dead merely because no lane happened to compile its test. The
price is stated rather than hidden: a `fn` that exists under no enabled lane
resolves here and is the ONE thing this gate cannot see.

`binary(...)` and expression fragments nextest also accepts are not judged here --
a selector this gate cannot resolve is reported as unjudged, never as passing.

The second tooth (`--judge-budgets`) reads the override's budget as what it is: an
override that is no more generous than the profile default grants nothing even
when its filter resolves, which is the same silent degradation by a different
route. It is report-only unless `--strict-budgets` is also passed, because a
tighter budget can be a deliberate choice and the owning lane, not this gate,
decides.
"""

from __future__ import annotations

import argparse
import re
import sys
from pathlib import Path

TEST_SELECTOR = re.compile(r"test\(\s*([A-Za-z_][A-Za-z0-9_]*)\s*\)")
FILTER_LINE = re.compile(r"^\s*filter\s*=\s*['\"](.+?)['\"]\s*$", re.MULTILINE)
UNJUDGED_SELECTOR = re.compile(r"(binary|package|kind|test\(/|deps\()")


SLOW_TIMEOUT = re.compile(
    r"slow-timeout\s*=\s*\{\s*period\s*=\s*\"([0-9.]+)(ms|s)\"\s*,\s*"
    r"terminate-after\s*=\s*([0-9]+)\s*\}"
)
TABLE_HEADER = re.compile(r"^\s*\[\[?profile\.[A-Za-z0-9_-]+(?:\.overrides)?\]?\]?\s*$")


def _millis(amount: str, unit: str) -> int:
    return int(float(amount) * (1000 if unit == "s" else 1))


def budgets(config: Path) -> tuple[int | None, list[tuple[int, int]]]:
    """The profile default budget, and one (line, budget) per override."""
    default: int | None = None
    overrides: list[tuple[int, int]] = []
    in_overrides = False
    text = config.read_text(encoding="utf-8")
    for number, line in enumerate(text.splitlines(), start=1):
        stripped = line.strip()
        if stripped.startswith("[["):
            in_overrides = "overrides" in stripped
            continue
        if stripped.startswith("[") and not stripped.startswith("[["):
            in_overrides = False
            continue
        found = SLOW_TIMEOUT.search(line)
        if found:
            total = _millis(found.group(1), found.group(2)) * int(found.group(3))
            if in_overrides:
                overrides.append((number, total))
            elif default is None:
                default = total
    return default, overrides


def selectors(config: Path) -> list[tuple[int, str]]:
    found: list[tuple[int, str]] = []
    for match in FILTER_LINE.finditer(config.read_text(encoding="utf-8")):
        expression = match.group(1)
        line_of = config.read_text(encoding="utf-8")[: match.start()].count("\n") + 1
        for name in TEST_SELECTOR.findall(expression):
            found.append((line_of, name))
    return found


def defined_tests(src_root: Path) -> set[str]:
    names: set[str] = set()
    definition = re.compile(
        r"^\s*(?:pub(?:\([^)]*\))?\s+)?(?:async\s+)?fn\s+([A-Za-z_][A-Za-z0-9_]*)"
    )
    for path in src_root.rglob("*.rs"):
        if "target" in path.parts:
            continue
        for line in path.read_text(encoding="utf-8", errors="ignore").splitlines():
            found = definition.match(line)
            if found:
                names.add(found.group(1))
    return names


def main() -> int:
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("--config", default="rust/.config/nextest.toml")
    parser.add_argument("--src-root", default="rust/crates")
    parser.add_argument(
        "--quiet-on-success",
        action="store_true",
        help="print nothing when every selector resolves",
    )
    parser.add_argument(
        "--judge-budgets",
        action="store_true",
        help="also report overrides no more generous than the profile default",
    )
    parser.add_argument(
        "--strict-budgets",
        action="store_true",
        help="make a suspicious override budget fail the gate (implies --judge-budgets)",
    )
    arguments = parser.parse_args()

    config = Path(arguments.config)
    if not config.is_file():
        print(f"nextest-filter-resolution: {config} does not exist", file=sys.stderr)
        return 1

    found = selectors(config)
    if not found:
        print(
            f"nextest-filter-resolution: {config} carries no test() selector; nothing judged",
            file=sys.stderr,
        )
        return 0

    defined = defined_tests(Path(arguments.src_root))
    dead = [(line, name) for line, name in found if name not in defined]
    unjudged = sorted({
        match.group(0) for match in UNJUDGED_SELECTOR.finditer(config.read_text(encoding="utf-8"))
    })

    if dead:
        for line, name in dead:
            print(
                f"DEAD SELECTOR: {config}:{line} filters on test({name}), "
                "which no committed test defines",
                file=sys.stderr,
            )
        print(
            f"nextest-filter-resolution: {len(dead)} selector(s) resolve to nothing",
            file=sys.stderr,
        )
        return 1

    if not arguments.quiet_on_success:
        judged = ", ".join(name for _, name in found)
        print(f"nextest-filter-resolution: {len(found)} selector(s) resolve ({judged})")
        if unjudged:
            print(f"  unjudged selector fragments: {', '.join(unjudged)}")

    if arguments.judge_budgets or arguments.strict_budgets:
        default, overrides = budgets(config)
        suspicious = [
            (line, total) for line, total in overrides if default is not None and total <= default
        ]
        for line, total in suspicious:
            print(
                f"SUSPICIOUS BUDGET: {config}:{line} grants {total}ms, which is no "
                f"more generous than the {default}ms profile default",
                file=sys.stderr,
            )
        if suspicious and arguments.strict_budgets:
            return 1
        if not suspicious and not arguments.quiet_on_success:
            print(
                f"  budgets: {len(overrides)} override(s), each more generous than the "
                f"{default}ms default"
                if default is not None
                else f"  budgets: {len(overrides)} override(s), no profile default to compare"
            )
    return 0


if __name__ == "__main__":
    sys.exit(main())
