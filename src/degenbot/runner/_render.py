"""Display rendering for the driver's revert and diagnostic output.

Private leaf module (underscore name): the render view records and the pure
renderers over them. :func:`render_outcome` is the one entry a drained batch
reaches and :class:`MergedOutcome` is the record it renders — the exact fold
over one batch's outcome records, so a renderer reads a typed view instead of
the dispatch leaf's internals. Nothing here calls the Rust core — the
FFI-typed imports are type/enum identity only (``PoolKind``, ``AssemblyVerdict``,
``SimulateVerdict``).

The renderers read policy as VALUES: :class:`DisplayPolicy` carries the
config-derived display terms (the live-armed disposition, the sim-failure
tripwire's arm state and ignore set), resolved once at the consumption
boundary, so no renderer reads the process verdict.
"""

from __future__ import annotations

import dataclasses
import json
import sys
from typing import TYPE_CHECKING, Any

from degenbot.dispatch import (
    AssemblyVerdict,
    CandidateId,
    SimulateVerdict,
    candidate_id_from_mapping,
)
from degenbot.exceptions import DegenbotValueError
from degenbot.logging import logger as bot_logger
from degenbot.pathfinding import FAMILY_TAG_TO_POOL_KIND, POOL_KIND_LABEL, PoolKind

if TYPE_CHECKING:
    from degenbot.diagnostics import FailureAction
    from degenbot.dispatch import Dispatcher
    from degenbot.runner.config import ArbitrageConfig

# Cap on per-batch `[sim-fail]` lines emitted by the renderer. A thin-margin
# revert storm can otherwise flood the log during a stalled head.
_SIM_FAIL_RENDER_CAP = 25

# Sentinel for `hop_fields`' strict-read mode (distinct from any field value,
# including None).
_UNSET: Any = object()

# The ABSENT spelling: what a figure the record does not carry renders as. A
# missing key and an explicit `None` are one fact (`dict.get` cannot tell them
# apart, and neither may a renderer), so both render `unset` — while an explicit
# empty list, empty string, or zero is a MEASURED value and renders as itself.
_UNSET_TEXT = "unset"

# The hop ``family`` string → the FFI PoolKind taxonomy (the V2/V3/V4 axis —
# NOT the PoolFamily invariant axis). Hop dicts are core-produced, so this is
# the INTERNAL family tag spelling (`v2`/`v3`/...), minted from the core's
# exported tag list (degenbot.pathfinding) rather than re-declared: the ONE
# conversion for the render seam; consumers compare members.
_FAMILY_TO_POOL_KIND = FAMILY_TAG_TO_POOL_KIND

# Render labels for PoolKind members (the pyclass str() spells "PoolKind.V2";
# operator-facing text keeps the bare version spelling). This is the DISPLAY
# casing, minted from the core's exported label list — every version-label
# reader renders from it (these lines, the operator wire's value set, and the
# snapshot load line).
_POOL_KIND_LABEL = POOL_KIND_LABEL


def _family_label(family: Any) -> str:
    """Render one HopFields family: the PoolKind label, or the lenient default.

    Returns:
        The PoolKind label for a taxonomy member, else the ``str()`` of the
        value.

    """
    if isinstance(family, PoolKind):
        return _POOL_KIND_LABEL[family]
    return str(family)


@dataclasses.dataclass(frozen=True, slots=True)
class _RenderCandidate:
    """The display-fold view of one gas-profitable Batch outcome record.

    The renderers read ``path_id``/``gross_profit``/``net_profit``/
    ``gas_used``/``priority_fee`` off a submit candidate; the record's typed
    ``SimReceipt`` projects onto exactly that surface (the calldata/encoding
    lives in the core now — a rendered candidate is no longer an encodable
    payload).
    """

    candidate: CandidateId
    gross_profit: int
    net_profit: int
    gas_used: int
    priority_fee: int

    @property
    def path_id(self) -> int:
        """The candidate's solver path (the pre-target half)."""
        return self.candidate.path_id

    @property
    def deployment_id(self) -> int:
        """The deployment that executed this candidate."""
        return self.candidate.deployment_id


