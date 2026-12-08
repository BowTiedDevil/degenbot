"""SIMPIPE2 T3 acceptance — payload entries degrade to render+submit-only.

Revision: the payload arm routes through the SAME sim seam the FFI
batch uses — :func:`merge_payload_results` (Rust) — so the mutual-exclusion
pool keys (``derive_path_pools`` over the engine's typed hops) and the net
profitability threshold (the Rust-owned ``MIN_PROFIT_NET``) are evaluated
exactly once, Rust-side, for BOTH entry arms. Python only renders/stitches
the returned record rows.

The contract::

- per-entry presence decides: payload entries NEVER enter the FFI sim batch;
- a payload success yields a ``SubmitCandidate`` built by the Rust
  ``join_sim_result`` FFI join (net/gas/calldata/access-list parity with
  the FFI batch rows — NEW: byte-identical ``path_pools`` too, asserted
  through both entry points below, including the Dispatcher blocking
  semantics the mutual-exclusion guard reads);
- a payload ``failure`` surfaces as a ``[sim-fail]`` record through the
  merged outcome's ``failures`` (revert detail carried through);
- a mixed batch keeps the legacy FFI path for the payload-less entries;
- two rows that would BOTH join the submit lane for one candidate are refused
  with the duplicate identity (one ``CandidateId`` is one live submit row),
  while below-floor and failing rows for that same candidate keep their
  per-row provenance.

The engine is REAL (``ArbitrageEngine`` over a shared ``Bot``) with
offline-registered V2/V4 pools and paths — no live RPC.
"""

from __future__ import annotations

import asyncio
from fractions import Fraction
from typing import Any

import pytest

from degenbot.arbitrage.engine_registry import EngineRegistry
from tests.helpers.erc20_factory import make_erc20
from tests.helpers.seam import ArbitrageEngine, Bot, TxParams, merge_payload_results_py
from tests.helpers.sim_records import inline_sim_payload
from tests.helpers.v2_pool_factory import make_v2_pool
from tests.helpers.v4_pool_factory import make_v4_pool

EXECUTOR = "0x690B9A9E9aa1C9dB991C7721a92d351Db4FaC990"
V4_POOL_MANAGER = "0xeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeee"
# keccak(abi.encode(pool_key)) for the (USDC, WETH, 500, 10, hooks=0) key —
# the factory helper asserts the round-trip, so it must be the real id.
V4_POOL_ID = "0x4f88f7c99022eace4740c6898f59ce6a2e798a1e64ce54589720b7153eb224a7"
V2_POOL_A = "0x1100000000000000000000000000000000000000"
V2_POOL_B = "0x1200000000000000000000000000000000000000"


def _pool_key(hop: dict[str, Any]) -> str:
    """The render-dict's pool identity — the Rust derive rule's OUTPUT shape."""
    return hop["pool_id_hex"] if hop["family"] == "v4" else hop["pool_address"]


