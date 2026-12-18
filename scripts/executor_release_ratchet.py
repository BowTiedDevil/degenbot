#!/usr/bin/env python3
"""Generate and enforce the immutable cmd_executor release index.

The generated index binds every accepted release package AND every accepted
build record to the SHA-256 of its files. ``check`` performs two independent
checks: the committed index must exactly match regeneration, and every package
and build in the base index must survive byte-for-byte unchanged. Editing a
frozen file and regenerating therefore cannot launder a semantic change.

A build record (ADR-118 D2) is an immutable derivation keyed by
``(release, toolchain identity)``: the canonical structured toolchain value --
Python implementation/version, Vyper long version, effective codegen settings,
bytecode-affecting distribution hashes -- hashed as the build key. Changing only
a codegen flag changes the key. Build records append; they never rewrite.

One grandfathered alias is allowed: the b2 build record may name its owning
release package's own artifact paths (identical paths, identical hashes).
Every other build owns disjoint files.

Regeneration drift is checked unconditionally. Preservation needs a base
independent of ``HEAD``: ``--base-index`` names one explicitly, otherwise
``DEGENBOT_RELEASE_RATCHET_BASE``, otherwise ``git merge-base HEAD @{upstream}``,
otherwise ``git merge-base HEAD origin/main``. A base that resolves to ``HEAD``
advances to ``HEAD^`` so a mutation committed in the current commit is compared
against its parent. An unresolvable base, a base without a parent, and a base
whose index is missing or unreadable fail closed: comparing ``HEAD`` with itself
would make preservation vacuous.

live-invariant gate (ADR-087 D2): watches accepted cmd_executor release packages and their sequential release index; not tripwire precedent.
"""

from __future__ import annotations

import argparse
import hashlib
import json
import operator
import os
import re
import subprocess  # ruff: ignore[suspicious-subprocess-import] -- git plumbing, fixed argv
import sys
from pathlib import Path
from typing import Any

RELEASES_DIR = Path("rust/crates/foundation/degenbot-executor/releases")
INDEX_PATH = RELEASES_DIR / "index.json"
SCHEMA_VERSION = 2
FIRST_TRACKED_RELEASE = 2
BASE_ENV = "DEGENBOT_RELEASE_RATCHET_BASE"
UPSTREAM_SELECTOR = "@{upstream}"
FALLBACK_SELECTOR = "origin/main"
HEAD = "HEAD"
HEAD_PARENT = "HEAD^"
_HEX_256 = re.compile(r"^[0-9a-f]{64}$")

# ADR-118 D2: the complete Vyper artifact set every build record must pin,
# method identifiers included. The solc-built ExecutorV3Harness artifact is
# package-owned infrastructure and never part of this set.
BUILD_ARTIFACT_BASENAMES = frozenset({
    "cmd_executor.abi.json",
    "cmd_executor.creation.hex",
    "cmd_executor.error_map.json",
    "cmd_executor.immutables.json",
    "cmd_executor.method_identifiers.json",
    "cmd_executor.runtime.hex",
})
TOOLCHAIN_KEYS = frozenset({"python", "vyper", "codegen", "dists"})


class GateError(Exception):
    """The gate cannot make a trustworthy determination."""

    def __init__(self, message: str, complaints: list[str] | None = None) -> None:
        super().__init__(message)
        self.complaints = list(complaints or ())


def canonical(payload: dict[str, Any]) -> str:
    return json.dumps(payload, indent=2, sort_keys=True) + "\n"


def sha256(path: Path) -> str:
    try:
        return hashlib.sha256(path.read_bytes()).hexdigest()
    except OSError as error:
        raise GateError(f"required release file {path} is unreadable: {error}") from error


def relative_file(root: Path, value: str) -> Path:
    path = Path(value)
    if path.is_absolute() or ".." in path.parts:
        raise GateError(f"release file path must stay inside the repository: {value!r}")
    return root / path