def _assembly_disposition(rec: Any) -> str | None:
    """Classify one record's assembly verdict for the render fold.

    Returns:
        ``"suppressed"`` for a suppression skip, ``"skip"`` for the other
        pre-assembly skips (after their display-only ``[sim-none]`` log), or
        ``None`` when the record is an assembled row.

    Raises:
        DegenbotValueError: When a record carries an assembly verdict this
            renderer has no arm for (wire/vocabulary drift).

    """
    match rec.assembly:
        case AssemblyVerdict.SkipEmptyHops:
            bot_logger.debug(f"[sim-none] path={rec.candidate_id.path_id}: empty hop_outputs")
            return "skip"
        case AssemblyVerdict.SkipResolveMiss:
            # A solved path the assembler could not encode leaves the batch
            # here: either a hop family with no command-stream encoder arm
            # (Solidly/Balancer/Curve can never be assembled) or a pool
            # de-registered between solve and dispatch. The record's own label
            # names the class and the path id names the victim, so a family no
            # encoder arm can carry leaves a rendered outcome instead of
            # dropping out of the batch fold.
            bot_logger.debug(
                f"[sim-none] path={rec.candidate_id.path_id}: "
                f"{rec.assembly_label} (no path_info — a hop family with "
                "no command-stream encoder arm, or a pool de-registered "
                "between solve and dispatch)"
            )
            return "skip"
        case (
            AssemblyVerdict.SkipPayloadServed
            | AssemblyVerdict.SkipThinMargin
            | AssemblyVerdict.SkipDivergentPool
            | AssemblyVerdict.SkipFeeOnTransfer
        ):
            return "skip"
        case AssemblyVerdict.SkipSuppressed:
            return "suppressed"
        case AssemblyVerdict.SkipOverCap | AssemblyVerdict.SkipStale:
            # The cap and pre-selection staleness drops are typed records now:
            # name them so an operator can tell an empty solve from a cap ate
            # the rows or every row was stale.
            bot_logger.debug(f"[sim-none] path={rec.candidate_id.path_id}: {rec.assembly_label}")
            return "skip"
        case AssemblyVerdict.Assembled:
            return None
        case unknown:
            raise DegenbotValueError(
                message=(
                    f"Unhandled assembly verdict {unknown!r} for path {rec.candidate_id.path_id}"
                )
            )


@dataclasses.dataclass(frozen=True, slots=True)
class MergedOutcome:
    """The named sim/submit render view over one drained batch.

    The view is an exact FOLD over the batch's Batch outcome records
    (:meth:`from_records`) — the renderers read the folded counters directly
    (the ``[sim]``/``[profit]``/``[sim-fail]`` contract) instead of re-tallying
    on every property access. Falsy when empty: the drain skips render+submit
    bookkeeping on falsy outcomes.
    """

    gas_profitable: list[_RenderCandidate]
    gas_unprofitable: list[_RenderCandidate]
    exception_count: int
    fail_count: int
    candidate_count: int
    suppressed_count: int
    fail_buckets: dict[str, int]
    failures: list[dict[str, Any]]
    path_infos: dict[int, dict[str, Any]]

    @property
    def gas_unprofitable_count(self) -> int:
        """Count valid executions whose net profit did not clear the gas floor."""
        return len(self.gas_unprofitable)

    def __bool__(self) -> bool:
        """Report whether the batch carried anything the renderers print.

        Returns:
            Whether the outcome is worth a render pass.

        """
        return bool(
            self.gas_profitable
            or self.failures
            or self.gas_unprofitable_count
            or self.candidate_count
        )

    @classmethod
    def from_records(cls, records: Any) -> MergedOutcome:
        """Fold one drained batch's Batch outcome records into the render view.

        Every counter is a FOLD over the records (never a stored field); the
        failure rows and ``path_infos`` decode through the seam's one
        serializers (``FailureDetail.record()`` / ``path_info_dict()``), so the
        pool-key derivation and threshold categorization the renderers display
        are Rust-owned end to end. The pre-assembly skip verdicts that name
        themselves carry their display-only ``[sim-none]`` log here.

        Args:
            records: The batch's Batch outcome records.

        Returns:
            The merged render view for the batch.

        """
        gas_profitable: list[_RenderCandidate] = []
        gas_unprofitable: list[_RenderCandidate] = []
        exception_count = 0
        fail_count = 0
        fail_buckets: dict[str, int] = {}
        failures: list[dict[str, Any]] = []
        path_infos: dict[int, dict[str, Any]] = {}
        suppressed = 0
        for rec in records:
            match _assembly_disposition(rec):
                case "suppressed":
                    suppressed += 1
                    continue
                case "skip":
                    continue
                case None:
                    pass
            # Assembled: the display context + the sim verdict fold.
            path_infos[rec.candidate_id.path_id] = rec.path_info_dict()
            match rec.simulate:
                case SimulateVerdict.Profitable(receipt=receipt):
                    gas_profitable.append(
                        _RenderCandidate(
                            candidate=_candidate_of(rec),
                            gross_profit=int(receipt.gross_profit),
                            net_profit=int(receipt.net_profit),
                            gas_used=receipt.gas_used,
                            priority_fee=receipt.priority_fee,
                        )
                    )
                case SimulateVerdict.GasUnprofitable(receipt=receipt):
                    gas_unprofitable.append(
                        _RenderCandidate(
                            candidate=_candidate_of(rec),
                            gross_profit=int(receipt.gross_profit),
                            net_profit=int(receipt.net_profit),
                            gas_used=receipt.gas_used,
                            priority_fee=receipt.priority_fee,
                        )
                    )
                case SimulateVerdict.Failed(detail=detail):
                    fail_count += 1
                    record = detail.record()
                    failures.append(record)
                    bucket = record["bucket"]
                    fail_buckets[bucket] = fail_buckets.get(bucket, 0) + 1
                case SimulateVerdict.Exception():
                    exception_count += 1
                case _:
                    # Post-assembly drop (the solve-snapshot staleness gate /
                    # the per-batch cap) — the same drain-invisible drop the
                    # pre-cut-over outcome applied.
                    path_infos.pop(rec.candidate_id.path_id, None)
        return cls(
            gas_profitable=gas_profitable,
            gas_unprofitable=gas_unprofitable,
            exception_count=exception_count,
            fail_count=fail_count,
            candidate_count=(
                len(gas_profitable) + len(gas_unprofitable) + fail_count + exception_count
            ),
            suppressed_count=suppressed,
            fail_buckets=fail_buckets,
            failures=failures,
            path_infos=path_infos,
        )


