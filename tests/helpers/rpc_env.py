"""Install the chain-1 RPC endpoints the typed config cascade reads, governed.

``ArbitrageConfig.build`` resolves its node endpoints through the
``degenbot-config`` process holder (``resolve_rpc_uris`` reads the installed
``resolved_config()`` verdict), and the holder is FIRST-WINS: the FFI module
init installs ONE config for the process, so a bare
``monkeypatch.setenv("DEGENBOT_RPC_*", ...)`` after import is a silent NO-OP --
the ambient snapshot keeps governing and the override never reaches the next
construction. This helper therefore installs the loopback endpoints as a
CAPTURED environment through the config-holder seam
(``reinstall_config_holder_for_tests``), merged over the suite's declaration
(``tests.conftest.SUITE_ENV``) -- and like ``tests/conftest.py::governed_holder``,
it never writes the process environment.

Tests install loopback endpoints on the standard node ports so a stray dial
fails loudly; never connected to. Use as a context manager inside an autouse
fixture::

    @pytest.fixture(autouse=True)
    def _rpc_env() -> Iterator[None]:
        with rpc_env():
            yield
"""

from __future__ import annotations

from contextlib import contextmanager
from typing import TYPE_CHECKING

import pytest

from tests.conftest import SUITE_ENV
from tests.helpers.seam import reinstall_config_holder_for_tests

if TYPE_CHECKING:
    from collections.abc import Generator


#: The chain-1 loopback endpoints, spelled as ONE ordered list under the chain's
#: single env name (order IS priority). The WS twin leads, so request scope keeps
#: resolving it -- the value ``tests/test_rpc_env_guard.py`` pins -- and the HTTP
#: twin stays installed beside it. The list shape is what keeps both: the retired
#: ``_HTTP_``/``_WS_`` families migrated onto one key, and two entries spelling
#: that key collapsed into the last one, silently dropping the HTTP endpoint.
_LOOPBACK_ENV: dict[str, str] = {
    "DEGENBOT_RPC_CHAINID_1": "ws://localhost:8546,http://localhost:8545",
}


@contextmanager
def rpc_env() -> Generator[None]:
    """Govern the chain-1 RPC endpoints + config holder for one test.

    Installs the loopback ``DEGENBOT_RPC_*`` overrides as the captured
    environment (merged over ``SUITE_ENV``) and re-governs the holder; on exit
    it re-installs the suite's declared snapshot (same contract as
    ``tests/conftest.py::governed_holder``). The process environment is never
    written.
    """
    try:
        reinstall_config_holder_for_tests({**SUITE_ENV, **_LOOPBACK_ENV})
        yield
    finally:
        reinstall_config_holder_for_tests(SUITE_ENV)


@pytest.fixture(autouse=True)
def rpc_env_autouse() -> Generator[None]:
    """Install the loopback endpoints for every test in the importing module.

    Autouse scope follows where a fixture is VISIBLE, so a module that imports
    this name gets the per-test install/restore without restating the
    context-manager wrapper; a module that does not import it is untouched.
    """
    with rpc_env():
        yield