@pytest.fixture
def mixed_engine_and_paths() -> tuple[ArbitrageEngine, int, int, set[str], set[str]]:
    """A real engine + a registered V2-only path AND a V4-V2 path (offline).

    Returns ``(engine, v2_pid, v4v2_pid, v2_pools, v4v2_pools)`` where the
    pool sets are the EXPECTED mutual-exclusion keys (the checksummed V2
    addresses / the V4 pool id) the Rust ``derive_path_pools`` walk must
    produce — byte-identically — on both entry arms.
    """
    py_bot = Bot()
    weth = make_erc20(
        py_bot,
        "0xC02aaA39b223FE8D0A0e5C4f27eAD9083C756Cc2",
        chain_id=1,
        name="Wrapped Ether",
        symbol="WETH",
        decimals=18,
    )
    usdc = make_erc20(
        py_bot,
        "0xA0b86991c6218b36c1d19D4a2e9Eb0cE3606eB48",
        chain_id=1,
        name="USD Coin",
        symbol="USDC",
        decimals=6,
    )
    pool_a = make_v2_pool(
        address=V2_POOL_A,
        token0=weth,
        token1=usdc,
        factory="0x0000000000000000000000000000000000000000",
        fee_token0=Fraction(3, 1000),
        fee_token1=Fraction(3, 1000),
        reserves_token0=800 * 10**18,
        reserves_token1=1_600_000 * 10**6,
        state_block=18_000_000,
        py_bot=py_bot,
    )
    pool_b = make_v2_pool(
        address=V2_POOL_B,
        token0=usdc,
        token1=weth,
        factory="0x0000000000000000000000000000000000000000",
        fee_token0=Fraction(3, 1000),
        fee_token1=Fraction(3, 1000),
        reserves_token0=1_500_000 * 10**6,
        reserves_token1=800 * 10**18,
        state_block=18_000_000,
        py_bot=py_bot,
    )
    registry = EngineRegistry(bot=None, engine=ArbitrageEngine(py_bot=py_bot))
    registry.register_v2_pool(pool_a)
    registry.register_v2_pool(pool_b)
    v2_pid, _created = registry.register_path([(pool_a, True), (pool_b, False)])

    v4 = make_v4_pool(
        pool_id=V4_POOL_ID,
        pool_manager_address=V4_POOL_MANAGER,
        token0=usdc,
        token1=weth,
        fee=500,
        tick_spacing=10,
        hook_address="0x0000000000000000000000000000000000000000",
        sqrt_price_x96=2_198_666_895_605_149_686_863,
        tick=-76020,
        liquidity=9876543210,
        protocol_fee_zero_for_one=0,
        protocol_fee_one_for_zero=0,
        lp_fee=500000,
        state_block=18_000_000,
        py_bot=py_bot,
    )
    asyncio.run(registry.register_v4_pool(v4))
    v4v2_pid, _created2 = registry.register_path([(v4, True), (pool_a, False)])
    return (
        registry.engine,
        v2_pid,
        v4v2_pid,
        {V2_POOL_A, V2_POOL_B},  # expected V2-path pool keys
        {V4_POOL_ID, V2_POOL_A},  # expected V4-V2-path pool keys
    )


# ── the payload arm over the real seam ───────────────────────────────────


class TestPayloadSeamArms:
    """merge_payload_results_py — the Rust-owned categorization verdicts."""

    def test_submit_unprofitable_failure_arms(self, mixed_engine_and_paths) -> None:
        engine, v2_pid, v4v2_pid, _v2_pools, _v4v2_pools = mixed_engine_and_paths
        out = merge_payload_results_py(
            [
                inline_sim_payload(v2_pid),
                inline_sim_payload(v4v2_pid),
                inline_sim_payload(v2_pid, net=0),
                inline_sim_payload(
                    v2_pid,
                    failure={
                        "fail_index": 1,
                        "revert_data": "",
                        "bucket": "no-profit",
                    },
                ),
            ],
            engine,
            EXECUTOR,
        )
        # Two submits (both paths), one below-threshold, one failure row.
        assert sorted(c.candidate_id.path_id for c in out.candidates) == sorted([v2_pid, v4v2_pid])
        assert out.unprofitable_count == 1
        assert len(out.failures) == 1
        rec = out.failures[0]
        assert rec["candidate"] == {"path_id": v2_pid, "deployment_id": 1}
        # The sim's OWN bucket, carried verbatim. There is no Rust default: the
        # retired `inline-fail` named no engine producer, so it reported a
        # classification nothing ever made.
        assert rec["bucket"] == "no-profit"
        assert rec["fail_index"] == 1
        assert rec["revert_data"] == "0x"
        # Verdicts carry the Rust categorization as kind strings.
        kinds = {(v.candidate_id.path_id, v.kind) for v in out.verdicts}
        assert (v2_pid, "submit") in kinds
        assert (v4v2_pid, "submit") in kinds
        assert (v2_pid, "unprofitable") in kinds
        # path_infos render parity (the [profit] render source).
        assert out.path_infos[v2_pid]["path_type"] == "V2-V2"
        assert out.path_infos[v4v2_pid]["path_type"] == "V4-V2"

    def test_payload_floor_is_the_core_min_profit_net(self, mixed_engine_and_paths) -> None:
        """net == 1 (the core ``MIN_PROFIT_NET``) submits; net == 0 does not.

        The payload arm applies the same single floor the FFI batch arm does
        (the core ``is_gas_profitable`` predicate), so a caller cannot size
        one arm and not the other.
        """
        engine, v2_pid, _v4v2_pid, _v2_pools, _v4v2_pools = mixed_engine_and_paths
        out = merge_payload_results_py(
            [inline_sim_payload(v2_pid, net=1), inline_sim_payload(v2_pid, net=0)],
            engine,
            EXECUTOR,
        )
        assert {v.kind for v in out.verdicts} == {"submit", "unprofitable"}
        assert out.unprofitable_count == 1
        assert [c.candidate_id.path_id for c in out.candidates] == [v2_pid]

    def test_foreign_deployment_payload_is_refused(self, mixed_engine_and_paths) -> None:
        """A payload minted by another deployment never joins this lane.

        The merge's expected identity is the session's built-in deployment,
        propagated Rust-side — Python cannot pass or override it. A row that
        carries deployment 2 would otherwise be stamped with this executor and
        join its calldata into the built-in submit lane, so the crate merge
        refuses it and the refusal reaches Python as ``ValueError``.
        """
        engine, v2_pid, _v4v2_pid, _v2_pools, _v4v2_pools = mixed_engine_and_paths
        foreign = inline_sim_payload(v2_pid, deployment_id=2)
        # Mixed with a same-deployment row: the batch still aborts, so no
        # cross-target join can be committed from a partially-valid payload set.
        with pytest.raises(ValueError, match="carries deployment 2"):
            merge_payload_results_py(
                [inline_sim_payload(v2_pid), foreign],
                engine,
                EXECUTOR,
            )
        # Control: the same path at the built-in deployment merges normally.
        out = merge_payload_results_py([inline_sim_payload(v2_pid)], engine, EXECUTOR)
        assert [c.candidate_id.path_id for c in out.candidates] == [v2_pid]