@dataclasses.dataclass(frozen=True)
class DisplayPolicy:
    """The config-derived display policy one batch drain renders from.

    Resolved ONCE at the consumption boundary (:meth:`from_cfg`), so the
    renderers and the silent-veto FSM read values rather than the process
    verdict.
    """

    #: Whether this session carries a live signing surface (a dry-run or
    #: executor-code-injection session submits nothing by construction).
    live: bool
    #: The sim-failure tripwire's arm state (``simulation.sim_exit_on_fail``).
    sim_exit_on_fail: bool
    #: The tripwire's per-bucket ignore set (``simulation.exit_ignore_buckets``).
    exit_ignore_buckets: str

    @classmethod
    def from_cfg(cls, cfg: ArbitrageConfig) -> DisplayPolicy:
        """Resolve the render policy from the typed config.

        Args:
            cfg: The session's typed config.

        Returns:
            The resolved display policy.

        """
        return cls(
            live=not cfg.dry_run and not cfg.inject_executor_code,
            sim_exit_on_fail=cfg.sim_exit_on_fail,
            exit_ignore_buckets=cfg.sim_exit_ignore_buckets,
        )

    def vetoed(self, outcome: MergedOutcome, submitted_count: int) -> bool:
        """Whether this batch is a fully-vetoed live batch (the smoke FSM input).

        A live-armed session whose candidates clear the sim gates but whose
        every dispatch batch ends in skips is running a configuration veto (the
        class the retired injection-flag divergence was the sharpest instance
        of).

        Args:
            outcome: The batch's render view.
            submitted_count: How many of the batch's candidates were submitted.

        Returns:
            ``True`` when the batch carries gate-clearing candidates and no
            submission.

        """
        return self.live and bool(outcome.gas_profitable) and submitted_count == 0


@dataclasses.dataclass(frozen=True, slots=True)
class HopFields:
    """The typed view of one plain-dict hop (the ``outcome.path_infos`` shape).

    The ONE home for the family-conditional field names: V2/V3 hops carry
    ``pool_address``/``token0_address``/``token1_address``, V4 hops carry
    ``pool_id_hex``/``currency0_address``/``currency1_address`` (plus the
    pool manager + tick spacing) — the render consumers read the named
    fields instead of re-branching on the dict keys.
    """

    family: PoolKind | Any
    # V2/V3 pool_address | V4 pool_id_hex.
    pool_ref: str
    # token0_address | currency0_address.
    token0: str
    # token1_address | currency1_address.
    token1: str
    fee: int
    zfo: bool
    # V4-only fields (None on the V2/V3 variants).
    pool_manager: str | None = None
    tick_spacing: int | None = None


