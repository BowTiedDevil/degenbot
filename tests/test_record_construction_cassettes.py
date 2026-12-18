"""Construction-cassette error classification (scripts/record_construction_cassettes.py).

Only a contract revert is corpus truth; a gateway message that merely mentions
"revert" is a fixture gap and must fail the recording loudly.
"""

from __future__ import annotations

from pathlib import Path

import pytest

from tests.repo_script import load_script

_REPO_ROOT = Path(__file__).resolve().parents[1]
_SCRIPT = _REPO_ROOT / "scripts" / "record_construction_cassettes.py"


def _module():
    return load_script("record_construction_cassettes", _SCRIPT)


def test_non_revert_error_mentioning_revert_is_refused() -> None:
    recorder = _module()
    with pytest.raises(RuntimeError):
        recorder._classify_error({
            "error": {
                "code": -32005,
                "message": "upstream timed out while fetching revert trace",
            }
        })


def test_real_execution_reverts_are_still_accepted() -> None:
    recorder = _module()
    recorder._classify_error({"result": "0x"})
    recorder._classify_error({"error": {"code": 3, "message": "execution reverted"}})
    recorder._classify_error({
        "error": {"code": -32000, "message": "execution reverted: UniswapV2: K"}
    })