# ── the failure record is STATED by the sim or the payload is refused ────


class TestPayloadFailureFactsAreStated:
    """Absence and defaults at the payload door.

    A payload row's ``failure`` slot is presence, its ``bucket`` is the sim's
    own classification and its ``revert_data`` is the bytes the sim saw — none
    of the three may be invented at the door:

    - an absent ``failure`` key used to read as success, so a failed row was
      counted as ordinary unprofitable (or submitted, when it carried a passing
      net);
    - an absent ``bucket`` defaulted to ``inline-fail``, a label no engine
      producer emits;
    - an absent ``revert_data`` defaulted to empty, printing a revert the sim
      never reported.

    An explicit ``failure: None`` stays the real success answer, and an empty
    revert spelled ``"0x"`` stays the real no-revert answer.
    """

    def test_a_failure_without_a_bucket_is_refused(self, mixed_engine_and_paths) -> None:
        engine, v2_pid, _v4v2_pid, _v2_pools, _v4v2_pools = mixed_engine_and_paths
        for defaulted in (
            {"fail_index": 1, "revert_data": ""},
            {"fail_index": 1, "revert_data": "", "bucket": None},
        ):
            with pytest.raises(ValueError, match="bucket"):
                merge_payload_results_py(
                    [inline_sim_payload(v2_pid, failure=defaulted)],
                    engine,
                    EXECUTOR,
                )

    def test_a_failure_without_its_revert_data_is_refused(self, mixed_engine_and_paths) -> None:
        engine, v2_pid, _v4v2_pid, _v2_pools, _v4v2_pools = mixed_engine_and_paths
        for defaulted in (
            {"bucket": "no-profit"},
            {"bucket": "no-profit", "revert_data": None},
        ):
            with pytest.raises(ValueError, match="revert_data"):
                merge_payload_results_py(
                    [inline_sim_payload(v2_pid, failure=defaulted)],
                    engine,
                    EXECUTOR,
                )

        # The empty revert is a real answer for an orchestration bucket: nothing
        # reached the EVM, so nothing reverted. It parses and renders as "0x".
        out = merge_payload_results_py(
            [
                inline_sim_payload(
                    v2_pid,
                    failure={"bucket": "int128-overflow", "revert_data": "0x"},
                )
            ],
            engine,
            EXECUTOR,
        )
        assert out.failures[0]["bucket"] == "int128-overflow"
        assert out.failures[0]["revert_data"] == "0x"

    def test_a_payload_that_lost_its_failure_slot_is_refused(self, mixed_engine_and_paths) -> None:
        """The row carries a PASSING net, so a door that read the absent slot as
        success would have submitted it — a sim failure entering the money path.
        """
        engine, v2_pid, _v4v2_pid, _v2_pools, _v4v2_pools = mixed_engine_and_paths
        lost = inline_sim_payload(v2_pid)
        assert lost["net_profit"] >= 1, "the row must carry a passing net"
        del lost["failure"]
        with pytest.raises(ValueError, match="missing 'failure'"):
            merge_payload_results_py([lost], engine, EXECUTOR)

        # Explicit null is the real success answer: the same row merges.
        explicit = inline_sim_payload(v2_pid)
        explicit["failure"] = None
        out = merge_payload_results_py([explicit], engine, EXECUTOR)
        assert [c.candidate_id.path_id for c in out.candidates] == [v2_pid]
        assert out.failures == []


