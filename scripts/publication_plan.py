#!/usr/bin/env python3
"""The static publication plan: one authority for the workspace's publication facts.

# live-invariant gate (ADR-087 D2): derives every fact from the live workspace
# manifests; not tripwire precedent.

What this module is
-------------------

Every static membership question the publication chain asks is answered by one
planner, so no consumer re-derives the rule. The facts, all read from the
manifests the `cargo metadata --no-deps --offline` invocation reports -- never
from the lockfile's memberships, never from the network: the child cargo runs
`--offline`, so the metadata read cannot reach a registry, and crates.io is
not queried anywhere here (the live audit is the only index reader, and the
verify oracle's registry is the only resolver):

- ELIGIBLE. The members `cargo publish` could upload at all: the metadata
  `publish` value is not `[]`. An unrestricted member carries no `publish`
  key (and `publish = true` normalizes to null); `publish = false`
  normalizes to `[]` and is ABSENT -- cargo skips it at upload, so it is in
  no set below.

- ALLOWLISTED. Eligible members whose `publish` names specific registries.
  They stay in the live audit's classification (an audit may never silently
  omit a member cargo would upload somewhere) and the verify oracle refuses
  them explicitly before any upload: cargo will not carry such a member to
  any other registry name, and the one registry the oracle drives is the
  loopback.

- WITHHELD. The members whose published manifest cannot resolve on
  crates.io: the sites a published manifest retains -- a version-keyed path
  or git dependency retained as a version requirement naming code not on
  crates.io -- plus every eligible member whose retained requirements reach
  a withheld or absent member. The one dependency shape cargo strips at
  packaging (a version-less path/git dev-dependency) is not a requirement:
  it is excluded from the retained edges, blocks nothing, and can never
  close a cycle. No consumer withholds a member against this set: the
  verify oracle refuses a non-empty population at its own boundary, and
  this workspace's zero-withheld population is a committed assertion.

- RESOLUTION. Eligible minus withheld: the static set of members whose
  rewritten manifests must resolve for a release to proceed. The verify
  oracle uploads exactly this set to its loopback registry (refusing
  allowlisted members first) and verify-builds the pending part of it.

- CYCLE. A cycle formed by registry-retained normal AND dev dependencies
  among eligible members is a release-graph defect, not a withheld member:
  no upload order exists, so no row may stand in for one. The plan carries
  the cycle as a fact; the check reports it and the verify oracle refuses it
  before any packaging. The live audit's membership classification does not
  package, so it proceeds -- exactly as before the plan existed.

- LOCKSTEP. Every internal versioned requirement in the workspace root's
  `[workspace.dependencies]` table -- a row whose resolved package identity
  (the alias's `package = "..."`, or the key itself) is a workspace member
  and whose source is a `path` -- must carry exactly the shared
  `[workspace.package].version` literal. The umbrella `degenbot` row is
  internal by that rule; a third-party registry row carries its own upstream
  version and is not. The root manifest is read
  with stdlib `tomllib`: `cargo metadata` is the membership and resolution
  authority, and the root text is the only place the raw shared version and
  the raw requirement literals survive (metadata normalizes them into
  requirements). A readable tree with a stale literal is a `LockstepDrift`
  finding on the plan for the check to report; a workspace with no
  `[workspace.package].version` has no invariant, and an unreadable or
  malformed root manifest is a refusal.

The interface is one deep read: `load_plan` (or `plan_from_metadata` over
metadata a caller already holds) returns a `PublicationPlan` carrying every
fact above plus the package metadata behind it. A workspace the plan cannot
certify -- a `cargo metadata` failure, no members, no eligible member -- is a
`PublicationRefusal`, never a vacuously green answer.

The check
---------

`check_plan` (the CLI's ``--check`` mode) is the one report and exit-code
surface for the two facts a release cannot proceed through: a retained-edge
cycle (reported alone -- no upload order exists to repair anything else
against) and a lockstep drift (every stale row, then the ``just bump-version``
repair that rewrites the shared literal and every internal requirement
together). `just check-publication-plan` runs it; the Rust lint leg and the
release workflow's tag/version step call it rather than carrying their own
rendering or comparison. The withheld set is deliberately not a finding: the
consumer that would withhold a member refuses at its own boundary.

The live release projection
---------------------------

`LivePublicationPlan` composes the static plan with the live audit's
conclusive output: `crates_io_pending.sh --classify` prints one
``<live|pending> <member>`` line per eligible member, and
`live_plan_from_classification` (the CLI's ``--release-plan`` mode, reading
that stream on stdin) validates it against the same static plan and emits the
one JSON contract the release workflow consumes:

    {"live": [...], "pending": [...], "withheld": [...],
     "verification_excludes": [...], "publish_excludes": [...],
     "fully_live": bool}

Every list is sorted. `live` and `pending` carry the resolution members'
index states; `withheld` members are in neither -- their index state is not
acted on, since they are never verified (no resolution membership) and never
uploaded, so a withheld-only release is fully live. `verification_excludes`
(forwarded to `publish_verify.py` as cargo `--exclude` flags) is the live
resolution set: an already-live member resolves against the loopback but
gets no verify build, while every still-pending member -- an allowlisted
resolution member included, which the oracle refuses before any upload -- is
verified. `publish_excludes` (forwarded to the `cargo publish --workspace`
rounds as `--exclude` flags) is withheld plus live resolution: a withheld
member is ineligible for real upload as well as oracle coverage.
`fully_live` is true exactly when no resolution member is pending -- the
pre-publish step exits there, before any packaging.

Validation fails loudly: a static cycle (no upload order exists) is the
plan's refusal; a classification line that is not ``<live|pending>
<member>``, names an unknown member, names a member twice, or omits an
eligible member is a `ClassificationError`. The CLI prints the JSON on
stdout and exits 0, or prints the defect on stderr and exits 2 (static
refusal, cycle) or 3 (classification mismatch) with nothing on stdout. The
planner still performs no network I/O: the audit is the only index reader,
and its stream is the only live input here.

Consumers
---------

- `just check-publication-plan` (the CLI's ``--check`` mode) is the plan's
  own report surface: cycle and lockstep findings with the plan's exit
  codes, run by the Rust lint leg and the release workflow's tag/version
  step. No consumer carries its own rendering or comparison.

- `scripts/crates_io_pending.sh` (the live audit) is a shell adapter over
  this module's CLI (`--eligible`): the audit never re-states the publish
  rule.

- `scripts/publish_verify.py` (the verify oracle) consumes the same plan
  object over metadata it already loaded, so the eligibility, resolution,
  and withheld sets it acts on cannot drift from the check's. It runs the
  plan check before any packaging, and it refuses a non-empty withheld
  population: with no census naming those members, there is no name any
  consumer could exclude, so the run fails loud instead of dropping a
  member from coverage.

- `.github/workflows/release.yml` provisions this module beside the audit
  script. Its preflight, pre-publish verification, and publish rounds each
  run the audit and pipe that classification through ``--release-plan`` once,
  consuming only the JSON projection above -- no shell in the workflow
  re-derives live, pending, withheld, or exclusion membership. The
  tag/version step runs the plan check before packaging, so the cycle and
  shared-version invariants have one enforcement point there too.

The live ``--release-plan`` projection: ``publish_excludes`` keeps withheld
members out of real ``cargo publish`` rounds -- they are excluded from upload,
not merely from oracle coverage -- and ``fully_live`` concerns resolution
members only: a withheld member neither makes it false nor counts toward its
scope.

The CLI's `--eligible` mode prints the eligible set for shell callers -- the
live audit's seam -- and `--check` prints the check's report. The withheld,
resolution, and allowlisted facts live on the `PublicationPlan` object for
Python consumers. The CLI reports facts and refuses uncertifiable workspaces.
"""