def package_descriptor(root: Path, descriptor: Path) -> dict[str, Any]:
    try:
        payload = json.loads(descriptor.read_text(encoding="utf-8"))
    except (OSError, json.JSONDecodeError) as error:
        raise GateError(f"unreadable release descriptor {descriptor}: {error}") from error
    if set(payload) != {"release_id", "ordinal", "files"}:
        raise GateError(f"{descriptor}: expected exactly release_id, ordinal, and files")
    ordinal = payload["ordinal"]
    if type(ordinal) is not int or ordinal < FIRST_TRACKED_RELEASE:
        raise GateError(f"{descriptor}: invalid release ordinal {ordinal!r}")
    if descriptor.parent.name != f"v{ordinal}":
        raise GateError(f"{descriptor}: directory does not match ordinal {ordinal}")
    if payload["release_id"] != f"cmd_executor/{ordinal}":
        raise GateError(f"{descriptor}: release_id does not match ordinal {ordinal}")
    declared = payload["files"]
    if (
        not isinstance(declared, list)
        or not declared
        or any(not isinstance(value, str) or not value for value in declared)
    ):
        raise GateError(f"{descriptor}: files must be a non-empty string list")
    if len(declared) != len(set(declared)):
        raise GateError(f"{descriptor}: duplicate file declaration")

    descriptor_relative = descriptor.relative_to(root).as_posix()
    paths = sorted({*declared, descriptor_relative})
    hashes = {value: sha256(relative_file(root, value)) for value in paths}
    return {
        "release_id": payload["release_id"],
        "ordinal": ordinal,
        "files": hashes,
    }


def build_descriptor(root: Path, descriptor: Path) -> tuple[dict[str, Any], list[str]]:
    """Validate one build record; return its index entry and declared paths.

    The toolchain identity is hashed exactly as written (``canonical``), and the
    build key embeds that hash, so two derivations that differ in any
    bytecode-affecting input -- including a single codegen flag -- cannot collide
    on one immutable record (ADR-118 D2).
    """
    try:
        payload = json.loads(descriptor.read_text(encoding="utf-8"))
    except (OSError, json.JSONDecodeError) as error:
        raise GateError(f"unreadable build descriptor {descriptor}: {error}") from error
    required = {
        "build_id",
        "release_id",
        "toolchain",
        "toolchain_sha256",
        "source_closure_sha256",
        "files",
    }
    if not isinstance(payload, dict) or not required <= set(payload) <= required | {
        "grandfathered_alias"
    }:
        raise GateError(
            f"{descriptor}: expected exactly {sorted(required)} and optional grandfathered_alias"
        )
    alias = payload.get("grandfathered_alias", False)
    if type(alias) is not bool:
        raise GateError(f"{descriptor}: grandfathered_alias must be a boolean")

    release_id = payload["release_id"]
    suffix_text = release_id.removeprefix("cmd_executor/")
    if not suffix_text.isdigit():
        raise GateError(
            f"{descriptor}: release_id must be cmd_executor/<ordinal>, got {release_id!r}"
        )
    ordinal = int(suffix_text)
    if descriptor.parents[2].name != f"v{ordinal}":
        raise GateError(f"{descriptor}: directory does not match release {release_id}")
    suffix = descriptor.parent.name

    toolchain = payload["toolchain"]
    if not isinstance(toolchain, dict) or set(toolchain) != TOOLCHAIN_KEYS:
        raise GateError(f"{descriptor}: toolchain must have exactly {sorted(TOOLCHAIN_KEYS)}")
    if any(
        not isinstance(toolchain[key], str) or not toolchain[key] for key in ("python", "vyper")
    ):
        raise GateError(f"{descriptor}: toolchain python and vyper must be non-empty strings")
    for key in ("codegen", "dists"):
        value = toolchain[key]
        if not isinstance(value, dict) or any(
            not isinstance(name, str) or not isinstance(setting, str)
            for name, setting in value.items()
        ):
            raise GateError(f"{descriptor}: toolchain {key} must map names to string values")

    identity = hashlib.sha256(canonical(toolchain).encode()).hexdigest()
    if payload["toolchain_sha256"] != identity:
        raise GateError(f"{descriptor}: toolchain_sha256 does not match the recorded toolchain")
    if suffix != identity[:16]:
        raise GateError(
            f"{descriptor}: directory {suffix!r} does not match toolchain identity {identity[:16]!r}"
        )
    if payload["build_id"] != f"{release_id}@{identity[:16]}":
        raise GateError(f"{descriptor}: build_id does not match release and toolchain identity")
    if not isinstance(payload["source_closure_sha256"], str) or not _HEX_256.fullmatch(
        payload["source_closure_sha256"]
    ):
        raise GateError(f"{descriptor}: source_closure_sha256 must be a SHA-256 hex digest")

    declared = payload["files"]
    if (
        not isinstance(declared, list)
        or not declared
        or any(not isinstance(value, str) or not value for value in declared)
    ):
        raise GateError(f"{descriptor}: files must be a non-empty string list")
    if len(declared) != len(set(declared)):
        raise GateError(f"{descriptor}: duplicate file declaration")
    missing = BUILD_ARTIFACT_BASENAMES - {Path(value).name for value in declared}
    if missing:
        raise GateError(
            f"{descriptor}: build must declare the complete Vyper artifact set "
            f"(missing: {', '.join(sorted(missing))})"
        )

    descriptor_relative = descriptor.relative_to(root).as_posix()
    paths = sorted({*declared, descriptor_relative})
    hashes = {value: sha256(relative_file(root, value)) for value in paths}
    return (
        {
            "build_id": payload["build_id"],
            "release_id": release_id,
            "toolchain_sha256": identity,
            "grandfathered_alias": alias,
            "files": hashes,
        },
        declared,
    )