# ── every list slot at the door is PRESENCE, and an actual list ──────────

#: The three non-list spellings every list slot refuses: a dict, a string and
#: empty bytes all iterate to nothing, so a door that accepts any iterable
#: reads malformed input as a measured-empty sequence.
_NON_LISTS = ({}, "", b"")


class TestPayloadListSlotsAreStated:
    """A list-valued payload slot is presence, and it is a list.

    ``{}``, ``''`` and ``b''`` iterate to nothing, so an iterable-accepting
    door turns malformed input into measured-empty evidence: an empty capture
    reads as "the sim saw no swap", an empty access list as "the sim warmed
    nothing", an empty trace as "the capture classified no frame". The empty
    LIST stays the real answer wherever the producer states one.
    """

    def test_a_non_list_capture_is_refused(self, mixed_engine_and_paths) -> None:
        engine, v2_pid, _v4v2_pid, _v2_pools, _v4v2_pools = mixed_engine_and_paths
        for not_a_list in _NON_LISTS:
            payload = inline_sim_payload(v2_pid)
            payload["captured_swaps"] = not_a_list
            with pytest.raises(ValueError, match="must be a list"):
                merge_payload_results_py([payload], engine, EXECUTOR)

        # Control: the empty LIST is the real "no swap captured" answer.
        payload = inline_sim_payload(v2_pid)
        out = merge_payload_results_py([payload], engine, EXECUTOR)
        assert [c.candidate_id.path_id for c in out.candidates] == [v2_pid]

    def test_a_payload_without_its_access_list_slot_is_refused(
        self, mixed_engine_and_paths
    ) -> None:
        """An absent slot would submit calldata stripped of the warm slots the
        simulation priced; an explicit null is the sim saying it warmed none."""
        engine, v2_pid, _v4v2_pid, _v2_pools, _v4v2_pools = mixed_engine_and_paths
        lost = inline_sim_payload(v2_pid)
        del lost["access_list"]
        with pytest.raises(ValueError, match="missing 'access_list'"):
            merge_payload_results_py([lost], engine, EXECUTOR)

        explicit = inline_sim_payload(v2_pid)
        explicit["access_list"] = None
        out = merge_payload_results_py([explicit], engine, EXECUTOR)
        assert [c.candidate_id.path_id for c in out.candidates] == [v2_pid]

    def test_a_non_list_access_list_is_refused(self, mixed_engine_and_paths) -> None:
        engine, v2_pid, _v4v2_pid, _v2_pools, _v4v2_pools = mixed_engine_and_paths
        for not_a_list in _NON_LISTS:
            payload = inline_sim_payload(v2_pid)
            payload["access_list"] = not_a_list
            with pytest.raises(ValueError, match="must be a list"):
                merge_payload_results_py([payload], engine, EXECUTOR)

        payload = inline_sim_payload(v2_pid)
        payload["access_list"] = []
        out = merge_payload_results_py([payload], engine, EXECUTOR)
        assert [c.candidate_id.path_id for c in out.candidates] == [v2_pid]

    def test_an_access_list_row_states_its_storage_keys(self, mixed_engine_and_paths) -> None:
        engine, v2_pid, _v4v2_pid, _v2_pools, _v4v2_pools = mixed_engine_and_paths

        def with_row(**row: Any) -> dict[str, Any]:
            payload = inline_sim_payload(v2_pid)
            payload["access_list"] = [row]
            return payload

        row_missing = {"address": EXECUTOR}
        with pytest.raises(ValueError, match="missing 'storageKeys'"):
            merge_payload_results_py([with_row(**row_missing)], engine, EXECUTOR)

        with pytest.raises(ValueError, match="is null"):
            merge_payload_results_py(
                [with_row(address=EXECUTOR, storageKeys=None)], engine, EXECUTOR
            )

        for not_a_list in _NON_LISTS:
            with pytest.raises(ValueError, match="storageKeys"):
                merge_payload_results_py(
                    [with_row(address=EXECUTOR, storageKeys=not_a_list)],
                    engine,
                    EXECUTOR,
                )

        # Control: an address-only item states the empty list and parses.
        out = merge_payload_results_py(
            [with_row(address=EXECUTOR, storageKeys=[])], engine, EXECUTOR
        )
        assert [c.candidate_id.path_id for c in out.candidates] == [v2_pid]

    def test_a_non_list_capture_diagnostic_is_refused(self, mixed_engine_and_paths) -> None:
        engine, v2_pid, _v4v2_pid, _v2_pools, _v4v2_pools = mixed_engine_and_paths
        for field in ("reverted_swaps", "call_trace"):
            for not_a_list in _NON_LISTS:
                payload = inline_sim_payload(
                    v2_pid,
                    failure={"bucket": "no-profit", "revert_data": "0x", field: not_a_list},
                )
                with pytest.raises(ValueError, match=field):
                    merge_payload_results_py([payload], engine, EXECUTOR)

        # Absence stays absence: the seam capture classifies no frames.
        out = merge_payload_results_py(
            [inline_sim_payload(v2_pid, failure={"bucket": "no-profit", "revert_data": "0x"})],
            engine,
            EXECUTOR,
        )
        assert out.failures[0]["reverted_swaps"] is None
        assert out.failures[0]["call_trace"] is None

    def test_the_two_access_list_doors_share_one_hex_rule(self, mixed_engine_and_paths) -> None:
        """The payload door and the submission door apply ONE hex rule.

        Both decode a storage key through the same function, so a spelling one
        refuses is never silently re-spelled by the other: the ``0X`` case
        spelling and a bare body are the same key, while ``0x0x…`` (which
        `trim_start_matches` used to trim into validity) and a short word are
        refused by both.
        """
        engine, v2_pid, _v4v2_pid, _v2_pools, _v4v2_pools = mixed_engine_and_paths
        body = "00" * 31 + "ab"

        def payload_door(key: str) -> None:
            payload = inline_sim_payload(v2_pid)
            payload["access_list"] = [{"address": EXECUTOR, "storageKeys": [key]}]
            merge_payload_results_py([payload], engine, EXECUTOR)

        def submission_door(key: str) -> None:
            TxParams(
                to=EXECUTOR,
                data=b"\x01",
                gas_limit=100_000,
                nonce=0,
                access_list=[{"address": EXECUTOR, "storageKeys": [key]}],
            )

        for accepted in (f"0x{body}", body, f"0X{body}"):
            payload_door(accepted)
            submission_door(accepted)

        for refused in (f"0x0x{body}", f"0X0X{body}", f"0x{body[2:]}"):
            # The refusal wording is the Rust door's own; these cases pin the type.
            with pytest.raises(ValueError):  # ruff: ignore[pytest-raises-too-broad]
                payload_door(refused)
            with pytest.raises(ValueError):  # ruff: ignore[pytest-raises-too-broad]
                submission_door(refused)

    def test_the_submission_door_refuses_a_non_list_access_list(
        self, mixed_engine_and_paths
    ) -> None:
        """The typed signature is the refusal: a dict/str/bytes is not a list.

        ``{}`` iterates to nothing and would read as "no warm slots" if the
        argument were typed as any iterable.
        """
        engine, v2_pid, _v4v2_pid, _v2_pools, _v4v2_pools = mixed_engine_and_paths
        payload = inline_sim_payload(v2_pid)
        payload["access_list"] = []
        merge_payload_results_py([payload], engine, EXECUTOR)  # control: the real empty

        for not_a_list in _NON_LISTS:
            with pytest.raises(TypeError):
                TxParams(
                    to=EXECUTOR,
                    data=b"\x01",
                    gas_limit=100_000,
                    nonce=0,
                    access_list=not_a_list,
                )


