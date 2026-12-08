"""Focused Python binding tests for the owned database chain reader.

`DatabaseChainReader` is the one owned row reader: it acquires ONE chain
observation before it opens `SQLite` and every lookup reuses that observation.
The rows keep the shapes and semantics the retired free functions answered —
chain scoping, missing-row `None`, checksummed addresses, and the graph
edition tuple — with the observation made explicit.
"""

from __future__ import annotations

from typing import TYPE_CHECKING

import pytest

from degenbot.curve.types import NATIVE_COIN_ALL_ES
from degenbot.db import DatabaseChainReader, db_upgrade_database
from tests.helpers.database import sqlite_connection
from tests.helpers.fake_head_node import FakeHeadNode

if TYPE_CHECKING:
    from collections.abc import Iterator
    from pathlib import Path


ADDRESS_A = "0x1111111111111111111111111111111111111111"
ADDRESS_B = "0xC02aaA39b223FE8D0A0e5C4F27eAD9083C756Cc2"
MISSING_ADDRESS = "0x3333333333333333333333333333333333333333"


@pytest.fixture
def node() -> Iterator[FakeHeadNode]:
    """The loopback endpoint the reader acquires its one observation from."""
    fake = FakeHeadNode(chain_id=1)
    try:
        yield fake
    finally:
        fake.close()


def _reader(database_path: Path, chain_id: int, node: FakeHeadNode) -> DatabaseChainReader:
    return DatabaseChainReader(str(database_path), chain_id, node.url)


def _seed_database(path: Path) -> None:
    db_upgrade_database(str(path))
    with sqlite_connection(path) as connection:
        connection.executemany(
            "INSERT INTO erc20_tokens (id, chain, address) VALUES (?, ?, ?)",
            [(1, 1, ADDRESS_A), (2, 1, ADDRESS_B), (3, 10, ADDRESS_A)],
        )
        connection.executemany(
            "INSERT INTO exchanges (id, chain_id, name, active, factory) VALUES (?, ?, ?, ?, ?)",
            [(1, 1, "chain-one", 1, ADDRESS_A), (2, 10, "chain-ten", 1, ADDRESS_A)],
        )
        connection.executemany(
            "INSERT INTO pools "
            "(id, address, chain, kind, token0_id, token1_id, exchange_id) "
            "VALUES (?, ?, ?, ?, ?, ?, ?)",
            [
                (2, ADDRESS_A, 1, "uniswap_v2", 1, 2, 1),
                (7, ADDRESS_B, 1, "uniswap_v3", 1, 2, 1),
                (100, MISSING_ADDRESS, 10, "uniswap_v2", 3, 3, 2),
            ],
        )
        connection.executemany(
            "INSERT INTO pool_managers (id, address, chain, kind, exchange_id) "
            "VALUES (?, ?, ?, ?, ?)",
            [
                (20, ADDRESS_A, 1, "uniswap_v4", 1),
                (21, ADDRESS_A, 10, "uniswap_v4", 2),
            ],
        )
        connection.executemany(
            "INSERT INTO managed_pools (id, kind, manager_id) VALUES (?, ?, ?)",
            [(4, "uniswap_v4", 20), (9, "uniswap_v4", 20), (100, "uniswap_v4", 21)],
        )


def test_token_catalog_preserves_missing_and_chain_semantics(
    tmp_path: Path,
    node: FakeHeadNode,
) -> None:
    path = tmp_path / "tokens.db"
    _seed_database(path)

    assert _reader(path, 1, node).get_token_catalog()["token_ids"] == {
        ADDRESS_A: 1,
        ADDRESS_B: 2,
    }
    assert _reader(path, 10, node).get_token_catalog()["token_ids"] == {ADDRESS_A: 3}
    assert _reader(path, 999, node).get_token_catalog()["token_ids"] == {}


def test_token_catalog_carries_the_protocol_sentinel_rows_distinct_in_order(
    tmp_path: Path,
    node: FakeHeadNode,
) -> None:
    """ADR-097 D4: the V4 `address(0)` row and the Curve all-Es row are separate
    persisted evidence, carried beside the token index from the same cut.
    """

    path = tmp_path / "native.db"
    db_upgrade_database(str(path))
    with sqlite_connection(path) as connection:
        connection.executemany(
            "INSERT INTO erc20_tokens (id, chain, address) VALUES (?, ?, ?)",
            [
                (4, 1, "0x0000000000000000000000000000000000000000"),
                (5, 1, NATIVE_COIN_ALL_ES),
                (6, 1, ADDRESS_B),
            ],
        )

    catalog = _reader(path, 1, node).get_token_catalog()
    assert catalog["native_sentinel_ids"] == [4, 5]
    assert catalog["token_ids"][ADDRESS_B] == 6
    assert _reader(path, 10, node).get_token_catalog()["native_sentinel_ids"] == []