def build_index(root: Path) -> dict[str, Any]:
    release_root = root / RELEASES_DIR
    descriptors = sorted(release_root.glob("v*/package.json"))
    if not descriptors:
        raise GateError(f"no release packages found under {release_root}")
    packages = [package_descriptor(root, descriptor) for descriptor in descriptors]
    ordinals = [package["ordinal"] for package in packages]
    expected = list(range(FIRST_TRACKED_RELEASE, FIRST_TRACKED_RELEASE + len(packages)))
    if ordinals != expected:
        raise GateError(f"release sequence must be {expected}, got {ordinals}")

    owners: dict[str, str] = {}
    for package in packages:
        for value in package["files"]:
            previous = owners.get(value)
            if previous is not None:
                raise GateError(
                    f"release file {value} is shared by {previous} and {package['release_id']}; "
                    "each release owns its package files"
                )
            owners[value] = package["release_id"]

    build_descriptors = sorted(release_root.glob("v*/builds/*/build.json"))
    builds: list[dict[str, Any]] = []
    declared_by_build: dict[str, list[str]] = {}
    for descriptor in build_descriptors:
        entry, declared = build_descriptor(root, descriptor)
        builds.append(entry)
        declared_by_build[entry["build_id"]] = declared

    package_file_owners = dict(owners)
    build_owners: dict[str, str] = {}
    aliases = [build["build_id"] for build in builds if build["grandfathered_alias"]]
    if len(aliases) > 1:
        raise GateError(f"at most one grandfathered build alias is allowed, got {sorted(aliases)}")
    for build in builds:
        alias = build["grandfathered_alias"]
        if alias and build["release_id"] != f"cmd_executor/{FIRST_TRACKED_RELEASE}":
            raise GateError(
                f"grandfathered alias {build['build_id']} is only allowed on "
                f"cmd_executor/{FIRST_TRACKED_RELEASE}"
            )
        for value in declared_by_build[build["build_id"]]:
            owner = package_file_owners.get(value)
            if alias:
                if owner != build["release_id"]:
                    raise GateError(
                        f"grandfathered alias {build['build_id']} declares {value}, "
                        f"which is not a {build['release_id']} package file"
                    )
                continue
            if owner is not None:
                raise GateError(
                    f"build file {value} is owned by package {owner}; "
                    "builds and packages own disjoint files"
                )
            previous = build_owners.get(value)
            if previous is not None:
                raise GateError(
                    f"build file {value} is shared by {previous} and {build['build_id']}; "
                    "each build owns its files"
                )
            build_owners[value] = build["build_id"]
        descriptor_relative = next(
            value for value in build["files"] if value not in declared_by_build[build["build_id"]]
        )
        if not alias:
            if descriptor_relative in package_file_owners or descriptor_relative in build_owners:
                raise GateError(
                    f"build descriptor {descriptor_relative} collides with another owner"
                )
            build_owners[descriptor_relative] = build["build_id"]

    builds.sort(key=operator.itemgetter("build_id"))
    return {"schema_version": SCHEMA_VERSION, "packages": packages, "builds": builds}


