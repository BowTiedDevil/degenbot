"""Golden recorded JSON-RPC responses pin the RPC field schema's Python types.

The fixtures under `tests/fixtures/rpc/` are recorded result objects from an
Ethereum mainnet node. Their wire keys are camelCase; the schema must key its
decode table on those wire names so every declared field crosses the FFI as its
declared Python type, and both provider doors (raw JSON and typed alloy)
must agree on each logical field's kind.
"""

from __future__ import annotations

import json
import threading
from http.server import BaseHTTPRequestHandler, ThreadingHTTPServer
from pathlib import Path
from typing import Any

import pytest

from degenbot.provider import AlloyProvider

FIXTURE_DIR = Path(__file__).resolve().parents[1] / "fixtures" / "rpc"
TRANSACTION_FIXTURE_NAMES = (
    "eth_getTransactionByHash.json",
    "eth_getTransactionByHash.blob.json",
    "eth_getTransactionByHash.eip7702.json",
)

# Declared wire field -> expected Python type kind. Kept as an independent
# contract table so a schema drift cannot hide behind the schema itself.
TRANSACTION_KINDS: dict[str, str] = {
    "hash": "bytes",
    "blockHash": "bytes",
    "input": "bytes",
    "nonce": "int",
    "r": "bytes",
    "s": "bytes",
    "blobVersionedHashes": "bytes_list",
    "from": "address",
    "to": "address",
    "blockNumber": "int",
    "transactionIndex": "int",
    "chainId": "int",
    "gas": "int",
    "gasPrice": "int",
    "maxFeePerGas": "int",
    "maxPriorityFeePerGas": "int",
    "maxFeePerBlobGas": "int",
    "value": "int",
    "type": "int",
    "v": "int",
    "yParity": "bool",
    "blockTimestamp": "int",
}

RECEIPT_KINDS: dict[str, str] = {
    "transactionHash": "bytes",
    "blockHash": "bytes",
    "logsBloom": "bytes",
    "from": "address",
    "to": "address",
    "blockNumber": "int",
    "transactionIndex": "int",
    "status": "int",
    "cumulativeGasUsed": "int",
    "effectiveGasPrice": "int",
    "gasUsed": "int",
    "type": "int",
    "blobGasUsed": "int",
    "blobGasPrice": "int",
}

LOG_KINDS: dict[str, str] = {
    "address": "address",
    "topics": "bytes_list",
    "data": "bytes",
    "blockNumber": "int",
    "blockHash": "bytes",
    "transactionHash": "bytes",
    "transactionIndex": "int",
    "logIndex": "int",
    "removed": "bool",
}

BLOCK_KINDS: dict[str, str] = {
    "hash": "bytes",
    "parentHash": "bytes",
    "sha3Uncles": "bytes",
    "miner": "address",
    "stateRoot": "bytes",
    "transactionsRoot": "bytes",
    "receiptsRoot": "bytes",
    "logsBloom": "bytes",
    "difficulty": "int",
    "number": "int",
    "gasLimit": "int",
    "gasUsed": "int",
    "timestamp": "int",
    "extraData": "bytes",
    "mixHash": "bytes",
    "nonce": "bytes",
    "baseFeePerGas": "int",
    "withdrawalsRoot": "bytes",
    "blobGasUsed": "int",
    "excessBlobGas": "int",
    "parentBeaconBlockRoot": "bytes",
    "requestsHash": "bytes",
    "size": "int",
    "uncles": "bytes_list",
}

WITHDRAWAL_KINDS: dict[str, str] = {
    "index": "int",
    "validatorIndex": "int",
    "address": "address",
    "amount": "int",
}

AUTH_KINDS: dict[str, str] = {
    "chainId": "int",
    "address": "address",
    "nonce": "int",
    "yParity": "bool",
    "r": "bytes",
    "s": "bytes",
}


def _load_fixture(name: str) -> dict[str, Any]:
    return json.loads((FIXTURE_DIR / name).read_text(encoding="utf-8"))