from __future__ import annotations

import argparse
import json
import subprocess
import sys
import tomllib
from dataclasses import dataclass
from pathlib import Path
from typing import TYPE_CHECKING, Any

REPO_ROOT = Path(__file__).resolve().parents[1]
MANIFEST_REL = "rust/Cargo.toml"
ROOT_MANIFEST_NAME = "Cargo.toml"

VERSION_LESS = "(version-less)"

# A classification line is exactly `<live|pending> <member>`: two fields.
CLASSIFICATION_LINE_PARTS = 2

if TYPE_CHECKING:
    from collections.abc import Iterable

# The dep payloads are cargo metadata entries read whole and mirrored into the
# withheld reasons; no field is validated, so they stay Any-typed through the
# helpers below (the same spelling `scripts/publish_verify.py` uses for its
# metadata payloads).
Json = dict[str, Any]


class PublicationRefusal(Exception):
    """The plan declines to certify a workspace it could not fully read."""


class ClassificationError(Exception):
    """The classification stream does not conclusively describe the static plan.

    A line the audit cannot have printed (a state other than ``live`` or
    ``pending``, a name that is not an eligible member, a member named
    twice), or a stream that omits an eligible member, leaves some member's
    live state unknown -- the release projection refuses rather than guess.

    """


@dataclass(frozen=True)
class LockstepDrift:
    """One internal requirement whose literal is not the shared version.

    `row` is the `[workspace.dependencies]` key (the alias, for a renamed
    row), `package` the identity the row resolves to, `required` the version
    literal it carries, and `shared` the `[workspace.package].version` every
    internal requirement must equal.

    """

    row: str
    package: str
    required: str
    shared: str

    def render(self) -> str:
        """The finding the check prints for this row."""
        return (
            f"lockstep version drift for [workspace.dependencies] {self.row!r} "
            f"(package {self.package}): requires {self.required}, "
            f"[workspace.package].version is {self.shared}"
        )