# ── the identity contract at the merge boundary ─────────────────────────


class TestMergeIdentityContract:
    """One ``CandidateId`` is one live submit row.

    The payload arm joins rows into the built-in submit lane, so a second
    profitable row for one candidate would attach TWO live submit rows to one
    identity — every post-join structure is identity-keyed and cannot tell them
    apart. The crate refuses the set before the join with the identity and the
    row count; it never silently deduplicates. Records keep per-row provenance,
    so a below-floor or failing row for the same candidate stays accepted beside
    its profitable sibling.
    """

    def test_two_profitable_rows_for_one_candidate_are_refused(
        self, mixed_engine_and_paths
    ) -> None:
        engine, v2_pid, _v4v2_pid, _v2_pools, _v4v2_pools = mixed_engine_and_paths
        with pytest.raises(ValueError, match="one identity is one live row") as excinfo:
            merge_payload_results_py(
                [inline_sim_payload(v2_pid), inline_sim_payload(v2_pid)],
                engine,
                EXECUTOR,
            )
        message = str(excinfo.value)
        # The identity Python must be able to act on, the row count, and the rule.
        assert f"candidate {v2_pid}@1" in message, message
        assert "2 rows" in message, message
        assert "one identity is one live row" in message, message

    def test_mixed_provenance_rows_for_one_candidate_stay_accepted(
        self, mixed_engine_and_paths
    ) -> None:
        engine, v2_pid, _v4v2_pid, _v2_pools, _v4v2_pools = mixed_engine_and_paths
        out = merge_payload_results_py(
            [
                inline_sim_payload(v2_pid),
                inline_sim_payload(v2_pid, net=0),
                inline_sim_payload(
                    v2_pid,
                    failure={
                        "fail_index": 1,
                        "revert_data": "",
                        "bucket": "no-profit",
                    },
                ),
            ],
            engine,
            EXECUTOR,
        )
        # Exactly ONE live submit row for the candidate, every record kept.
        assert [c.candidate_id.path_id for c in out.candidates] == [v2_pid]
        assert out.unprofitable_count == 1
        assert len(out.failures) == 1
        assert {v.kind for v in out.verdicts} == {"submit", "unprofitable"}

    def test_corruption_message_is_unchanged_for_a_foreign_deployment(
        self, mixed_engine_and_paths
    ) -> None:
        """The corruption arm's text stays the bare detail.

        It is the message the seam raised before ``AssemblyError`` grew its
        identity variant, with no ``batch assembly corrupt at path N:`` framing
        — drivers and logs pin it.
        """
        engine, v2_pid, _v4v2_pid, _v2_pools, _v4v2_pools = mixed_engine_and_paths
        with pytest.raises(ValueError, match="carries deployment 2") as excinfo:
            merge_payload_results_py(
                [inline_sim_payload(v2_pid, deployment_id=2)],
                engine,
                EXECUTOR,
            )
        assert str(excinfo.value) == (
            "payload row carries deployment 2, but this batch executes deployment 1"
        )


