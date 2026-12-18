#!/usr/bin/env python3
"""Record the README examples' chain surface into an offline cassette.

The README's Bot examples run against a live archive node by default. This
recorder drives the SAME ``Bot.build_pool`` / token-utility surface the README
examples exercise through a recording HTTP proxy in front of the archive node,
then projects the captured JSON-RPC ledger onto the multi-block
``OfflineProvider`` wire shape (``degenbot.chain-data/v1``) that
``degenbot.provider.OfflineProvider`` replays.

The README's examples then run with ZERO RPC: ``Bot(provider=OfflineProvider(...))``
answers every ``eth_call`` / ``eth_getCode`` / ``eth_getBalance`` /
``eth_getBlockByNumber`` / ``eth_blockNumber`` from the cassette.

**Head pinning.** ``build_erc20token`` (and every un-``state_block`` call)
resolves "latest" through ``eth_blockNumber``, so the proxy pins the head: it
answers ``eth_blockNumber`` with ``--pin`` and rewrites every "latest" block tag
to that block before forwarding. That makes the recording a pure function of the
pinned block (and the two explicit README blocks), so regeneration is
byte-identical — the drift-gate precondition.

Usage::

    uv run --no-sync python scripts/record_readme_cassette.py            # write
    uv run --no-sync python scripts/record_readme_cassette.py --check    # drift gate

Requires a reachable archive node (``TEST_ETHEREUM_HISTORY_NODE_URIS``).
"""

from __future__ import annotations

import argparse
import json
import sys
from pathlib import Path

from recording_proxy import RecordingProxy, resolve_block

# The pinned "latest" head, and the README's two explicit blocks.
PIN = 24407242
HIST = 18900000
# The README's `block_identifier=10000000` token-balance example.
OLD = 10_000_000

V3 = "0x8ad599c3A0ff1De082011EFDDc58f1908EB6e6D8"
V2 = "0xB4e16d0168e52d35CaCD2c6185b44281Ec28C9Dc"
CURVE = "0xbEbc44782C7db0a1A60Cb6fe97d0b483032FF1C7"
WETH = "0xC02aaA39b223FE8D0A0e5C4F27eAD9083C756Cc2"
USDC = "0xA0b86991c6218b36c1d19D4a2e9Eb0cE3606eB48"
OWNER = "0xd8dA6BF26964aF9D7eEd9e03E53415D37aA96045"
SPENDER = "0x68b3465833fb72A70ecDF485E0e4C7bD8665Fc45"

OUT = Path("tests/fixtures/chain_data/1/readme_examples.json")
CHAIN_DATA_FORMAT_V1 = "degenbot.chain-data/v1"


def _drive(url: str) -> None:
    """Drive every chain-touching operation the README's Bot examples issue.

    Fresh Bots per group defeat the registry cache so every call lands on the
    wire; a call the README only ever makes as a cache hit is never replayed.
    """
    import degenbot

    pools = degenbot.Bot(chain_id=1, node=url, database=":memory:")
    pools.build_pool(V3)
    pools.build_pool(V2)
    pools.build_pool(CURVE)

    # The historical builds run in a fresh Bot (the README's API-reference
    # section builds them in its own session), so the registry cache cannot
    # swallow the block-18900000 fetches.
    historical = degenbot.Bot(chain_id=1, node=url, database=":memory:")
    historical.build_pool(V3, state_block=HIST)
    historical.build_pool(V2, state_block=HIST)

    tokens = degenbot.Bot(chain_id=1, node=url, database=":memory:")
    weth = tokens.build_erc20token(WETH)
    usdc = tokens.build_erc20token(USDC)
    tokens.get_token_balance(weth, OWNER)
    tokens.get_token_balance(weth, OWNER, block_identifier=OLD)
    tokens.get_token_balance(usdc, OWNER)
    tokens.get_token_approval(weth, owner=OWNER, spender=SPENDER)
    tokens.get_token_approval(usdc, owner=OWNER, spender=SPENDER)
    tokens.get_token_total_supply(weth)
    tokens.get_ether_balance(address=OWNER)


def _project(entries: list[tuple[str, list, dict]]) -> dict:
    blocks: dict[int, dict] = {}

    def block(n: int) -> dict:
        return blocks.setdefault(n, {"calls": {}, "code": {}, "balances": {}})

    for method, params, response in entries:
        if method == "eth_call":
            tx = params[0]
            data = tx.get("input") or tx.get("data") or "0x"
            key = f"{tx['to'].lower()}:0x{data.lower().removeprefix('0x')}"
            block(resolve_block(params[1], PIN))["calls"][key] = (
                response["result"].removeprefix("0x")
                if response.get("result") is not None
                else None
            )
        elif method == "eth_getCode":
            block(resolve_block(params[1], PIN))["code"][params[0].lower()] = response[
                "result"
            ].removeprefix("0x")
        elif method == "eth_getBalance":
            block(resolve_block(params[1], PIN))["balances"][params[0].lower()] = response[
                "result"
            ].removeprefix("0x")
        elif method == "eth_getBlockByNumber":
            block(resolve_block(params[0], PIN))["timestamp"] = int(
                response["result"]["timestamp"], 16
            )
    missing = [n for n, entry in sorted(blocks.items()) if "timestamp" not in entry]
    if missing:
        msg = (
            "recorded chain surface has no block header timestamp for block(s) "
            f"{missing}; refusing to fabricate block 0"
        )
        raise ValueError(msg)
    return {
        "format": CHAIN_DATA_FORMAT_V1,
        "chain_id": 1,
        "blocks": {str(n): blocks[n] for n in sorted(blocks)},
    }


def _render(cassette: dict) -> bytes:
    return (json.dumps(cassette, indent=2, sort_keys=True) + "\n").encode()


def main() -> int:
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("--check", action="store_true", help="fail on drift instead of writing")
    parser.add_argument("--out", type=Path, default=OUT)
    args = parser.parse_args()

    from tests.conftest import ETHEREUM_CHAIN_ID, history_endpoint

    recorder = RecordingProxy(history_endpoint(ETHEREUM_CHAIN_ID), PIN)
    with recorder as url:
        _drive(url)
    rendered = _render(_project(recorder.entries))

    if args.check:
        if not args.out.exists() or args.out.read_bytes() != rendered:
            print(
                f"ERROR: {args.out} has drifted; re-record with {Path(__file__).name}",
                file=sys.stderr,
            )
            return 1
        print(f"✓ {args.out} matches the recorded chain surface")
        return 0

    args.out.write_bytes(rendered)
    print(f"✓ wrote {args.out} ({len(rendered)} bytes)")
    return 0


if __name__ == "__main__":
    raise SystemExit(main())