@dataclass(frozen=True)
class PublicationPlan:
    """The static publication facts one workspace's manifests imply.

    `members` is every workspace member's cargo metadata package object keyed
    by name; `eligible`, `allowlisted`, and `resolution` (`eligible` minus
    `withheld`) are its publish-relevant sub-populations; `withheld` carries
    the reason the manifests imply beside each withheld name; `cycle` is the closed name
    list of a retained-edge cycle, or None when the release graph can be
    ordered; `lockstep` carries every internal requirement whose literal
    disagrees with the shared version (empty when the workspace declares no
    shared version, or every requirement equals it). `origin` is the label
    refusal messages name (the manifest path that produced the plan).

    """

    origin: str
    members: dict[str, Json]
    eligible: dict[str, Json]
    allowlisted: dict[str, Json]
    withheld: dict[str, str]
    cycle: list[str] | None
    lockstep: tuple[LockstepDrift, ...]

    @property
    def resolution(self) -> dict[str, Json]:
        """Eligible minus withheld: the static resolution set.

        Returns:
            The package metadata of every member whose rewritten manifest
            must resolve for a release to proceed.

        """
        return {
            name: package for name, package in self.eligible.items() if name not in self.withheld
        }


RELEASE_PLAN_STATES = ("live", "pending")


@dataclass(frozen=True)
class LivePublicationPlan:
    """The static plan composed with the live audit's conclusive classification.

    `live` and `pending` are the resolution members' index states at the
    workspace version; `withheld` members are in neither list -- their index
    state is never acted on (they are never verified, never uploaded).
    `verification_excludes` is what the pre-publish verification forwards to
    `publish_verify.py` as cargo `--exclude` flags; `publish_excludes` is
    what the `cargo publish --workspace` rounds forward as `--exclude`
    flags; `fully_live` is true exactly when no resolution member is pending.
    Every name list is sorted; `to_json` renders the module docstring's
    contract verbatim.

    """

    live: list[str]
    pending: list[str]
    withheld: list[str]
    verification_excludes: list[str]
    publish_excludes: list[str]
    fully_live: bool

    def to_json(self) -> dict[str, Any]:
        """Render the JSON document the ``--release-plan`` CLI mode prints.

        Returns:
            The six contract fields, lists in sorted order, `fully_live` a
            JSON boolean.

        """
        return {
            "live": list(self.live),
            "pending": list(self.pending),
            "withheld": list(self.withheld),
            "verification_excludes": list(self.verification_excludes),
            "publish_excludes": list(self.publish_excludes),
            "fully_live": self.fully_live,
        }