def _assert_kind(value: Any, kind: str, ctx: str) -> None:
    if kind == "bytes":
        assert isinstance(value, bytes), f"{ctx}: expected bytes, got {type(value).__name__}"
    elif kind == "int":
        assert isinstance(value, int), f"{ctx}: expected int, got {type(value).__name__}"
        assert not isinstance(value, bool), f"{ctx}: expected int, got bool"
    elif kind == "bool":
        assert isinstance(value, bool), f"{ctx}: expected bool, got {type(value).__name__}"
    elif kind == "address":
        assert isinstance(value, str), f"{ctx}: expected address str, got {type(value).__name__}"
        assert value.startswith("0x"), f"{ctx}: malformed address {value!r}"
        assert len(value) == 42, f"{ctx}: malformed address {value!r}"
        assert len(bytes.fromhex(value[2:])) == 20, f"{ctx}: malformed address {value!r}"
    elif kind == "bytes_list":
        assert isinstance(value, list), f"{ctx}: expected list, got {type(value).__name__}"
        for index, item in enumerate(value):
            assert isinstance(item, bytes), (
                f"{ctx}[{index}]: expected bytes, got {type(item).__name__}"
            )
    else:
        msg = f"unknown expected kind {kind!r}"
        raise AssertionError(msg)


def _assert_declared_fields(
    obj: dict[str, Any],
    kinds: dict[str, str],
    ctx: str,
    *,
    seen: set[str] | None = None,
) -> None:
    for key, kind in kinds.items():
        if key in obj:
            _assert_kind(obj[key], kind, f"{ctx}.{key}")
            if seen is not None:
                seen.add(key)


def _assert_access_list(value: Any, ctx: str) -> int:
    assert isinstance(value, list), f"{ctx}: expected list"
    for index, entry in enumerate(value):
        assert isinstance(entry, dict), f"{ctx}[{index}]: expected dict"
        _assert_kind(entry["address"], "address", f"{ctx}[{index}].address")
        _assert_kind(entry["storageKeys"], "bytes_list", f"{ctx}[{index}].storageKeys")
    return len(value)


def _assert_authorization_list(value: Any, ctx: str) -> int:
    assert isinstance(value, list), f"{ctx}: expected list"
    for index, entry in enumerate(value):
        assert isinstance(entry, dict), f"{ctx}[{index}]: expected dict"
        _assert_declared_fields(entry, AUTH_KINDS, f"{ctx}[{index}]")
        for key in AUTH_KINDS:
            assert key in entry, f"{ctx}[{index}]: missing {key}"
    return len(value)


class _FixtureNode:
    """Serves recorded result fixtures keyed by JSON-RPC method and tx hash."""

    def __init__(self, transactions: dict[str, dict[str, Any]]) -> None:
        self.transactions = {key.lower(): value for key, value in transactions.items()}
        self.receipt = _load_fixture("eth_getTransactionReceipt.json")
        self.block = _load_fixture("eth_getBlockByNumber.json")
        node = self

        class Handler(BaseHTTPRequestHandler):
            protocol_version = "HTTP/1.1"

            def do_POST(self) -> None:
                length = int(self.headers.get("Content-Length", "0"))
                request = json.loads(self.rfile.read(length) or b"{}")
                payload = json.dumps(node._reply(request)).encode()
                self.send_response(200)
                self.send_header("Content-Type", "application/json")
                self.send_header("Content-Length", str(len(payload)))
                self.end_headers()
                self.wfile.write(payload)

            def log_message(self, *args: Any) -> None:
                """Keep the fake node off the test log."""

        self._server = ThreadingHTTPServer(("127.0.0.1", 0), Handler)
        self._thread = threading.Thread(target=self._server.serve_forever, daemon=True)
        self._thread.start()

    def _reply(self, request: dict[str, Any]) -> dict[str, Any]:
        method = request.get("method")
        params = request.get("params") or []
        if method == "eth_chainId":
            result: Any = "0x1"
        elif method == "eth_blockNumber":
            result = self.block["number"]
        elif method == "eth_getTransactionByHash":
            tx_hash = str(params[0]).lower()
            result = self.transactions[tx_hash]
        elif method == "eth_getTransactionReceipt":
            result = self.receipt
        elif method == "eth_getBlockByNumber":
            result = self.block
        else:
            return {
                "jsonrpc": "2.0",
                "id": request.get("id"),
                "error": {"code": -32601, "message": f"fake node serves no {method}"},
            }
        return {"jsonrpc": "2.0", "id": request.get("id"), "result": result}

    @property
    def url(self) -> str:
        host, port = self._server.server_address[:2]
        return f"http://{host}:{port}"

    def close(self) -> None:
        self._server.shutdown()
        self._server.server_close()
        self._thread.join()


