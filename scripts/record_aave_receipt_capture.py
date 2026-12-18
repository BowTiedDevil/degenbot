#!/usr/bin/env python3
"""Record one Aave receipt capture (the receipt + its call trace) offline.

```tests/fixtures/aave_receipts/``` holds the receipts the Aave updater's
receipt-repro witnesses parse: a live ``eth_getTransactionReceipt`` answer, the
``debug_traceTransaction`` call tree that attributes each log to the call frame
that emitted it, and the market rows the parse resolves its emitters through.
This recorder is the one entry point that emits that pair. A capture records
the named transaction's receipt, its call trace, the market rows, the node
endpoint string, and the free-text `--captured-for` provenance, so a re-record
is byte-identical only when those inputs (and the node implementation's trace
shape) are the same.

Usage::

    uv run --no-sync python scripts/record_aave_receipt_capture.py \
        --tx 0x817ce7... --captured-for "..." \
        --market-from tests/fixtures/aave_receipts/liquidation_interest_exceeds_debt_mint_26560564.json \
        --out tests/fixtures/aave_receipts/<name>.json \
        --trace-out tests/fixtures/aave_receipts/<name>_trace.json

    # drift gate: re-record and require the committed bytes
    uv run --no-sync python scripts/record_aave_receipt_capture.py ... --check

``--market-from`` names an already-committed capture whose ``market`` +
``reserves`` rows are reused unchanged: the reserve identities/revisions are
DB facts, not chain calls, so a capture inherits them from the corpus instead of
reading the operator's live database.

Requires a reachable archive node: ``--node``, or ``$DEGENBOT_CAPTURE_NODE``,
defaulting to ``host.containers.internal:8545`` (the devcontainer's archive node).
"""

from __future__ import annotations

import argparse
import json
import os
import sys
from pathlib import Path
from typing import Any
from urllib.error import URLError
from urllib.request import Request, urlopen

RECEIPT_SCHEMA = "degenbot.aave_receipt/v1"
TRACE_SCHEMA = "degenbot.aave_receipt_trace/v1"
DEFAULT_NODE = "http://host.containers.internal:8545"
RETRIES = 5


def _rpc(node: str, method: str, params: list[object]) -> Any:
    body = json.dumps({"jsonrpc": "2.0", "id": 1, "method": method, "params": params}).encode()
    last: Exception | None = None
    for _attempt in range(RETRIES):
        try:
            request = Request(node, data=body, headers={"Content-Type": "application/json"})  # ruff: ignore[suspicious-url-open-usage] -- the configured archive node
            with urlopen(request, timeout=300) as response:  # ruff: ignore[suspicious-url-open-usage] - the configured archive node
                answer = json.loads(response.read())
            break
        except (URLError, TimeoutError, OSError) as exc:
            last = exc
    else:
        raise SystemExit(f"{method} unreachable at {node}: {last}")
    if "error" in answer:
        raise SystemExit(f"{method} refused: {answer['error']}")
    return answer["result"]


def _market_rows(market_from: Path) -> tuple[dict[str, Any], list[Any]]:
    document = json.loads(market_from.read_text(encoding="utf-8"))
    return document["market"], document["reserves"]


def _receipt_document(
    node: str,
    tx: str,
    captured_for: str,
    market_from: Path,
) -> dict[str, Any]:
    receipt = _rpc(node, "eth_getTransactionReceipt", [tx])
    if receipt is None:
        raise SystemExit(f"no receipt for {tx} (is the node archival for that block?)")
    market, reserves = _market_rows(market_from)
    return {
        "schema": RECEIPT_SCHEMA,
        "provenance": {
            "source": "live reth archive node, eth_getTransactionReceipt",
            "node": node,
            "captured_for": captured_for,
            "transaction_hash": tx,
            "block_number": int(receipt["blockNumber"], 16),
            "log_count": len(receipt["logs"]),
            "market_rows": f"reused unchanged from {market_from} (the corpus's market + reserve rows)",
        },
        "market": market,
        "reserves": reserves,
        "receipt": receipt,
    }


def _trace_document(
    node: str,
    tx: str,
    captured_for: str,
    receipt: dict[str, Any],
) -> dict[str, Any]:
    block = _rpc(node, "eth_getBlockByNumber", [receipt["blockNumber"], False])
    trace = _rpc(
        node,
        "debug_traceTransaction",
        [tx, {"tracer": "callTracer", "tracerConfig": {"withLog": True}}],
    )
    return {
        "schema": TRACE_SCHEMA,
        "provenance": {
            "source": (
                "live reth archive node, debug_traceTransaction "
                "{tracer: callTracer, tracerConfig: {withLog: true}}"
            ),
            "node": node,
            "captured_for": captured_for,
            "transaction_hash": tx,
            "block_number": int(receipt["blockNumber"], 16),
            "transaction_index": int(receipt["transactionIndex"], 16),
        },
        "chain_id": int(_rpc(node, "eth_chainId", []), 16),
        "header": {
            "number": int(block["number"], 16),
            "hash": block["hash"],
            "parent_hash": block["parentHash"],
        },
        "transaction": {
            "hash": tx,
            "index": int(receipt["transactionIndex"], 16),
        },
        "trace": trace,
    }


def _emit(document: dict[str, Any], path: Path, *, check: bool) -> bool:
    rendered = json.dumps(document, indent=2) + "\n"
    if check:
        if not path.exists() or path.read_text(encoding="utf-8") != rendered:
            print(f"drift: {path} does not match a re-record", file=sys.stderr)
            return False
        return True
    path.write_text(rendered, encoding="utf-8")
    return True


def main(argv: list[str] | None = None) -> int:
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("--tx", required=True, help="the transaction hash to capture")
    parser.add_argument("--out", required=True, type=Path, help="the receipt capture path")
    parser.add_argument("--trace-out", required=True, type=Path, help="the trace capture path")
    parser.add_argument("--captured-for", required=True, help="why the capture exists")
    parser.add_argument(
        "--market-from",
        required=True,
        type=Path,
        help="a committed capture whose market + reserve rows the new capture reuses",
    )
    parser.add_argument(
        "--node",
        default=os.environ.get("DEGENBOT_CAPTURE_NODE", DEFAULT_NODE),
        help=f"the archive node to record from (default {DEFAULT_NODE})",
    )
    parser.add_argument("--check", action="store_true", help="drift gate: compare instead of write")
    args = parser.parse_args(argv)

    receipt_document = _receipt_document(args.node, args.tx, args.captured_for, args.market_from)
    trace_document = _trace_document(
        args.node,
        args.tx,
        args.captured_for,
        receipt_document["receipt"],
    )
    written = [
        _emit(receipt_document, args.out, check=args.check),
        _emit(trace_document, args.trace_out, check=args.check),
    ]
    return 0 if all(written) else 1


if __name__ == "__main__":
    raise SystemExit(main())