def hop_fields(hop: dict[str, Any], *, default: Any = _UNSET) -> HopFields:
    """Read one plain-dict hop into the typed :class:`HopFields` view.

    The wire ``family`` string converts to the FFI PoolKind taxonomy at this
    ONE point; consumers compare members. With ``default`` the read is lenient
    (``dict.get`` semantics, every field falling back to that value) — the
    failure-fixture dump renders malformed hops instead of raising on them.

    Returns:
        The typed hop-fields view.

    Raises:
        ValueError: On a family string outside the PoolKind taxonomy in strict
            mode — an unknown render-seam family is loud, never silently
            branched.

    """

    def get(key: str) -> Any:
        return hop[key] if default is _UNSET else hop.get(key, default)

    family = get("family")
    kind = _FAMILY_TO_POOL_KIND.get(family) if isinstance(family, str) else None
    if kind is None:
        if default is _UNSET:
            msg = f"Unsupported hop family: {family!r}"
            raise ValueError(msg)
        # Lenient read (the failure-fixture dump): an unknown family keeps the
        # caller's default and takes the V4-field branch, as before.
        kind = family

    if isinstance(kind, PoolKind) and kind in {PoolKind.V2, PoolKind.V3}:
        return HopFields(
            family=kind,
            pool_ref=get("pool_address"),
            token0=get("token0_address"),
            token1=get("token1_address"),
            fee=get("fee"),
            zfo=get("zfo"),
        )

    return HopFields(
        family=kind,
        pool_ref=get("pool_id_hex"),
        token0=get("currency0_address"),
        token1=get("currency1_address"),
        fee=get("fee"),
        zfo=get("zfo"),
        pool_manager=get("pool_manager_address"),
        tick_spacing=get("tick_spacing"),
    )


def render_outcome(
    outcome: MergedOutcome,
    *,
    dispatcher: Dispatcher,
    current_block: int,
    policy: DisplayPolicy,
) -> None:
    """Render the display-only view over one drained batch (``stays-python``).

    Args:
        outcome: The batch's render view.
        dispatcher: The dispatch state (the fee-on-transfer token surface).
        current_block: The block the render is stamped with.
        policy: The resolved display policy.

    """
    _render_sim_summary(outcome)
    _render_sim_failures(
        outcome,
        current_block=current_block,
        sim_exit_on_fail=policy.sim_exit_on_fail,
        exit_ignore_buckets=policy.exit_ignore_buckets,
    )
    _render_fot_tokens(dispatcher, current_block)
    _render_profit_logs(outcome)


def _hop_token_summary(hops: list[dict[str, Any]] | tuple[dict[str, Any], ...]) -> str:
    """One-line summary of hop input→output tokens for sim-fail diagnostics.

    Reads plain dicts (the ``outcome.path_infos`` render shape).

    Returns:
        The space-joined per-hop token summaries.

    """
    parts: list[str] = []

    for h in hops:
        hf = hop_fields(h)

        parts.append(f"{hf.token0}→{hf.token1}{'↗' if hf.zfo else '↘'}")

    return " ".join(parts)


def _render_sim_summary(outcome: MergedOutcome) -> None:
    """Render the ``[sim]`` line from the folded batch outcome.

    Emits ``[sim] N candidates: X ok (Y profitable, Z below threshold), W failed,
    V exceptions …`` and appends the suppressed drop count when non-zero.
    """
    profitable = outcome.gas_profitable

    best_net = max((c.net_profit for c in profitable), default=0)

    breakdown = format_failure_breakdown(outcome.fail_buckets)

    sim_ok = len(profitable) + outcome.gas_unprofitable_count

    extra = ""

    if outcome.suppressed_count:
        extra = f" — suppressed={outcome.suppressed_count}"

    # Sim-ready timestamp: the render fires the instant the merged outcome is
    # consumed — pairing this with the block header time (pump.block INFO ts)
    # gives the B-arm first-submit-proxy latency for the inline stance.
    import time as _time

    bot_logger.info(
        f"[sim] ready_ms={_time.time():.3f} {outcome.candidate_count} candidates: "
        f"{sim_ok} ok ({len(profitable)} profitable, "
        f"{outcome.gas_unprofitable_count} below threshold), "
        f"{outcome.fail_count} failed, {outcome.exception_count} exceptions"
        f"{f' — best net={best_net // 10**9}gwei' if profitable else ''}"
        f"{f' — by reason: {breakdown}' if breakdown else ''}"
        f"{extra}",
    )


