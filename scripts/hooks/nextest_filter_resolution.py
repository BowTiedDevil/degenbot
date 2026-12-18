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
import tomllib
from pathlib import Path
from typing import Any

TEST_SELECTOR = re.compile(r"test\(\s*([A-Za-z_][A-Za-z0-9_]*)\s*\)")
UNJUDGED_SELECTOR = re.compile(r"(binary|package|kind|test\(/|deps\()")


def _load(config: Path) -> dict[str, Any]:
    return tomllib.loads(config.read_text(encoding="utf-8"))


def _duration_millis(value: object, where: str) -> int:
    if not isinstance(value, str):
        msg = f"{where}: expected a duration string, got {value!r}"
        raise TypeError(msg)
    if value.endswith("ms"):
        return int(float(value[:-2]))
    if value.endswith("s"):
        return int(float(value[:-1]) * 1000)
    msg = f"{where}: unsupported duration {value!r}"
    raise ValueError(msg)


def _timeout_millis(table: object, where: str) -> int:
    if isinstance(table, str):
        return _duration_millis(table, where)
    if not isinstance(table, dict):
        msg = f"{where}: expected a slow-timeout table, got {table!r}"
        raise TypeError(msg)
    period = table.get("period")
    terminate = table.get("terminate-after", 1)
    if not isinstance(terminate, int) or terminate < 1:
        msg = f"{where}: invalid terminate-after {terminate!r}"
        raise ValueError(msg)
    return _duration_millis(period, f"{where}.period") * terminate


def budgets(config: Path) -> tuple[int | None, list[tuple[int, int]]]:
    """The profile default budget, and one (line, budget) per override."""
    data = _load(config)
    default: int | None = None
    overrides: list[tuple[int, int]] = []
    text = config.read_text(encoding="utf-8")
    timeout_lines = [
        number for number, line in enumerate(text.splitlines(), start=1) if "slow-timeout" in line
    ]
    timeout_cursor = 0
    profiles = data.get("profile", {})
    if not isinstance(profiles, dict):
        msg = f"{config}: [profile] must be a table"
        raise TypeError(msg)
    for profile_name, profile in profiles.items():
        if not isinstance(profile, dict):
            continue
        if "slow-timeout" in profile:
            total = _timeout_millis(profile["slow-timeout"], f"profile.{profile_name}.slow-timeout")
            if default is None:
                default = total
            if timeout_cursor < len(timeout_lines):
                timeout_cursor += 1
        overrides_list = profile.get("overrides", [])
        if not isinstance(overrides_list, list):
            msg = f"{config}: profile.{profile_name}.overrides must be an array"
            raise TypeError(msg)
        for index, override in enumerate(overrides_list):
            if not isinstance(override, dict):
                msg = f"{config}: profile.{profile_name}.overrides[{index}] must be a table"
                raise TypeError(msg)
            if "slow-timeout" not in override:
                continue
            total = _timeout_millis(
                override["slow-timeout"],
                f"profile.{profile_name}.overrides[{index}].slow-timeout",
            )
            line = timeout_lines[timeout_cursor] if timeout_cursor < len(timeout_lines) else 1
            timeout_cursor += 1
            overrides.append((line, total))
    return default, overrides


def selectors(config: Path) -> list[tuple[int, str]]:
    data = _load(config)
    text_lines = config.read_text(encoding="utf-8").splitlines()
    found: list[tuple[int, str]] = []

    def line_of(name: str) -> int:
        for number, line in enumerate(text_lines, start=1):
            if any(match.group(1) == name for match in TEST_SELECTOR.finditer(line)):
                return number
        return 1

    def record_expression(expression: object, where: str) -> None:
        if not isinstance(expression, str):
            msg = f"{where}: filter must be a string, got {expression!r}"
            raise TypeError(msg)
        for name in TEST_SELECTOR.findall(expression):
            found.append((line_of(name), name))

    profiles = data.get("profile", {})
    if not isinstance(profiles, dict):
        msg = f"{config}: [profile] must be a table"
        raise TypeError(msg)
    for profile_name, profile in profiles.items():
        if not isinstance(profile, dict):
            continue
        if "filter" in profile:
            record_expression(profile["filter"], f"profile.{profile_name}.filter")
        overrides_list = profile.get("overrides", [])
        if not isinstance(overrides_list, list):
            msg = f"{config}: profile.{profile_name}.overrides must be an array"
            raise TypeError(msg)
        for index, override in enumerate(overrides_list):
            if not isinstance(override, dict):
                msg = f"{config}: profile.{profile_name}.overrides[{index}] must be a table"
                raise TypeError(msg)
            if "filter" in override:
                record_expression(
                    override["filter"],
                    f"profile.{profile_name}.overrides[{index}].filter",
                )
    return found


def _is_test_attribute(attribute: str) -> bool:
    inner = attribute.strip().removeprefix("#[").removesuffix("]").strip()
    path: str = str(re.split(r"[\s(]", inner, maxsplit=1)[0])
    if path.startswith(("cfg", "allow", "expect", "warn", "deny", "doc", "must_use")):
        return False
    return (
        path == "test"
        or path.endswith("::test")
        or path in {"rstest", "test_case", "proptest", "quickcheck"}
    )


def defined_tests(src_root: Path) -> set[str]:
    names: set[str] = set()
    definition = re.compile(
        r"^\s*(?:pub(?:\([^)]*\))?\s+)?(?:async\s+)?fn\s+([A-Za-z_][A-Za-z0-9_]*)"
    )
    for path in src_root.rglob("*.rs"):
        if "target" in path.parts:
            continue
        pending_attributes: list[str] = []
        attribute_buffer: str | None = None
        for line in path.read_text(encoding="utf-8", errors="ignore").splitlines():
            stripped = line.strip()
            if attribute_buffer is not None:
                attribute_buffer = f"{attribute_buffer} {stripped}"
                if stripped.endswith("]"):
                    pending_attributes.append(attribute_buffer)
                    attribute_buffer = None
                continue
            if stripped.startswith("#["):
                if stripped.endswith("]"):
                    pending_attributes.append(stripped)
                else:
                    attribute_buffer = stripped
                continue
            if not stripped or stripped.startswith("//"):
                continue
            found = definition.match(line)
            if found and any(_is_test_attribute(attr) for attr in pending_attributes):
                names.add(found.group(1))
            pending_attributes = []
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
