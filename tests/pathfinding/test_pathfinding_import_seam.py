"""The pathfinding package's initialization order is module state, not a statement order.

``degenbot.pathfinding`` is this domain's one ``_ffi`` barrier (ADR-013). Its
two private modules read their names back through that barrier, so the barrier
must be COMPLETE before either of them runs. The package defers those two
imports to the first attribute access (PEP 562), which makes that completion a
fact of the module state machine instead of a statement order a later editor can
silently break.

Verified in fresh subprocesses: module state is process-global, so an in-process
import would be polluted by any earlier import in the pytest session.
"""

from __future__ import annotations

import subprocess  # ruff: ignore[suspicious-subprocess-import] -- the real CLI is the seam under test
import sys
from pathlib import Path

# The driver module is the probe's subject: the taxonomy module is legitimately
# pulled in earlier by a sibling domain reading a public name off this barrier,
# which is the seam doing its job rather than the order leaking through.
_DRIVER_MODULE = "degenbot.pathfinding._pathfinding"


def _run_probe(code: str) -> str:
    out = subprocess.run(  # ruff: ignore[subprocess-without-shell-equals-true] -- fixed literal argv; the process is the subject
        [sys.executable, "-X", "utf8", "-c", code],
        capture_output=True,
        text=True,
        cwd=Path(__file__).parents[2],
        check=True,
    )
    return out.stdout


def test_the_driver_module_loads_after_the_barrier_is_complete() -> None:
    """A bare package import binds the barrier; the driver loads on first use."""
    out = _run_probe(
        f"""
import sys

import degenbot.pathfinding as pathfinding

assert {_DRIVER_MODULE!r} not in sys.modules, (
    "the package imported the driver module before its barrier block could complete"
)
resolved = pathfinding.find_paths
assert callable(resolved), "the deferred export did not resolve to a callable"
assert {_DRIVER_MODULE!r} in sys.modules, (
    "the attribute access did not load the module that owns it"
)
print("DEFERRED_OK")
"""
    )
    assert "DEFERRED_OK" in out


def test_either_private_module_initializes_first_in_a_fresh_interpreter() -> None:
    """``_kinds``-first and package-first both initialize, with one shared taxonomy."""
    kinds_first = _run_probe(
        """
import degenbot.pathfinding._kinds as kinds

assert kinds.ALL_POOL_KINDS, "the minted taxonomy is empty"
import degenbot.pathfinding as pathfinding

assert pathfinding.ALL_POOL_KINDS is kinds.ALL_POOL_KINDS, "the package re-exports a different taxonomy"
print("KINDS_FIRST_OK")
"""  # ruff: ignore[line-too-long] -- the expected-output row is one line by construction
    )
    assert "KINDS_FIRST_OK" in kinds_first

    package_first = _run_probe(
        """
import degenbot.pathfinding as pathfinding
import degenbot.pathfinding._kinds as kinds

assert pathfinding.ALL_POOL_KINDS is kinds.ALL_POOL_KINDS, "the package re-exports a different taxonomy"
print("PACKAGE_FIRST_OK")
"""  # ruff: ignore[line-too-long] -- the expected-output row is one line by construction
    )
    assert "PACKAGE_FIRST_OK" in package_first