def _render_profit_logs(outcome: MergedOutcome) -> None:
    """Render per-path successful simulation receipts."""
    for cand in outcome.gas_unprofitable:
        path_info = outcome.path_infos.get(cand.path_id)
        hops = _hop_token_summary(path_info["hops"]) if path_info is not None else ""
        bot_logger.info(
            f"[sim-ok] path={cand.path_id} "
            f"type={path_info['path_type'] if path_info else '?'} "
            f"gross={cand.gross_profit} net={cand.net_profit} "
            f"gas={cand.gas_used} hops={hops}"
        )
    for cand in outcome.gas_profitable:
        path_info = outcome.path_infos.get(cand.path_id)

        hop_details = []

        if path_info is not None:
            for i, h in enumerate(path_info["hops"]):
                hf = hop_fields(h)

                if hf.family == PoolKind.V4:
                    hop_details.append(
                        f"  hop[{i}] V4 pm={hf.pool_manager} "
                        f"pid={hf.pool_ref} "
                        f"c0={hf.token0} c1={hf.token1} "
                        f"fee={hf.fee} ts={hf.tick_spacing} zfo={hf.zfo}",
                    )

                else:
                    hop_details.append(
                        f"  hop[{i}] {_family_label(hf.family)} addr={hf.pool_ref} "
                        f"t0={hf.token0} t1={hf.token1} "
                        f"fee={hf.fee} zfo={hf.zfo}",
                    )

        hops_str = "\n".join(hop_details)

        bot_logger.info(
            f"[profit] path={cand.path_id} "
            f"{path_info['path_type'] if path_info else '?'} "
            f"gross={cand.gross_profit / 1e18:.6f}ETH ({cand.gross_profit // 10**9}gwei) "
            f"net={cand.net_profit / 1e18:.6f}ETH ({cand.net_profit // 10**9}gwei) "
            f"gas={cand.gas_used} prio={cand.priority_fee // 10**9}gwei\n{hops_str}",
        )


def _hex_amount(value: object) -> str:
    """Render one solver amount as the ``0x``-hex the engine's dumps carry.

    ``None`` renders as ``unset``: a record that never carried the figure is
    visibly missing rather than a plausible ``0x0``.

    Returns:
        The ``0x<hex>`` amount, or ``unset`` when the record has no value.

    """
    return f"0x{value:x}" if isinstance(value, int) else _UNSET_TEXT


def _hex_amounts(values: object) -> str:
    """Render a per-hop amount list as ``[0x…, 0x…]`` (the engine's spelling).

    Returns:
        The bracketed hex list, or ``unset`` when the record has no list.

    """
    if not isinstance(values, (list, tuple)):
        return _UNSET_TEXT
    return "[" + ", ".join(f"0x{int(v):x}" for v in values) + "]"


def _stated(value: object) -> object:
    """State a record's figure, or its absence as ``unset``.

    Returns:
        `value`, or :data:`_UNSET_TEXT` when the record carries no figure.

    """
    return _UNSET_TEXT if value is None else value


def _stated_list(value: object) -> object:
    """State a record's list, or its absence as ``unset``.

    Returns:
        `value` when it is a list or tuple, else :data:`_UNSET_TEXT` — a
        non-list is not a measured list, so it renders absence rather than an
        empty one.

    """
    return value if isinstance(value, (list, tuple)) else _UNSET_TEXT


def _stated_count(value: object) -> object:
    """Count a present list's rows, else state the absence.

    Returns:
        The count, or :data:`_UNSET_TEXT` when the record carries no list.

    """
    return len(value) if isinstance(value, (list, tuple)) else _UNSET_TEXT


def _rows(value: object) -> list[Any] | tuple[Any, ...]:
    """Read a record's rows, iterating nothing when it carries none.

    Iteration is not a measurement: the count rendered beside it states the
    absence, so an absent capture iterates nothing instead of a silent empty.

    Returns:
        The record's list, or an empty tuple when it carries none.

    """
    return value if isinstance(value, (list, tuple)) else ()


def _revert_prefix(value: object) -> str:
    """Render the leading bytes of a revert-data hex string, or `unset`.

    Returns:
        The first ten characters of a present hex string followed by an
        ellipsis, or :data:`_UNSET_TEXT` when the record carries no revert
        data.

    """
    return f"{value[:10]}…" if isinstance(value, str) else _UNSET_TEXT


def _candidate_of(rec: Any) -> CandidateId:
    """Project one batch outcome record's composite candidate identity.

    The record exposes it as ONE value (``candidate_id`` — a path plus the
    deployment that executed it); the render view carries that same value, never
    a bare path id.

    Args:
        rec: One drained Batch outcome record.

    Returns:
        The candidate identity the record carries.

    """
    return CandidateId(
        path_id=rec.candidate_id.path_id,
        deployment_id=rec.candidate_id.deployment_id,
    )