def live_plan_from_classification(
    plan: PublicationPlan, lines: Iterable[str]
) -> LivePublicationPlan:
    """Project the static plan onto the live audit's classification stream.

    Args:
        plan: The static publication plan the audit's membership read came
            from -- the same manifest, so the eligible set is the stream's
            only possible population.
        lines: The ``<live|pending> <member>`` lines `crates_io_pending.sh
            --classify` printed.

    Returns:
        The live release projection: live and pending resolution members,
        the withheld population (regardless of its index state), the
        verification and upload exclusions, and the fully-live verdict.

    Raises:
        PublicationRefusal: the plan carries a static cycle -- no upload
            order exists, so no release projection of it may act on a
            classification.
        ClassificationError: a line is not ``<live|pending> <member>``,
            names an unknown member, names a member twice, or the stream
            omits an eligible member -- some member's live state is unknown.

    """
    if plan.cycle is not None:
        raise PublicationRefusal(cycle_message(plan.cycle))
    states: dict[str, str] = {}
    for raw in lines:
        line = raw.strip()
        if not line:
            continue
        parts = line.split()
        if len(parts) != CLASSIFICATION_LINE_PARTS or parts[0] not in RELEASE_PLAN_STATES:
            msg = (
                f"invalid classification line {raw.rstrip()!r}: expected '<live|pending> <member>'"
            )
            raise ClassificationError(msg)
        state, name = parts
        if name not in plan.eligible:
            msg = f"classification names {name!r}, which is not an eligible member of {plan.origin}"
            raise ClassificationError(msg)
        if name in states:
            msg = f"member {name!r} is classified more than once"
            raise ClassificationError(msg)
        states[name] = state
    missing = sorted(set(plan.eligible) - set(states))
    if missing:
        msg = "classification is incomplete; never classified: " + ", ".join(missing)
        raise ClassificationError(msg)
    live = sorted(
        name for name, state in states.items() if state == "live" and name not in plan.withheld
    )
    pending = sorted(
        name for name, state in states.items() if state == "pending" and name not in plan.withheld
    )
    withheld = sorted(plan.withheld)
    return LivePublicationPlan(
        live=live,
        pending=pending,
        withheld=withheld,
        verification_excludes=list(live),
        publish_excludes=sorted([*withheld, *live]),
        fully_live=not pending,
    )


def cycle_message(cycle: list[str]) -> str:
    """Render the retained-edge cycle the publication consumers fail on.

    The plan's check prints this verbatim (exit 1, and nothing else beside
    it) and the verify oracle refuses with it before any packaging; one
    rendering keeps the two from drifting.

    Args:
        cycle: The closed name list `PublicationPlan.cycle` carries.

    Returns:
        The failure message, cycle named.

    """
    return (
        "publishable dependency cycle -- no crates.io publish order can "
        f"exist; repair the manifests:\n  {' -> '.join(cycle)}"
    )


LOCKSTEP_REPAIR = (
    "fix: just bump-version <the intended release version> -- it rewrites "
    "[workspace.package].version and every internal requirement together"
)


@dataclass(frozen=True)
class PlanCheck:
    """The check's verdict: the report to print and the process exit code."""

    report: str
    exit_code: int


