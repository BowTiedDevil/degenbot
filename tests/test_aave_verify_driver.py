"""The Aave family's read-only ad-hoc check, through its driver door.

``aave verify``'s Python host is :func:`degenbot.aave.verify_all_positions_on_chain`
— the sibling of :func:`degenbot.updater.verify_liquidity_map` for the pool
family (ADR-111 D13/Q31). This module pins the driver surface the console arm
mirrors: the names are reachable from ``degenbot.aave`` (never a hand-imported
``_ffi`` path, which ``tests/test_ffi_boundary.py`` refuses), they are the
compiled seam itself rather than a Python re-implementation, and the seam's
runtime policy still refuses a call with no ambient runtime — the same
before-any-work refusal the pool verifier makes.
"""

from __future__ import annotations

from typing import Any

import pytest
from tests.helpers import seam

import degenbot.aave as aave

_UNROUTABLE_RPC = "http://127.0.0.1:1"


def test_the_verify_seams_are_reexported_driver_aliases() -> None:
    """The driver package re-exports the compiled seams themselves.

    A direct alias, not a wrapper: the console arm and a Python driver must run
    the SAME verification, so the identity is the contract.
    """
    doors = {
        "verify_all_positions_on_chain": seam.verify_all_positions_on_chain,
        "verify_touched_positions_on_chain": seam.verify_touched_positions_on_chain,
    }
    for name, compiled in doors.items():
        assert name in aave.__all__, f"{name} is missing from degenbot.aave.__all__"
        driver_door = getattr(aave, name)
        assert driver_door is compiled, f"{name} is not the compiled seam's identity"
        assert callable(driver_door)


def test_the_full_check_refuses_without_an_ambient_runtime(tmp_path: Any) -> None:
    """No ambient runtime is a typed refusal BEFORE any DB or RPC work.

    The check is read-only and drives the shared runtime; the refusal is what
    keeps a driver from building a per-call runtime (the dead-worker churn
    source the pool verifier's sibling pin states).
    """
    with pytest.raises(ValueError, match="no ambient tokio runtime"):
        aave.verify_all_positions_on_chain(
            database_path=str(tmp_path / "db.sqlite"),
            rpc_url=_UNROUTABLE_RPC,
            market_id=1,
            chain_id=1,
            block_number=1,
        )