def _dump_failure_fixture(
    rec: dict[str, Any],
    path_info: dict[str, Any] | None,
    current_block: int,
) -> None:
    """Dump the full hop detail for a failing candidate — the sim-failure trap."""
    path_id = candidate_id_from_mapping(rec["candidate"]).path_id

    captured = rec.get("captured_swaps")

    hop_outputs = rec.get("hop_outputs")

    optimal_input = rec.get("optimal_input")

    bot_logger.error(
        f"[sim-fixture] path={path_id} block={current_block} "
        f"bucket={_stated(rec.get('bucket'))} fail_index={_stated(rec.get('fail_index'))} "
        f"optimal_input={_hex_amount(optimal_input)} "
        f"hop_outputs={_hex_amounts(hop_outputs)} "
        f"swaps={_stated_count(captured)} "
        f"revert={_revert_prefix(rec.get('revert_data'))}",
    )

    if path_info is None:
        bot_logger.error("[sim-fixture] (path_info missing — cannot dump hops)")

        return

    hops = path_info.get("hops")

    bot_logger.error(
        f"[sim-fixture] path_type={_stated(path_info.get('path_type'))} "
        f"hops={_stated_count(hops)} "
        f"hop_outputs={_hex_amounts(hop_outputs)}",
    )

    for i, h in enumerate(_rows(hops)):
        hf = hop_fields(h, default="?")

        if isinstance(hf.family, PoolKind) and hf.family in {PoolKind.V2, PoolKind.V3}:
            bot_logger.error(
                f"[sim-fixture] hop[{i}] {_family_label(hf.family)} pool={hf.pool_ref} "
                f"t0={hf.token0} t1={hf.token1} fee={hf.fee} zfo={hf.zfo}",
            )

        else:  # V4
            bot_logger.error(
                f"[sim-fixture] hop[{i}] V4 pool_manager={hf.pool_manager} "
                f"pool_id={hf.pool_ref} "
                f"c0={hf.token0} c1={hf.token1} fee={hf.fee} "
                f"tick_spacing={hf.tick_spacing} zfo={hf.zfo}",
            )

    for j, s in enumerate(_rows(captured)):
        bot_logger.error(
            f"[sim-fixture] captured[{j}] family={s.get('family')} "
            f"emitter={s.get('emitter')} amount0={s.get('amount0')} "
            f"amount1={s.get('amount1')} sqrt_price={s.get('sqrt_price_x96')} "
            f"liquidity={s.get('liquidity')} tick={s.get('tick')}",
        )


def _render_sim_failures(
    outcome: MergedOutcome,
    *,
    current_block: int,
    sim_exit_on_fail: bool,
    exit_ignore_buckets: str,
    sim_failure_action: FailureAction | None = None,
) -> None:
    """Render one ``[sim-fail]`` + one ``[sim-diag]`` line per reverted or failed candidate (D3).

    Capped at :data:`_SIM_FAIL_RENDER_CAP` records.

    ``sim_exit_on_fail`` and ``exit_ignore_buckets`` are the resolved
    ``simulation.*`` values the caller threads down: the tripwire never reads
    the process verdict, so the arm/disarm decision is a value at the
    consumption boundary rather than an ambient reach. ``sim_failure_action`` is
    a test-only injection seam: the production caller leaves it ``None``, so the
    trap consults the Rust policy matrix at trap time.

    When the operator has armed the sim-failure trap
    (``simulation.sim_exit_on_fail``), dump the full hop-detail for the FIRST
    failing record and then follow the ``sim_failure`` bucket's action —
    ``sys.exit(3)`` under an ``exit`` policy. The trap exists to capture a
    mainnet fixture to pin a byte-exact calc test.
    """
    failures = outcome.failures
    if not failures:
        return

    cap = _SIM_FAIL_RENDER_CAP
    path_infos = outcome.path_infos
    for rec in failures[:cap]:
        _render_one_failure(rec, path_infos, current_block)

    _enforce_sim_failure_policy(
        failures,
        path_infos,
        current_block,
        sim_exit_on_fail=sim_exit_on_fail,
        exit_ignore_buckets=exit_ignore_buckets,
        sim_failure_action=sim_failure_action,
    )

    overflow = len(failures) - cap
    if overflow > 0:
        bot_logger.info(f"[sim-fail] … (+{overflow} more)")