def test_graph_edition_returns_the_v2_v3_v4_chain_fingerprint(
    tmp_path: Path,
    node: FakeHeadNode,
) -> None:
    path = tmp_path / "graph.db"
    _seed_database(path)

    assert _reader(path, 1, node).get_graph_edition() == (2, 7, 2, 9)
    assert _reader(path, 10, node).get_graph_edition() == (1, 100, 1, 100)
    assert _reader(path, 999, node).get_graph_edition() == (0, 0, 0, 0)


def test_exchange_rows_answer_by_id_and_by_name_within_the_reader_chain(
    tmp_path: Path,
    node: FakeHeadNode,
) -> None:
    path = tmp_path / "exchanges.db"
    _seed_database(path)
    reader = _reader(path, 1, node)

    own = reader.get_exchange(1)
    assert own is not None
    assert (own.id, own.chain_id, own.name) == (1, 1, "chain-one")
    assert own.factory == ADDRESS_A, "the factory address keeps its checksum"

    assert reader.get_exchange(2) is None, "exchange 2 belongs to another chain"

    named = reader.get_exchange_by_name("chain-one")
    assert named is not None
    assert named.id == 1
    assert reader.get_exchange_by_name("chain-ten") is None, "another chain's namesake"
    assert reader.get_exchange_by_name("absent") is None


def test_pool_row_is_chain_scoped(tmp_path: Path, node: FakeHeadNode) -> None:
    path = tmp_path / "pools.db"
    _seed_database(path)

    row = _reader(path, 1, node).get_pool_row(ADDRESS_A)
    assert row is not None
    assert (row.id, row.chain, row.kind) == (2, 1, "uniswap_v2")

    assert _reader(path, 10, node).get_pool_row(ADDRESS_A) is None, (
        "another chain stores no such pool"
    )

    other_chain = _reader(path, 10, node).get_pool_row(MISSING_ADDRESS)
    assert other_chain is not None
    assert other_chain.id == 100
    assert _reader(path, 1, node).get_pool_row(MISSING_ADDRESS) is None
    with pytest.raises(ValueError, match="Invalid address"):
        _reader(path, 1, node).get_pool_row("not-an-address")


def test_construction_acquires_one_head_pair_and_every_read_reuses_it(
    tmp_path: Path,
    node: FakeHeadNode,
) -> None:
    """One latest/finalized pair, read once; no lookup issues further RPC."""
    path = tmp_path / "reuse.db"
    _seed_database(path)

    reader = _reader(path, 1, node)
    assert sorted(node.tag_reads) == ["finalized", "latest"]
    reads_at_construction = list(node.tag_reads)

    reader.get_discovery_rows()
    reader.get_token_catalog()
    reader.get_graph_edition()
    reader.get_exchange(1)
    reader.get_exchange_by_name("chain-one")
    reader.get_pool_row(ADDRESS_A)

    assert node.tag_reads == reads_at_construction


def test_observation_acquisition_precedes_the_database_open(
    tmp_path: Path,
    node: FakeHeadNode,
) -> None:
    """A database SQLite cannot open still reports the open; an unreachable
    endpoint reports the observation instead — so the observation is first.
    """

    with pytest.raises(ValueError, match="cannot open database at"):
        DatabaseChainReader(str(tmp_path), 1, node.url)
    assert node.tag_reads, "the observation was acquired before the open refused"

    # The case pins that the refusal is NOT the open failure, so no single
    # message pattern can express it.
    with pytest.raises(ValueError) as unreachable:  # ruff: ignore[pytest-raises-too-broad]
        DatabaseChainReader(str(tmp_path), 1, "http://127.0.0.1:1")
    assert "cannot open database at" not in str(unreachable.value)


def test_open_and_parse_failures_are_loud(tmp_path: Path, node: FakeHeadNode) -> None:
    foreign_db = tmp_path / "foreign.db"
    foreign_db.write_text("not a sqlite database")
    with pytest.raises(ValueError, match="cannot open database at"):
        _reader(foreign_db, 1, node)
