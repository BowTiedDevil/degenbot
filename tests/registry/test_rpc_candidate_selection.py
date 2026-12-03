"""Chain-scoped endpoint candidate selection for the deployment-verification rows.

The Base rows read current state only, so they try the local node first and
demote to the official endpoint when it cannot answer; a chain with no reachable
declared endpoint skips instead of failing.
"""

from __future__ import annotations

from typing import TYPE_CHECKING

import pytest

from tests.registry import test_deployment_onchain_verification as verification

if TYPE_CHECKING:
    from collections.abc import Iterator


class _Probe:
    """Stands in for the cast harness: reachable URLs answer, the rest refuse."""

    def __init__(self, reachable: set[str]) -> None:
        self._reachable = reachable
        self.probed: list[str] = []

    def block_number(self, *, rpc_url: str) -> int:
        self.probed.append(rpc_url)
        if rpc_url not in self._reachable:
            msg = "connection refused"
            raise RuntimeError(msg)
        return 1


@pytest.fixture(autouse=True)
def _clear_selection_cache() -> Iterator[None]:
    verification._select_rpc.cache_clear()
    yield
    verification._select_rpc.cache_clear()


def test_the_local_node_serves_when_it_answers(monkeypatch: pytest.MonkeyPatch) -> None:
    monkeypatch.setattr(verification, "_CHAIN_RPC", {8453: ("local", "official")})
    probe = _Probe({"local", "official"})
    monkeypatch.setattr(verification, "_CAST", probe)

    assert verification._select_rpc(8453) == "local"
    assert probe.probed == ["local"]


def test_a_downed_local_node_demotes_to_the_official_endpoint(
    monkeypatch: pytest.MonkeyPatch,
) -> None:
    monkeypatch.setattr(verification, "_CHAIN_RPC", {8453: ("local", "official")})
    probe = _Probe({"official"})
    monkeypatch.setattr(verification, "_CAST", probe)

    assert verification._select_rpc(8453) == "official"
    assert probe.probed == ["local", "official"]


def test_the_skip_reason_names_every_declared_candidate(
    monkeypatch: pytest.MonkeyPatch,
) -> None:
    monkeypatch.setattr(verification, "_CHAIN_RPC", {8453: ("local", "official")})
    monkeypatch.setattr(verification, "_CAST", _Probe(set()))

    reason = verification._skip_if_unreachable(8453)

    assert reason is not None
    assert "local" in reason
    assert "official" in reason


def test_an_unmapped_chain_is_never_probed(monkeypatch: pytest.MonkeyPatch) -> None:
    monkeypatch.setattr(verification, "_CHAIN_RPC", {8453: ("local",)})
    probe = _Probe({"local"})
    monkeypatch.setattr(verification, "_CAST", probe)

    assert verification._skip_if_unreachable(1) is not None
    assert probe.probed == []