def _render_one_failure(
    rec: dict[str, Any],
    path_infos: dict[int, dict[str, Any]],
    current_block: int,
) -> None:
    """Render the always-on ``[sim-fail]`` + ``[sim-diag]`` pair for one record."""
    path_id = candidate_id_from_mapping(rec["candidate"]).path_id
    bucket = rec["bucket"]
    fail_idx = rec["fail_index"]
    revert_hex = rec["revert_data"]
    path_info = path_infos.get(path_id)
    path_type = path_info["path_type"] if path_info is not None else "?"
    hops = _hop_token_summary(path_info["hops"]) if path_info is not None else "(path_info missing)"
    rf = rec.get("reverting_frame")
    swaps = rec.get("captured_swaps")
    if rf is not None:
        revert_line = (
            f"revert@depth={rf['depth']} target={rf['target']} "
            f"sel={rf['selector']} label={rf['label']} "
            f"kind={_stated(rf.get('outcome_kind'))} "
            f"gas={_stated(rf.get('gas_used'))} "
            f"swaps_before={_stated_count(swaps)} revert={rf['revert_data']}"
        )
    else:
        revert_line = f"fail_idx={fail_idx} revert={revert_hex}"
    bot_logger.info(
        f"[sim-fail] path={path_id} type={path_type} bucket={bucket} {revert_line} hops={hops}",
    )
    _render_failure_debug(rec, path_id)
    bot_logger.debug(
        format_sim_diag_line(
            rec,
            candidate=CandidateId(
                path_id=path_id,
                deployment_id=rec["candidate"]["deployment_id"],
            ),
            path_type=path_type,
            window=SimDiagWindow(solve_block=current_block, block=current_block, age=0),
        )
    )


def _render_failure_debug(rec: dict[str, Any], path_id: int) -> None:
    """Render the per-failure debug detail lines (trace, log counts, swaps).

    Every line states the figure it read: an absent `call_trace` /
    `reverted_swaps` renders `unset` and an explicit empty one renders `0`, so
    "the capture collected nothing" never reads as "the capture was never asked".
    The `[sim-logfull]` line stays gated on `log_hook_firings` being present —
    that gate IS the presence discriminator, not a default.
    """
    ct = rec.get("call_trace")
    if isinstance(ct, (list, tuple)) and ct:
        # 2026-08-22 audit: per-failure detail rides at debug; the [sim-fail]
        # bucket summary above is the operator-grade line.
        bot_logger.debug(f"[sim-trace] path={path_id} frames={';'.join(str(x) for x in ct)}")
    else:
        bot_logger.debug(f"[sim-trace] path={path_id} frames={_stated_count(ct)}")

    if rec.get("log_hook_firings") is not None:
        bot_logger.debug(
            f"[sim-logfull] path={path_id} log_full={rec.get('log_hook_firings')} "
            f"captured={_stated_count(rec.get('captured_swaps'))} "
            f"reverted={_stated_count(rec.get('reverted_swaps'))} "
            "(dropped if log_full>captured+reverted)"
        )

    _render_reverted_swaps(rec, path_id)


def _render_reverted_swaps(rec: dict[str, Any], path_id: int) -> None:
    """Render the debug line counting (and naming) swaps reverted in the sim.

    The line always renders: `n=unset` states that the capture never classified
    reverted swaps, `n=0` that it classified and found none — silence used to
    mean both at once.
    """
    rs = rec.get("reverted_swaps")
    brief = ";".join(
        f"{s.get('family')}:{str(s.get('emitter'))[0:10]}:a0={s.get('amount0')}:a1={s.get('amount1')}"
        for s in _rows(rs)
    )
    line = f"[sim-revswaps] path={path_id} n={_stated_count(rs)}"
    bot_logger.debug(f"{line} {brief}" if brief else line)


def _enforce_sim_failure_policy(  # ruff:ignore[too-many-arguments]
    failures: list[dict[str, Any]],
    path_infos: dict[int, dict[str, Any]],
    current_block: int,
    *,
    sim_exit_on_fail: bool,
    exit_ignore_buckets: str,
    sim_failure_action: FailureAction | None = None,
) -> None:
    """Apply the sim-failure tripwire over one failure batch."""
    if not sim_exit_on_fail:
        return
    # Fail HARD and LOUD: ANY un-ignored failure bucket reaches the bot's
    # stop decision below (ADR-021 — detect/classify/stop loudly, never mask).
    # There is NO default ignore set; the operator OPT-IN dumbs the tripwire
    # down per-bucket through the declared `simulation.exit_ignore_buckets`
    # key, so the file layer narrows the trap as readily as the environment.
    ignore = {bucket.strip() for bucket in exit_ignore_buckets.split(",") if bucket.strip()}
    trap_failures = [f for f in failures if f.get("bucket") not in ignore]
    if not trap_failures:
        return
    first = trap_failures[0]
    _dump_failure_fixture(
        first,
        path_infos.get(candidate_id_from_mapping(first["candidate"]).path_id),
        current_block,
    )
    # ADR-040: the PER-BUCKET policy decides what happens next — the
    # Rust core owns the closed bucket matrix (single source of truth);
    # Python only consults it. A sim failure's effective action is the
    # `sim_failure` bucket's (reason sub-split lands at the sim seam).
    from degenbot.diagnostics import FailureAction
    from degenbot.diagnostics import failure_action as _policy

    # The resolved action rides the injection seam when the caller handed it
    # down; the default consults the Rust policy matrix at trap time.
    action = sim_failure_action if sim_failure_action is not None else _policy("sim_failure", None)
    if action == FailureAction.EXIT:
        bot_logger.error(
            f"[sim-trap] exiting on first sim failure at block={current_block} "
            f"(failure_policy sim_failure bucket action=exit) "
            f"— see [sim-fixture] above",
        )
        for h in bot_logger.handlers:
            h.flush()
        sys.exit(3)
    else:
        bot_logger.error(
            f"[sim-trap] {len(trap_failures)} sim failure(s) at block={current_block} "
            f"(failure_policy sim_failure action={action}) — continuing; "
            f"failures surface via OTel (degenbot.errors{{kind=sim_failure}}). "
            f"See [sim-fixture] above.",
        )