def check_plan(plan: PublicationPlan) -> PlanCheck:
    """Report the plan's derived defects; see the module docstring's check.

    Args:
        plan: The plan to check.

    Returns:
        The report and its exit code: 0 clean, 1 findings. A cycle is
        reported alone -- no upload order exists, so nothing else can be
        acted on first -- while a lockstep report carries every stale row
        and the one repair that rewrites them together.

    """
    if plan.cycle is not None:
        return PlanCheck(report=cycle_message(plan.cycle), exit_code=1)
    findings = [drift.render() for drift in plan.lockstep]
    if findings:
        return PlanCheck(report="\n".join([*findings, LOCKSTEP_REPAIR]), exit_code=1)
    return PlanCheck(
        report=(
            f"publication plan clean: {len(plan.resolution)} publishable member(s), "
            "no retained-edge cycle, no lockstep drift"
        ),
        exit_code=0,
    )


def _metadata(manifest: Path, *, locked: bool) -> Json:
    """Read the workspace's member metadata; refuse anything but a conclusive read.

    Args:
        manifest: The workspace manifest path handed to cargo.
        locked: Pins the read to the tree's own lockfile (the live audit's
            resolution-act guarantee); the check reads without it.

    Returns:
        The `cargo metadata --format-version 1 --no-deps --offline` document.

    Raises:
        PublicationRefusal: cargo failed -- a workspace this module cannot
            enumerate is a workspace it must not certify.

    """
    # --offline makes the no-network guarantee structural: the child cargo
    # cannot reach a registry, not merely trusted not to.
    command = [
        "cargo",
        "metadata",
        "--format-version",
        "1",
        "--no-deps",
        "--offline",
        "--manifest-path",
        str(manifest),
    ]
    if locked:
        command.append("--locked")
    proc = subprocess.run(command, check=False, capture_output=True, text=True)
    if proc.returncode != 0:
        msg = f"cargo metadata failed (exit {proc.returncode}):\n{proc.stderr.strip()}"
        raise PublicationRefusal(msg)
    return json.loads(proc.stdout)


def _publish_selection(package: Json) -> str:
    """Classify one member's `publish` value: `eligible`, `allowlisted`, or `absent`.

    Args:
        package: The member's cargo metadata package object.

    Returns:
        `eligible` for an unrestricted member (no key, or the `publish = true`
        null cargo reports), `allowlisted` for a member whose `publish` names
        registries, `absent` for `publish = false` (cargo reports `[]`).

    """
    publish = package.get("publish")
    if publish is None or publish is True:
        return "eligible"
    if publish:
        return "allowlisted"
    return "absent"


def _shared_version_facts(meta: Json) -> tuple[str | None, Json]:
    """Read the workspace root manifest's shared version and dependency rows.

    `cargo metadata` is the membership and resolution authority, but it
    normalizes version literals into requirements; the root manifest's own
    text is the only place the raw `[workspace.package].version` literal and
    the raw `[workspace.dependencies]` literals survive.

    Args:
        meta: The `cargo metadata --format-version 1 --no-deps` document.

    Returns:
        The shared version literal (None when the workspace declares none --
        there is then no invariant to validate) and the
        `[workspace.dependencies]` table (empty when there is none).

    Raises:
        PublicationRefusal: the root manifest cannot be read or parsed, or a
            shared version or dependency table it declares is malformed.

    """
    root = meta.get("workspace_root")
    if not root:
        return None, {}
    manifest = Path(root) / ROOT_MANIFEST_NAME
    try:
        document = tomllib.loads(manifest.read_text(encoding="utf-8"))
    except (OSError, tomllib.TOMLDecodeError) as exc:
        msg = f"cannot read the workspace root manifest {manifest}: {exc}"
        raise PublicationRefusal(msg) from exc
    workspace = document.get("workspace")
    if not isinstance(workspace, dict):
        return None, {}
    package = workspace.get("package")
    if not isinstance(package, dict) or "version" not in package:
        return None, {}
    shared = package["version"]
    if not isinstance(shared, str):
        msg = f"malformed {manifest}: [workspace.package].version is not a string"
        raise PublicationRefusal(msg)
    dependencies = workspace.get("dependencies") or {}
    if not isinstance(dependencies, dict):
        msg = f"malformed {manifest}: [workspace.dependencies] is not a table"
        raise PublicationRefusal(msg)
    return shared, dependencies


