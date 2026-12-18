"""Fixture DDL parity (scripts/refresh_db_fixtures.py).

A fixture that silently lacks an owned projection table is a divergence, not a
waiver: the parity check exists to prove every owned table matches the fresh
head DDL, so absence must be reported.
"""

from __future__ import annotations

import sqlite3
from pathlib import Path

from tests.repo_script import load_script

_REPO_ROOT = Path(__file__).resolve().parents[1]
_SCRIPT = _REPO_ROOT / "scripts" / "refresh_db_fixtures.py"


def _module():
    return load_script("refresh_db_fixtures", _SCRIPT)


def _fixture(path: Path) -> Path:
    connection = sqlite3.connect(path)
    try:
        connection.execute("CREATE TABLE unrelated (id INTEGER PRIMARY KEY)")
        connection.commit()
    finally:
        connection.close()
    return path


def test_ddl_parity_reports_an_owned_table_missing_from_the_fixture(tmp_path: Path) -> None:
    refresh = _module()
    path = _fixture(tmp_path / "fixture.db")
    head = {
        table: f"CREATE TABLE {table} (id INTEGER PRIMARY KEY)" for table in refresh._PARITY_TABLES
    }

    problems, checked = refresh._ddl_parity(path, [], head)

    assert checked == len(refresh._PARITY_TABLES)
    assert [problem.split(":", 1)[0] for problem in problems] == sorted(refresh._PARITY_TABLES)
    assert all("absent from the fixture DDL" in problem for problem in problems)


def test_ddl_parity_accepts_a_present_matching_owned_table(tmp_path: Path) -> None:
    refresh = _module()
    owned = refresh._PARITY_TABLES[0]
    ddl = f"CREATE TABLE {owned} (id INTEGER PRIMARY KEY)"
    path = _fixture(tmp_path / "fixture.db")
    connection = sqlite3.connect(path)
    try:
        connection.execute(ddl)
        connection.commit()
    finally:
        connection.close()
    head = dict.fromkeys(refresh._PARITY_TABLES, ddl)

    problems, checked = refresh._ddl_parity(path, [], head)

    assert checked == len(refresh._PARITY_TABLES)
    assert not any(problem.startswith(f"{owned}:") for problem in problems)
    assert len(problems) == len(refresh._PARITY_TABLES) - 1