def _render_fot_tokens(dispatcher: Dispatcher, current_block: int) -> None:
    """Render one ``[fot]`` line per confirmed fee-on-transfer token."""
    fot_tokens = dispatcher.fot_tokens(current_block)

    for token in fot_tokens:
        bot_logger.info(f"[fot] confirmed fee-on-transfer token: {token}")

    if fot_tokens:
        bot_logger.debug(f"[fot] total dropped (lifetime): {dispatcher.total_fot_dropped}")


def format_failure_breakdown(buckets: dict[str, int]) -> str:
    """Render a ``name=count`` breakdown, highest count first (name breaks ties).

    Returns:
        ``"name=count name=count…"`` ordered by descending count, or ``""`` for
        an empty tally so the caller can skip the suffix when no failures were
        classified.

    """
    if not buckets:
        return ""

    ordered = sorted(buckets.items(), key=lambda kv: (-kv[1], kv[0]))

    return " ".join(f"{name}={count}" for name, count in ordered)


@dataclasses.dataclass(frozen=True)
class SimDiagWindow:
    """Block-clock context for a ``[sim-diag]`` line."""

    solve_block: int
    block: int
    age: int


def format_sim_diag_line(
    failure: dict[str, object],
    *,
    candidate: CandidateId,
    path_type: str,
    window: SimDiagWindow,
) -> str:
    """Render one always-on ``[sim-diag]`` JSON line per reverted candidate.

    Compares the inspector's captured swap amounts (the ACTUAL amounts the
    in-process EVM emitted) against the solver's reported ``hop_outputs`` (the
    EXPECTED amounts). No ``fetch_onchain``, no ``recompute`` — the captured
    swaps ARE the ground truth (proven byte-exact against mainnet receipts by
    the ``swap_capture_correctness`` probe).

    The line is one compact, machine-parseable JSON object (``json.loads`` on
    the text after the ``[sim-diag] `` prefix) carrying ``candidate`` (the path
    and deployment that executed it), ``path_type``, ``solve_block``, ``block``,
    ``age``, ``revert_info`` (the reverting-frame label — the
    ``failure["bucket"]``), ``optimal_input`` (the solver's expected input),
    ``hop_outputs`` (the solver's expected per-hop outputs), and
    ``captured_swaps`` (the inspector-captured actual per-swap amounts). The
    expected-vs-actual gap between ``hop_outputs[i]`` and the i-th captured
    swap's output amount is the SolverCalc / Encoding / Unknown verdict's
    basis. Every figure STATES its measurement: a key the record does not carry
    (or carries as ``None``) renders ``"unset"``, while an explicit empty list
    renders ``[]`` — "the solver reported nothing" is never spelled as "the
    solver reported zero". Never raises — a malformed failure emits a
    best-effort line with the fields it has, so emission never blocks the
    revert path.

    Returns:
        The full ``[sim-diag] ``-prefixed JSON line string.

    """
    payload = {
        "candidate": {
            "path_id": candidate.path_id,
            "deployment_id": candidate.deployment_id,
        },
        "path_type": path_type,
        "solve_block": window.solve_block,
        "block": window.block,
        "age": window.age,
        "revert_info": _stated(failure.get("bucket")),
        "optimal_input": _stated(failure.get("optimal_input")),
        "hop_outputs": _stated_list(failure.get("hop_outputs")),
        "captured_swaps": _stated_list(failure.get("captured_swaps")),
    }

    return "[sim-diag] " + json.dumps(payload, default=str, separators=(",", ":"))