@pytest.fixture
def fixture_provider() -> AlloyProvider:
    transactions = {
        tx["hash"]: tx for tx in (_load_fixture(name) for name in TRANSACTION_FIXTURE_NAMES)
    }
    node = _FixtureNode(transactions)
    provider = AlloyProvider(node.url)
    try:
        yield provider
    finally:
        provider.close()
        node.close()


def test_typed_converters_match_their_python_typeddict_key_vocabularies(
    fixture_provider: AlloyProvider,
) -> None:
    """Bind each Rust converter's dict keys to its Python TypedDict mirror.

    The typed converters intentionally use two vocabularies: transaction/block
    dicts match the snake_case `TransactionData` / `BlockData` TypedDicts, and
    log dicts match `LogData`'s camelCase web3.py vocabulary. Without this
    cross-language check either side can drift silently.
    """
    from degenbot.types.rpc_types import (
        BlockData,
        LogData,
        TransactionData,
        TransactionReceiptData,
    )

    transaction = _load_fixture("eth_getTransactionByHash.json")
    typed_tx = fixture_provider.get_transaction(transaction["hash"])
    assert isinstance(typed_tx, dict)
    assert set(typed_tx) <= set(TransactionData.__annotations__), (
        f"transaction converter keys drifted from TransactionData: "
        f"{sorted(set(typed_tx) - set(TransactionData.__annotations__))}"
    )
    assert "block_number" in typed_tx
    assert "blockNumber" not in typed_tx

    block_fixture = _load_fixture("eth_getBlockByNumber.json")
    typed_block = fixture_provider.get_block(int(block_fixture["number"], 16))
    assert isinstance(typed_block, dict)
    assert set(typed_block) <= set(BlockData.__annotations__), (
        f"block converter keys drifted from BlockData: "
        f"{sorted(set(typed_block) - set(BlockData.__annotations__))}"
    )
    assert "parent_hash" in typed_block
    assert "parentHash" not in typed_block

    receipt_fixture = _load_fixture("eth_getTransactionReceipt.json")
    receipt = fixture_provider.get_transaction_receipt(receipt_fixture["transactionHash"])
    assert isinstance(receipt, dict)
    assert set(receipt) <= set(TransactionReceiptData.__annotations__), (
        f"receipt converter keys drifted from TransactionReceiptData: "
        f"{sorted(set(receipt) - set(TransactionReceiptData.__annotations__))}"
    )
    assert "transaction_hash" in receipt
    assert "block_number" in receipt
    assert "transactionHash" not in receipt
    assert "blockNumber" not in receipt
    assert receipt["logs"]
    log = receipt["logs"][0]
    assert isinstance(log, dict)
    assert set(log) <= set(LogData.__annotations__), (
        f"log converter keys drifted from LogData: "
        f"{sorted(set(log) - set(LogData.__annotations__))}"
    )
    assert "blockNumber" in log
    assert "block_number" not in log
    assert "transactionHash" in log
    assert "transaction_hash" not in log


def test_golden_fixtures_pin_camel_case_wire_names() -> None:
    expected = {
        "eth_getTransactionByHash.json": ("blockNumber", "block_number"),
        "eth_getTransactionReceipt.json": ("transactionHash", "transaction_hash"),
        "eth_getBlockByNumber.json": ("parentHash", "parent_hash"),
    }
    for name, (camel, snake) in expected.items():
        fixture = _load_fixture(name)
        assert camel in fixture, f"{name}: expected recorded camelCase wire key {camel}"
        assert snake not in fixture, f"{name}: snake_case spelling {snake} is not a wire key"