def _lockstep_drift(
    shared: str | None, requirements: Json, member_names: set[str]
) -> tuple[LockstepDrift, ...]:
    """Every internal versioned requirement whose literal is not `shared`.

    An internal row is one whose resolved package identity (`package = ...`,
    or the row key itself) names a workspace member and whose source is a
    `path`; a third-party registry row carries its own upstream version and
    is not compared. A workspace with no shared version has no invariant.

    Args:
        shared: The `[workspace.package].version` literal, or None.
        requirements: The root manifest's `[workspace.dependencies]` table.
        member_names: The names of every workspace member.

    Returns:
        One finding per stale row, sorted by row key.

    """
    if shared is None:
        return ()
    drift: list[LockstepDrift] = []
    for row, requirement in requirements.items():
        if not isinstance(requirement, dict) or "path" not in requirement:
            continue
        package = requirement.get("package", row)
        version = requirement.get("version")
        if not isinstance(package, str) or package not in member_names:
            continue
        if version is None:
            continue
        if not isinstance(version, str):
            msg = (
                f"malformed [workspace.dependencies].{row}: version is not a string "
                f"(got {type(version).__name__})"
            )
            raise PublicationRefusal(msg)
        if version == shared:
            continue
        drift.append(LockstepDrift(row=row, package=package, required=version, shared=shared))
    return tuple(sorted(drift, key=lambda finding: finding.row))


def plan_from_metadata(meta: Json, *, origin: str) -> PublicationPlan:
    """Derive the static publication plan from a loaded metadata document.

    Args:
        meta: The `cargo metadata --format-version 1 --no-deps` document (the
            same shape `load_plan` reads and the verify oracle already loads
            under its run lock).
        origin: The label refusal messages name -- the manifest path that
            produced the document.

    Returns:
        The plan: members, eligible, allowlisted, withheld, cycle, lockstep,
        and the resolution set they compose into.

    Raises:
        PublicationRefusal: the document names no workspace member, or no
            eligible member, or the workspace root manifest cannot be read or
            is malformed -- a population or invariant the publication chain
            cannot act on is a refusal, not an empty green.

    """
    member_ids = set(meta["workspace_members"])
    members = {
        package["name"]: package for package in meta["packages"] if package["id"] in member_ids
    }
    if not members:
        msg = f"no workspace members under {origin}"
        raise PublicationRefusal(msg)
    eligible: dict[str, Json] = {}
    allowlisted: dict[str, Json] = {}
    for name, package in members.items():
        selection = _publish_selection(package)
        if selection == "absent":
            continue
        eligible[name] = package
        if selection == "allowlisted":
            allowlisted[name] = package
    if not eligible:
        msg = f"no publishable member under {origin}"
        raise PublicationRefusal(msg)
    shared, requirements = _shared_version_facts(meta)
    edges = _retained_edges(eligible, set(members))
    return PublicationPlan(
        origin=origin,
        members=members,
        eligible=eligible,
        allowlisted=allowlisted,
        withheld=_withheld_population(eligible, set(members)),
        cycle=_find_cycle(edges),
        lockstep=_lockstep_drift(shared, requirements, set(members)),
    )


def load_plan(manifest: Path, *, locked: bool = False) -> PublicationPlan:
    """Load the static publication plan for the workspace `manifest` describes.

    Args:
        manifest: The workspace manifest path handed to `cargo metadata`.
        locked: Pins the metadata read to the tree's own lockfile.

    Returns:
        The plan. The metadata read failing, the workspace read not being
        certifiable (no members, no eligible member), or the workspace root
        manifest not being readable, surfaces as the `PublicationRefusal`
        the plan raises for any of them.

    """
    return plan_from_metadata(_metadata(manifest, locked=locked), origin=str(manifest))