# ── THE PARITY GATE: one rule, byte-identical on both arms ───────


class TestPathPoolsParityAcrossEntryArms:
    """The mutual-exclusion keying rule (V4 → pool_id_hex; V2/V3 → EIP-55
    address) is derived ONCE in Rust (``derive_path_pools``); the payload
    arm's submit rows must carry the byte-identical set — asserted per
    hop-family here, plus the blocking semantics through the Dispatcher.
    """

    def test_payload_rows_carry_typed_hop_pool_keys(self, mixed_engine_and_paths) -> None:
        engine, v2_pid, v4v2_pid, v2_pools, v4v2_pools = mixed_engine_and_paths
        out = merge_payload_results_py(
            [inline_sim_payload(v2_pid), inline_sim_payload(v4v2_pid)],
            engine,
            EXECUTOR,
        )
        by_pid = {c.candidate_id.path_id: c for c in out.candidates}
        # The V2 path: checksummed-address keys (checksummed V2 addresses).
        assert by_pid[v2_pid].path_pools == v2_pools
        # The V4-V2 path: the V4 pool_id_hex + the checksummed V2 address.
        assert by_pid[v4v2_pid].path_pools == v4v2_pools
        # And the [profit] render rows (the engine's typed hops) agree
        # hop-for-hop with the SETS the rows stamped.
        assert {_pool_key(h) for h in out.path_infos[v4v2_pid]["hops"]} == v4v2_pools
        assert {_pool_key(h) for h in out.path_infos[v2_pid]["hops"]} == v2_pools

    def test_ffi_join_map_and_payload_derive_the_same_sets(self, mixed_engine_and_paths) -> None:
        """The FFI batch arm's PathInfo source (the outcome.path_infos join
        map, consumed by join_sim_result → derive_path_pools) and the
        payload arm's submit-row path_pools must be byte-identical for the
        same path id — one typed-hop source, one derive walk."""
        engine, _v2_pid, v4v2_pid, _v2_pools, v4v2_pools = mixed_engine_and_paths
        out = merge_payload_results_py([inline_sim_payload(v4v2_pid)], engine, EXECUTOR)
        join_map_hops = engine.payload_path_info(v4v2_pid)
        assert join_map_hops is not None
        row = next(c for c in out.candidates if c.candidate_id.path_id == v4v2_pid)
        assert row.path_pools == {_pool_key(h) for h in join_map_hops["hops"]}
        assert row.path_pools == v4v2_pools
        assert V4_POOL_ID in row.path_pools  # the V4 key is the salted id
        assert V2_POOL_A in row.path_pools  # the V2 key is the checksummed addr

    def test_mutual_exclusion_blocking_semantics(self, mixed_engine_and_paths) -> None:
        """The payload arm's path_pools block through the Dispatcher exactly
        like the FFI batch's (is_path_blocked / reserve_pools membership)."""
        from tests.helpers.seam import Dispatcher

        engine, v2_pid, v4v2_pid, _v2_pools, _v4v2_pools = mixed_engine_and_paths
        out = merge_payload_results_py(
            [inline_sim_payload(v2_pid), inline_sim_payload(v4v2_pid)],
            engine,
            EXECUTOR,
        )
        dispatcher = Dispatcher.for_block(100)
        rows_by_pid = {c.candidate_id.path_id: c for c in out.candidates}
        v2_pools = rows_by_pid[v2_pid].path_pools
        v4v2_pools = rows_by_pid[v4v2_pid].path_pools

        # Nothing reserved: both clean.
        assert not dispatcher.is_path_blocked(v2_pools, set())
        assert not dispatcher.is_path_blocked(v4v2_pools, set())
        # Reserve the V2 arm; the V4-V2 arm shares V2_POOL_A → blocked.
        dispatcher.reserve_pools(set(v2_pools))
        assert dispatcher.is_path_blocked(v4v2_pools, set())
        assert dispatcher.is_path_blocked(v2_pools, set())
        # Pending-reservation membership (no committed set) also blocks.
        fresh = Dispatcher.for_block(100)
        fresh.reserve_pools(set(v4v2_pools))
        assert fresh.is_path_blocked(v4v2_pools, set())
        # A disjoint path would not block — sanity on set membership.
        assert not fresh.is_path_blocked({"0x9900000000000000000000000000000000000000"}, set())