def test_recorded_transaction_responses_decode_declared_fields(
    fixture_provider: AlloyProvider,
) -> None:
    from degenbot.types.rpc_types import TransactionData

    seen: set[str] = set()
    access_entries = 0
    authorization_entries = 0
    for name in TRANSACTION_FIXTURE_NAMES:
        fixture = _load_fixture(name)
        result = fixture_provider.make_request("eth_getTransactionByHash", [fixture["hash"]])
        assert isinstance(result, dict)
        assert "blockNumber" in result
        assert "block_number" not in result
        _assert_declared_fields(result, TRANSACTION_KINDS, name, seen=seen)
        if "accessList" in result:
            access_entries += _assert_access_list(result["accessList"], f"{name}.accessList")
        if "authorizationList" in result:
            authorization_entries += _assert_authorization_list(
                result["authorizationList"], f"{name}.authorizationList"
            )

        typed = fixture_provider.get_transaction(fixture["hash"])
        assert isinstance(typed, dict)
        assert set(typed) <= set(TransactionData.__annotations__), (
            f"{name}: typed transaction keys drifted from TransactionData: "
            f"{sorted(set(typed) - set(TransactionData.__annotations__))}"
        )
        assert "block_number" in typed
        assert "blockNumber" not in typed
        assert "chain_id" in typed
        assert "chainId" not in typed
        assert isinstance(typed["nonce"], int)
        assert not isinstance(typed["nonce"], bool)
        assert isinstance(typed["block_number"], int)
        assert not isinstance(typed["block_number"], bool)
        assert isinstance(typed["chain_id"], int)
        assert isinstance(typed["max_fee_per_gas"], int)
        assert isinstance(typed["input"], bytes)
        assert isinstance(typed["access_list"], list)
        assert "accessList" not in typed
        if "blobVersionedHashes" in fixture:
            assert isinstance(typed["blob_versioned_hashes"], list)
            assert all(isinstance(entry, bytes) for entry in typed["blob_versioned_hashes"])
            assert "blobVersionedHashes" not in typed
        if "authorizationList" in fixture:
            assert isinstance(typed["authorization_list"], list)
            assert typed["authorization_list"]
            assert "authorizationList" not in typed
            for authorization in typed["authorization_list"]:
                assert isinstance(authorization, dict)
                assert set(authorization) <= {"chain_id", "address", "nonce", "r", "s", "v"}
                assert isinstance(authorization["chain_id"], int)
                assert isinstance(authorization["nonce"], int)
                assert isinstance(authorization["v"], int)
                assert not isinstance(authorization["v"], bool)
                assert isinstance(authorization["r"], bytes)
                assert isinstance(authorization["s"], bytes)

    assert set(TRANSACTION_KINDS) <= seen
    assert access_entries > 0
    assert authorization_entries > 0


def test_recorded_receipt_response_decodes_declared_fields(
    fixture_provider: AlloyProvider,
) -> None:
    fixture = _load_fixture("eth_getTransactionReceipt.json")
    result = fixture_provider.make_request(
        "eth_getTransactionReceipt", [fixture["transactionHash"]]
    )
    assert isinstance(result, dict)
    assert "blockNumber" in result
    assert "block_number" not in result
    seen: set[str] = set()
    _assert_declared_fields(result, RECEIPT_KINDS, "receipt", seen=seen)
    assert "contractAddress" in result
    contract_address = result["contractAddress"]
    assert contract_address is None or (
        isinstance(contract_address, str)
        and contract_address.startswith("0x")
        and len(contract_address) == 42
    )
    seen.add("contractAddress")

    logs = result["logs"]
    assert isinstance(logs, list)
    assert logs
    for index, log in enumerate(logs):
        assert isinstance(log, dict)
        log_seen: set[str] = set()
        _assert_declared_fields(log, LOG_KINDS, f"receipt.logs[{index}]", seen=log_seen)
        assert set(LOG_KINDS) <= log_seen

    from degenbot.types.rpc_types import TransactionReceiptData

    typed = fixture_provider.get_transaction_receipt(fixture["transactionHash"])
    assert isinstance(typed, dict)
    assert set(typed) <= set(TransactionReceiptData.__annotations__), (
        f"typed receipt keys drifted from TransactionReceiptData: "
        f"{sorted(set(typed) - set(TransactionReceiptData.__annotations__))}"
    )
    assert "transaction_hash" in typed
    assert "block_number" in typed
    assert "transactionHash" not in typed
    assert "blockNumber" not in typed
    assert isinstance(typed["transaction_hash"], bytes)
    assert isinstance(typed["block_number"], int)
    assert isinstance(typed["gas_used"], int)
    assert isinstance(typed["effective_gas_price"], int)
    assert isinstance(typed["status"], int)
    assert not isinstance(typed["status"], bool)
    assert isinstance(typed["logs"], list)
    assert typed["logs"]
    assert isinstance(typed["logs"][0]["blockNumber"], int)
    assert isinstance(typed["logs"][0]["topics"], list)
    assert all(isinstance(topic, bytes) for topic in typed["logs"][0]["topics"])
    assert isinstance(typed["logs"][0]["data"], bytes)

    assert set(RECEIPT_KINDS) <= seen