def _dep_label(dep: Json) -> str:
    """One dep rendering shared by every reason: `name@req` or `name (version-less)`.

    Args:
        dep: The cargo metadata dependency entry.

    Returns:
        The rendering, shared by every reason.

    """
    if dep["req"] == "*":
        return f"{dep['name']} {VERSION_LESS}"
    return f"{dep['name']}@{dep['req']}"


def _source_kind(dep: Json) -> str | None:
    """`git`, `path`, or None for a plain registry dependency.

    Args:
        dep: The cargo metadata dependency entry.

    Returns:
        The dependency's source kind.

    """
    source = dep.get("source") or ""
    if source.startswith("git+"):
        return "git"
    if not source:
        return "path"
    return None


def _stripped(dep: Json) -> bool:
    """Whether the dependency leaves the published manifest at packaging.

    Args:
        dep: The cargo metadata dependency entry.

    Returns:
        True for a version-less path or git dev-dependency.

    """
    return bool(
        dep.get("kind") == "dev" and dep["req"] == "*" and _source_kind(dep) in {"git", "path"}
    )


def _member_dependency_facts(
    eligible: dict[str, Json], member_names: set[str]
) -> tuple[dict[str, list[str]], dict[str, set[str]], set[str]]:
    """The one member-to-member dependency derivation for withholding sites, retained edges, and unavailable members.

    Args:
        eligible: The eligible members' package metadata keyed by name.
        member_names: The names of every workspace member, eligible or not.

    Returns:
        The per-member withholding sites, the retained member-to-member
        adjacency (self-edges excluded), and the unavailable member names.

    """
    sites: dict[str, list[str]] = {}
    edges: dict[str, set[str]] = {}
    unavailable = {name for name in member_names if name not in eligible}
    for member in eligible.values():
        name = member["name"]
        site_labels: list[tuple[str, str]] = []
        targets: set[str] = set()
        for dep in member["dependencies"]:
            if _stripped(dep):
                continue
            kind = _source_kind(dep)
            if kind == "git" or (kind == "path" and dep["name"] not in member_names):
                # An off-workspace path dependency is rewritten the same way.
                site_labels.append((dep["name"], f"{kind} dep {_dep_label(dep)}"))
                continue
            if dep["name"] in member_names and dep["name"] != name:
                targets.add(dep["name"])
        if site_labels:
            sites[name] = [label for _, label in sorted(site_labels)]
        if targets:
            edges[name] = targets
    return sites, edges, unavailable


def _withheld_population(eligible: dict[str, Json], member_names: set[str]) -> dict[str, str]:
    """Compute the withheld population and its per-member reason (direct sites plus transitively blocked dependents).

    Args:
        eligible: The eligible members' package metadata keyed by name.
        member_names: The names of every workspace member, eligible or not.

    Returns:
        One entry per withheld member: the reason the manifests imply.

    """
    sites, edges, unavailable = _member_dependency_facts(eligible, member_names)

    blocked: dict[str, list[str]] = {name: list(labels) for name, labels in sites.items()}
    # Close over dependents until the population is stable.
    changed = True
    while changed:
        changed = False
        for name, targets in edges.items():
            if name in blocked:
                continue
            if any(target in blocked or target in unavailable for target in targets):
                blocked[name] = []
                changed = True

    rows: dict[str, str] = {}
    for name in blocked:
        reasons: list[str] = []
        if name in sites:
            reasons.append(", ".join(sites[name]))
        required_blocked = sorted(t for t in edges.get(name, set()) if t in blocked)
        if required_blocked:
            reasons.append(f"depends on blocked {', '.join(required_blocked)}")
        required_unavailable = sorted(t for t in edges.get(name, set()) if t in unavailable)
        if required_unavailable:
            reasons.append(f"depends on non-publishable {', '.join(required_unavailable)}")
        rows[name] = "; ".join(reasons)
    return rows


