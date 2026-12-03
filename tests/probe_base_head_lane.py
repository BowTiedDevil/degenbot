"""Fail-closed reachability probe for the Base head lane (``just test-base-full``).

Resolves the lane's endpoint through the same candidates the fixtures dial, so
the recipe refuses to start pytest against an endpoint the fixtures would reject.
"""

from __future__ import annotations

import sys

from tests.conftest import BASE_CHAIN_ID, BASE_HEAD_NODE_CANDIDATES
from tests.helpers.endpoint_pool import EndpointUnavailable, first_reachable


def main() -> int:
    """Write the chosen endpoint to stdout, or the refusal to stderr."""
    try:
        uri = first_reachable(BASE_HEAD_NODE_CANDIDATES, expected_chain_id=BASE_CHAIN_ID)
    except EndpointUnavailable as exc:
        sys.stderr.write(f"ERROR: {exc}\n")
        return 1
    sys.stdout.write(f"{uri}\n")
    return 0


if __name__ == "__main__":
    raise SystemExit(main())