def test_recorded_block_response_decodes_declared_fields_and_both_doors_agree(
    fixture_provider: AlloyProvider,
) -> None:
    fixture = _load_fixture("eth_getBlockByNumber.json")
    block_number = int(fixture["number"], 16)
    raw = fixture_provider.make_request("eth_getBlockByNumber", [fixture["number"], True])
    assert isinstance(raw, dict)
    assert "parentHash" in raw
    assert "parent_hash" not in raw
    seen: set[str] = set()
    _assert_declared_fields(raw, BLOCK_KINDS, "block", seen=seen)
    assert set(BLOCK_KINDS) <= seen

    transactions = raw["transactions"]
    assert isinstance(transactions, list)
    assert transactions
    for index, tx in enumerate(transactions):
        assert isinstance(tx, dict)
        assert isinstance(tx["nonce"], int)
        assert not isinstance(tx["nonce"], bool)
        _assert_declared_fields(tx, TRANSACTION_KINDS, f"block.transactions[{index}]")

    withdrawals = raw["withdrawals"]
    assert isinstance(withdrawals, list)
    assert withdrawals
    for index, withdrawal in enumerate(withdrawals):
        assert isinstance(withdrawal, dict)
        for key, kind in WITHDRAWAL_KINDS.items():
            assert key in withdrawal, f"block.withdrawals[{index}]: missing {key}"
            _assert_kind(withdrawal[key], kind, f"block.withdrawals[{index}].{key}")

    typed = fixture_provider.get_block(block_number)
    assert isinstance(typed, dict)
    for wire_key, typed_key in [
        ("hash", "hash"),
        ("parentHash", "parent_hash"),
        ("sha3Uncles", "sha3_uncles"),
        ("miner", "miner"),
        ("stateRoot", "state_root"),
        ("transactionsRoot", "transactions_root"),
        ("receiptsRoot", "receipts_root"),
        ("logsBloom", "logs_bloom"),
        ("difficulty", "difficulty"),
        ("number", "number"),
        ("gasLimit", "gas_limit"),
        ("gasUsed", "gas_used"),
        ("timestamp", "timestamp"),
        ("extraData", "extra_data"),
        ("mixHash", "mix_hash"),
        ("nonce", "nonce"),
        ("baseFeePerGas", "base_fee_per_gas"),
        ("withdrawalsRoot", "withdrawals_root"),
        ("blobGasUsed", "blob_gas_used"),
        ("excessBlobGas", "excess_blob_gas"),
        ("parentBeaconBlockRoot", "parent_beacon_block_root"),
        ("requestsHash", "requests_hash"),
        ("size", "size"),
    ]:
        raw_value = raw[wire_key]
        typed_value = typed[typed_key]
        assert type(typed_value) is type(raw_value), (
            f"block field {wire_key}/{typed_key}: raw={type(raw_value).__name__} "
            f"typed={type(typed_value).__name__}"
        )
        assert typed_value == raw_value

    typed_tx = typed["transactions"][0]
    raw_tx = transactions[0]
    for wire_key, typed_key in [
        ("hash", "hash"),
        ("blockHash", "block_hash"),
        ("blockNumber", "block_number"),
        ("transactionIndex", "transaction_index"),
        ("chainId", "chain_id"),
        ("from", "from"),
        ("to", "to"),
        ("nonce", "nonce"),
        ("gas", "gas"),
        ("maxFeePerGas", "max_fee_per_gas"),
        ("maxPriorityFeePerGas", "max_priority_fee_per_gas"),
        ("value", "value"),
        ("input", "input"),
        ("r", "r"),
        ("s", "s"),
        ("type", "type"),
        ("v", "v"),
        ("blockTimestamp", "block_timestamp"),
        ("yParity", "y_parity"),
    ]:
        raw_value = raw_tx[wire_key]
        typed_value = typed_tx[typed_key]
        assert type(typed_value) is type(raw_value), (
            f"transaction field {wire_key}/{typed_key}: raw={type(raw_value).__name__} "
            f"typed={type(typed_value).__name__}"
        )
        if wire_key in {"r", "s"}:
            # A node may omit a leading zero in the wire QUANTITY; compare the
            # scalar value rather than its zero-padding width.
            assert int.from_bytes(typed_value, "big") == int.from_bytes(raw_value, "big")
        else:
            assert typed_value == raw_value