def validate_index(payload: Any, origin: str) -> dict[str, Any]:
    if not isinstance(payload, dict) or not (
        set(payload) == {"schema_version", "packages"}
        or set(payload) == {"schema_version", "packages", "builds"}
    ):
        raise GateError(f"{origin}: expected schema_version, packages, and optionally builds")
    schema_version = payload["schema_version"]
    if isinstance(schema_version, (list, dict)) or schema_version not in {1, SCHEMA_VERSION}:
        raise GateError(f"{origin}: unsupported schema_version {schema_version!r}")
    packages = payload["packages"]
    if not isinstance(packages, list) or not packages:
        raise GateError(f"{origin}: packages must be a non-empty list")
    for package in packages:
        if not isinstance(package, dict) or set(package) != {"release_id", "ordinal", "files"}:
            raise GateError(f"{origin}: malformed package entry {package!r}")
        ordinal = package["ordinal"]
        if type(ordinal) is not int or package["release_id"] != f"cmd_executor/{ordinal}":
            raise GateError(f"{origin}: release tag/ordinal mismatch in {package!r}")
        files = package["files"]
        if not isinstance(files, dict) or not files:
            raise GateError(f"{origin}: {package['release_id']} has no file hashes")
        for value, digest in files.items():
            if (
                not isinstance(value, str)
                or not isinstance(digest, str)
                or not _HEX_256.fullmatch(digest)
            ):
                raise GateError(f"{origin}: invalid file hash in {package['release_id']}")
    ordinals = [package["ordinal"] for package in packages]
    expected = list(range(FIRST_TRACKED_RELEASE, FIRST_TRACKED_RELEASE + len(packages)))
    if ordinals != expected:
        raise GateError(f"{origin}: release sequence must be {expected}, got {ordinals}")

    builds = payload.get("builds", [])
    if not isinstance(builds, list):
        raise GateError(f"{origin}: builds must be a list")
    for build in builds:
        if not isinstance(build, dict) or set(build) != {
            "build_id",
            "release_id",
            "toolchain_sha256",
            "grandfathered_alias",
            "files",
        }:
            raise GateError(f"{origin}: malformed build entry {build!r}")
        build_id = build["build_id"]
        identity = build["toolchain_sha256"]
        if (
            not isinstance(build_id, str)
            or not isinstance(build["release_id"], str)
            or not isinstance(identity, str)
            or not _HEX_256.fullmatch(identity)
            or build_id != f"{build['release_id']}@{identity[:16]}"
        ):
            raise GateError(f"{origin}: build tag/identity mismatch in {build!r}")
        if type(build["grandfathered_alias"]) is not bool:
            raise GateError(f"{origin}: malformed grandfathered_alias in {build!r}")
        files = build["files"]
        if not isinstance(files, dict) or not files:
            raise GateError(f"{origin}: {build_id} has no file hashes")
        for value, digest in files.items():
            if (
                not isinstance(value, str)
                or not isinstance(digest, str)
                or not _HEX_256.fullmatch(digest)
            ):
                raise GateError(f"{origin}: invalid file hash in {build_id}")
    return {"packages": packages, "builds": builds}


def read_index(path: Path) -> tuple[str, dict[str, Any]]:
    try:
        text = path.read_text(encoding="utf-8")
        payload = json.loads(text)
    except (OSError, json.JSONDecodeError) as error:
        raise GateError(f"unreadable release index {path}: {error}") from error
    return text, validate_index(payload, str(path))


def git(root: Path, *args: str) -> str:
    result = subprocess.run(  # ruff: ignore[subprocess-without-shell-equals-true] -- one explicit argv, never a shell
        ["git", *args],  # ruff: ignore[start-process-with-partial-path] -- git PATH lookup is intended
        cwd=root,
        text=True,
        capture_output=True,
        check=False,
    )
    if result.returncode != 0:
        detail = result.stderr.strip() or "no diagnostic"
        raise GateError(f"git {' '.join(args)} failed: {detail}")
    return result.stdout


def base_selector(root: Path) -> tuple[str, str]:
    explicit = os.environ.get(BASE_ENV)
    if explicit:
        return BASE_ENV, explicit
    failures: list[str] = []
    for selector in (UPSTREAM_SELECTOR, FALLBACK_SELECTOR):
        try:
            return selector, git(root, "merge-base", HEAD, selector).strip()
        except GateError as error:
            failures.append(str(error))
    raise GateError(
        f"no independent release base: set {BASE_ENV} to the accepted base commit, configure an "
        f"upstream, or publish {FALLBACK_SELECTOR}; {'; '.join(failures)}"
    )


def commit_for(root: Path, revision: str) -> str:
    commit = git(root, "rev-parse", "--verify", f"{revision}^{{commit}}").strip()
    if not commit:
        raise GateError(f"release base {revision} does not resolve to a commit")
    return commit