def _retained_edges(eligible: dict[str, Json], member_names: set[str]) -> dict[str, set[str]]:
    """Collect the upload-ordering edges among eligible members.

    A dependency orders its dependent after its target exactly when the
    published manifest retains it: every non-stripped dependency on another
    workspace member, normal or dev. Stripped dev-dependencies are not
    requirements, so they carry no ordering constraint and no cycle.

    Args:
        eligible: The eligible members' package metadata keyed by name.
        member_names: The names of every workspace member, eligible or not.

    Returns:
        The adjacency: member name -> the members it requires.

    """
    _, edges, _ = _member_dependency_facts(eligible, member_names)
    return edges


def _find_cycle(edges: dict[str, set[str]]) -> list[str] | None:
    """One cycle in `edges` as a closed name list, or None when acyclic.

    Iterative colored DFS over the sorted graph, so the named cycle is
    deterministic for a given set of manifests.

    Args:
        edges: The retained-edge adjacency.

    Returns:
        The cycle's closed name list, or None when the graph is acyclic.

    """
    unvisited, in_progress, done = 0, 1, 2
    color: dict[str, int] = dict.fromkeys(edges, unvisited)
    for start in sorted(edges):
        if color[start] != unvisited:
            continue
        color[start] = in_progress
        path = [start]
        iters = [iter(sorted(edges[start]))]
        while path:
            advanced = False
            for nxt in iters[-1]:
                state = color.get(nxt, done)
                if state == in_progress:
                    return [*path[path.index(nxt) :], nxt]
                if state == unvisited:
                    color[nxt] = in_progress
                    path.append(nxt)
                    iters.append(iter(sorted(edges[nxt])))
                    advanced = True
                    break
            if not advanced:
                color[path.pop()] = done
                iters.pop()
    return None


def main(argv: list[str]) -> int:
    """Print the fact view `argv` selects; see the module docstring.

    Args:
        argv: The command-line arguments, without the program name.

    Returns:
        The process exit code: 0 with the facts on stdout; 1 when `--check`
        finds a retained-edge cycle or a lockstep drift (the report is on
        stdout); 2 when the workspace cannot be certified, or in
        `--release-plan` mode when the workspace refusal is a cyclic release
        graph (the refusal message is on stderr); 3 in `--release-plan` mode
        when the classification stream does not match the static plan.

    """
    parser = argparse.ArgumentParser(
        description="The static publication plan: Cargo eligibility, withheld "
        "membership, and resolution membership in one authority."
    )
    parser.add_argument(
        "--manifest-path",
        type=Path,
        default=REPO_ROOT / MANIFEST_REL,
        help="workspace manifest (default: the repo manifest beside this script)",
    )
    parser.add_argument(
        "--locked",
        action="store_true",
        help="pin the membership metadata read to the tree's own lockfile",
    )
    group = parser.add_mutually_exclusive_group()
    group.add_argument("--eligible", action="store_true", help="members cargo could upload")
    group.add_argument(
        "--check",
        action="store_true",
        help="report a retained-edge cycle or lockstep drift (exit 1 on a finding)",
    )
    group.add_argument(
        "--release-plan",
        action="store_true",
        help="read '<live|pending> <member>' classification lines on stdin, "
        "emit the live release projection as JSON",
    )
    args = parser.parse_args(argv)

    try:
        plan = load_plan(args.manifest_path, locked=args.locked)
    except PublicationRefusal as exc:
        print(f"publication-plan: {exc}", file=sys.stderr)
        return 2

    if args.check:
        checked = check_plan(plan)
        print(checked.report)
        return checked.exit_code

    if args.release_plan:
        try:
            projection = live_plan_from_classification(plan, sys.stdin.read().splitlines())
        except PublicationRefusal as exc:
            print(f"publication-plan: {exc}", file=sys.stderr)
            return 2
        except ClassificationError as exc:
            print(f"publication-plan: {exc}", file=sys.stderr)
            return 3
        print(json.dumps(projection.to_json(), sort_keys=True, indent=2))
        return 0

    names = sorted(plan.eligible)
    if names:
        print("\n".join(names))
    return 0


if __name__ == "__main__":
    sys.exit(main(sys.argv[1:]))