def independent_base(root: Path, selector: str, revision: str) -> str:
    candidate = commit_for(root, revision)
    if candidate != commit_for(root, HEAD):
        return candidate
    try:
        return commit_for(root, HEAD_PARENT)
    except GateError as error:
        raise GateError(
            f"release base {selector} ({revision}) resolves to HEAD and HEAD has no parent; "
            f"name an independent base or set {BASE_ENV} to one"
        ) from error


def base_index_from_git(root: Path) -> dict[str, Any]:
    selector, revision = base_selector(root)
    origin = f"{independent_base(root, selector, revision)}:{INDEX_PATH.as_posix()}"
    try:
        payload = json.loads(git(root, "show", origin))
    except json.JSONDecodeError as error:
        raise GateError(f"release base index {origin} is not valid JSON: {error}") from error
    return validate_index(payload, origin)


def _preserved(kind: str, previous: dict[str, Any], present: dict[str, Any] | None) -> list[str]:
    label = "release package" if kind == "release_id" else "accepted build"
    name = previous[kind]
    if present is None:
        return [f"{name}: {label} is missing"]
    if present == previous:
        return []
    complaints = []
    before = previous["files"]
    after = present["files"]
    for value in sorted(set(before) | set(after)):
        if before.get(value) != after.get(value):
            complaints.append(f"{name}: frozen file changed: {value}")
    for key in sorted((set(previous) | set(present)) - {"files"}):
        if previous.get(key) != present.get(key):
            complaints.append(f"{name}: frozen {label} record changed: {key}")
    return complaints


def explicit_base_index(root: Path, base_index: Path) -> dict[str, Any]:
    committed_path = root / INDEX_PATH
    try:
        same_path = base_index.resolve() == committed_path.resolve()
    except OSError:
        same_path = False
    if same_path:
        raise GateError(
            f"release base index {base_index} is the checked-in {INDEX_PATH} and cannot "
            f"serve as its own base; name a base index independent of HEAD"
        )
    _, base = read_index(base_index)
    if (root / ".git").exists():
        origin = f"HEAD:{INDEX_PATH.as_posix()}"
        try:
            head_payload = json.loads(git(root, "show", origin))
        except (GateError, json.JSONDecodeError):
            head_payload = None
        if head_payload is not None:
            try:
                head = validate_index(head_payload, origin)
            except GateError:
                head = None
            if head is not None and base == head:
                raise GateError(
                    f"release base index {base_index} matches the committed HEAD index "
                    f"{origin}; name a base independent of HEAD"
                )
    return base


def check(root: Path, base_index: Path | None) -> list[str]:
    expected = canonical(build_index(root))
    committed_path = root / INDEX_PATH
    committed_text, current = read_index(committed_path)
    complaints: list[str] = []
    if committed_text != expected:
        complaints.append(
            f"{INDEX_PATH}: generated index drift; regenerate only while adding a new release"
        )

    try:
        base = (
            explicit_base_index(root, base_index)
            if base_index is not None
            else base_index_from_git(root)
        )
    except GateError as error:
        raise GateError(str(error), complaints) from error
    current_packages = {package["release_id"]: package for package in current["packages"]}
    for previous in base["packages"]:
        complaints.extend(
            _preserved("release_id", previous, current_packages.get(previous["release_id"]))
        )
    current_builds = {build["build_id"]: build for build in current["builds"]}
    for previous in base["builds"]:
        complaints.extend(
            _preserved("build_id", previous, current_builds.get(previous["build_id"]))
        )
    return complaints


def main() -> int:
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("command", choices=("generate", "check"))
    parser.add_argument("--root", type=Path, default=Path(__file__).resolve().parents[1])
    parser.add_argument("--base-index", type=Path)
    args = parser.parse_args()
    root = args.root.resolve()
    try:
        if args.command == "generate":
            (root / INDEX_PATH).write_text(canonical(build_index(root)), encoding="utf-8")
            print(f"generated {INDEX_PATH}")
            return 0
        complaints = check(root, args.base_index)
    except GateError as error:
        for complaint in error.complaints:
            print(f"executor release ratchet: {complaint}", file=sys.stderr)
        print(f"executor release ratchet error: {error}", file=sys.stderr)
        return 2
    if complaints:
        for complaint in complaints:
            print(f"executor release ratchet: {complaint}", file=sys.stderr)
        print(
            "  fix: only while adding a release, regenerate with "
            "`python3 scripts/executor_release_ratchet.py generate`",
            file=sys.stderr,
        )
        return 1
    print(f"executor release ratchet: clean ({INDEX_PATH})")
    return 0


if __name__ == "__main__":
    raise SystemExit(main())
