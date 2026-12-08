"""Python's view of the four-layer config cascade (ADR-062 D7/D10).

``degenbot-config`` owns the resolution: an explicit override, the environment,
the operator file, then a declared default, with the winning layer reported.
Python delegates to it, so these tests pin the delegation rather than a second
implementation -- pinning the asymmetry in the process: a Python cascade that
reads an ``[rpc]`` spelling the typed loader refuses therefore
ignores ``DEGENBOT_CONFIG`` entirely.

The file and environment layers are resolution claims, so they are exercised
through ``resolve_hypothetical`` over a captured environment + file; the
``cli`` override and the refusals are per-call and are exercised in-process.
The hypothetical door installs nothing, so the file selection is still a real
test -- ``DEGENBOT_CONFIG`` decides which file the captured environment
resolves, rather than the test re-deriving the path.
"""

from __future__ import annotations

import json
import pathlib
from typing import TYPE_CHECKING, Any

import pytest

from degenbot import config as config_module
from degenbot.bot import Bot
from degenbot.config import (
    RpcNotConfiguredError,
    resolve_chain_id,
    resolve_http_rpc_uri,
    resolve_rpc_uris,
    resolve_ws_rpc_uri,
)
from tests.helpers.bot_factory import offline_provider
from tests.helpers.seam import (
    resolve_hypothetical_chain_id,
    resolve_hypothetical_database_path,
    resolve_hypothetical_node_uri,
    resolved_config,
)

if TYPE_CHECKING:
    from pathlib import Path

# A chain id no operator file, environment, or harness sets, so an in-process
# refusal is genuinely the absence of every layer rather than a leak.
_UNCONFIGURED_CHAIN = 988877


def _refuse_unknown_op(kind: str) -> None:
    """Refuse a probe op the fixture never declared, as the row the fixture compares."""
    raise AssertionError("unknown probe op: " + kind)


def _probe(tmp_path: Path, file_body: str, *ops: list[Any], **env_overrides: str) -> list[dict]:
    """Resolve ``ops`` in-process over a hypothetical environment.

    Every ``DEGENBOT_RPC_*`` / ``DEGENBOT_DEFAULT_CHAIN_ID`` name is absent from
    the captured environment and the XDG homes are pointed into ``tmp_path``, so
    neither the developer's shell nor their ``~/.config`` file can decide a
    layer this test is about. ``DEGENBOT_CONFIG`` names the written file, so the
    file layer is reachable only through the documented selection.
    ``resolve_hypothetical`` is a pure function of this captured environment and
    installs nothing, so a resolution claim needs no fresh interpreter; a
    refusal is reported as ``{"error": "Type: message"}`` so a test can assert on
    the message the operator actually sees.

    Args:
        tmp_path: The per-test scratch directory.
        file_body: The operator file's TOML.
        ops: Probe operations, in order.
        env_overrides: Extra environment names to capture for the probe.

    Returns:
        One result dict per op.

    """
    config_file = tmp_path / "operator.toml"
    config_file.write_text(file_body, encoding="utf-8")
    xdg_config = tmp_path / "xdg-config"
    xdg_state = tmp_path / "xdg-state"
    xdg_config.mkdir(exist_ok=True)
    xdg_state.mkdir(exist_ok=True)

    env: dict[str, str] = {
        "DEGENBOT_CONFIG": str(config_file),
        "XDG_CONFIG_HOME": str(xdg_config),
        "XDG_STATE_HOME": str(xdg_state),
    }
    env.update(env_overrides)

    def _node(chain_id: int, scope: str, node: str | None) -> dict[str, object]:
        resolved = resolve_hypothetical_node_uri(env, None, chain_id, scope, node)
        return {"uri": resolved.uri, "source": resolved.source}

    results: list[dict] = []
    for op in ops:
        kind = op[0]
        # The whole dispatch body is guarded so every refusal lands as a result
        # row the parity fixture compares, not as a probe crash.
        try:  # ruff: ignore[too-many-statements-in-try-clause] -- the dispatch body IS the guarded surface
            if kind == "node":
                results.append(_node(op[1], op[2], op[3]))
            elif kind == "http":
                results.append({"uri": _node(op[1], "request", op[2])["uri"]})
            elif kind == "ws":
                results.append({"uri": _node(op[1], "subscription", op[2])["uri"]})
            elif kind == "pair":
                results.append({
                    "pair": [
                        _node(op[1], "request", op[2])["uri"],
                        _node(op[1], "subscription", op[2])["uri"],
                    ]
                })
            elif kind == "chain":
                resolved = resolve_hypothetical_chain_id(env, None, op[1])
                results.append({"chain_id": resolved.chain_id})
            elif kind == "chain_source":
                resolved = resolve_hypothetical_chain_id(env, None, op[1])
                results.append({"chain_id": resolved.chain_id, "source": resolved.source})
            elif kind == "database":
                resolved = resolve_hypothetical_database_path(env, None, op[1])
                results.append({"path": resolved.path})
            elif kind == "database_source":
                resolved = resolve_hypothetical_database_path(env, None, op[1])
                results.append({"path": resolved.path, "source": resolved.source})
            else:
                _refuse_unknown_op(kind)
        except BaseException as exc:  # ruff: ignore[blind-except] - the message is the assertion
            results.append({"error": type(exc).__name__ + ": " + str(exc)})
    return results


def _nodes_file(
    *,
    http: dict[int, str] | None = None,
    ws: dict[int, str] | None = None,
    ipc: dict[int, str] | None = None,
) -> str:
    """Render an operator file carrying the declared ``[nodes.endpoints]`` lists.

    One ORDERED list per chain, in the order the caller named the transports
    (http, then ws, then ipc) — the list order is the priority.
    """
    lists: dict[int, list[str]] = {}
    for entries in (http, ws, ipc):
        for chain_id, uri in (entries or {}).items():
            lists.setdefault(chain_id, []).append(uri)
    if not lists:
        return ""
    lines = ["[nodes.endpoints]"]
    lines.extend(
        f"{chain_id} = [{', '.join(json.dumps(uri) for uri in uris)}]"
        for chain_id, uris in lists.items()
    )
    return "\n".join(lines) + "\n"


class TestFileLayer:
    """The operator file is the base layer, and ``DEGENBOT_CONFIG`` selects it."""

    def test_file_only_resolution_with_no_environment(self, tmp_path: Path) -> None:
        """Every declared table is read, with nothing exported."""
        # One chain per table, so each op exercises the table it names rather
        # than the transport preference order within a single chain.
        body = _nodes_file(
            http={1: "http://file-http:8545"},
            ws={2: "ws://file-ws:8546"},
            ipc={3: "/tmp/file.ipc"},  # ruff: ignore[hardcoded-temp-file] -- a scratch path the test owns and removes
        )

        from_http, from_ws, from_ipc = _probe(
            tmp_path,
            body,
            ["http", 1, None],
            ["ws", 2, None],
            ["http", 3, None],
        )

        assert from_http == {"uri": "http://file-http:8545"}
        assert from_ws == {"uri": "ws://file-ws:8546"}
        assert from_ipc == {"uri": "/tmp/file.ipc"}  # ruff: ignore[hardcoded-temp-file] -- a scratch path the test owns and removes

    def test_degenbot_config_is_the_selected_file(self, tmp_path: Path) -> None:
        """``DEGENBOT_CONFIG`` names the file; the XDG home is not consulted.

        The pre-0.6 Python cascade re-derived ``$XDG_CONFIG_HOME`` itself and
        so silently ignored this name, which is why a Python-launched bot
        could not take its endpoints from the operator file the console boots
        on.
        """
        xdg_home = tmp_path / "xdg-config"
        xdg_home.mkdir()
        (xdg_home / "degenbot").mkdir()
        (xdg_home / "degenbot" / "config.toml").write_text(
            _nodes_file(http={1: "http://xdg-http:8545"}),
            encoding="utf-8",
        )

        (request,) = _probe(
            tmp_path,
            _nodes_file(http={1: "http://override-http:8545"}),
            ["http", 1, None],
        )

        # The override file's endpoint, not the XDG file's: DEGENBOT_CONFIG
        # selected the file.
        assert request == {"uri": "http://override-http:8545"}

    def test_each_layer_reports_itself_as_the_winner(self, tmp_path: Path) -> None:
        """Every resolution names the layer that supplied the value.

        One probe per environment: the cascade is installed at import, so the
        environment belongs to the interpreter, not to a call.
        """
        body = _nodes_file(http={1: "http://file-http:8545"})

        from_file = _probe(tmp_path, body, ["node", 1, "request", None])[0]
        from_env = _probe(
            tmp_path,
            body,
            ["node", 1, "request", None],
            DEGENBOT_RPC_CHAINID_1="https://env-http:8545",
        )[0]
        from_cli = _probe(tmp_path, body, ["node", 1, "request", "https://cli-http:8545"])[0]

        assert from_file == {"uri": "http://file-http:8545", "source": "file"}
        assert from_env == {"uri": "https://env-http:8545", "source": "env"}
        assert from_cli == {"uri": "https://cli-http:8545", "source": "cli"}

    def test_capabilities_resolve_independently(self, tmp_path: Path) -> None:
        """One capability from the environment, the other from the file.

        The two scopes are not one answer with two names: a session can take
        its read endpoint from an export and its feed endpoint from the file,
        in the same process, from the same installed config.
        """
        body = _nodes_file(
            http={1: "http://file-http:8545"},
            ws={2: "ws://file-ws:8546"},
        )

        env_request, file_subscription, refused, file_request = _probe(
            tmp_path,
            body,
            ["node", 1, "request", None],
            ["node", 2, "subscription", None],
            ["node", 1, "subscription", None],
            ["node", 2, "request", None],
            DEGENBOT_RPC_CHAINID_1="https://env-http:8545",
        )

        assert env_request == {"uri": "https://env-http:8545", "source": "env"}
        assert file_subscription == {"uri": "ws://file-ws:8546", "source": "file"}
        assert "subscription" in refused["error"], "the file HTTP entry is not a feed"
        assert file_request == {"uri": "ws://file-ws:8546", "source": "file"}


class TestScopes:
    """A capability is a transport filter, not a preference order alone."""

    def test_subscription_scope_never_selects_an_http_entry(self, tmp_path: Path) -> None:
        """An HTTP-only file satisfies a read, never a feed."""

        request, subscription = _probe(
            tmp_path,
            _nodes_file(http={1: "http://file-http:8545"}),
            ["http", 1, None],
            ["ws", 1, None],
        )

        assert request == {"uri": "http://file-http:8545"}
        assert "subscription" in subscription["error"]

    def test_an_http_override_does_not_fill_the_subscription_slot(self, tmp_path: Path) -> None:
        """The override is classified too: ``http://`` cannot become a feed."""
        subscription = _probe(
            tmp_path,
            _nodes_file(),
            ["ws", 1, "http://override-http:8545"],
        )[0]

        assert "subscription" in subscription["error"]

    def test_an_ipc_entry_serves_both_scopes(self, tmp_path: Path) -> None:
        """An ipc list entry is a first-class transport in either capability."""

        request, subscription = _probe(
            tmp_path,
            _nodes_file(ipc={1: "/tmp/file.ipc"}),  # ruff: ignore[hardcoded-temp-file] -- a scratch path the test owns and removes
            ["http", 1, None],
            ["ws", 1, None],
        )

        assert request == {"uri": "/tmp/file.ipc"}  # ruff: ignore[hardcoded-temp-file] -- a scratch path the test owns and removes
        assert subscription == {"uri": "/tmp/file.ipc"}  # ruff: ignore[hardcoded-temp-file] -- a scratch path the test owns and removes


class TestNotConfigured:
    """No layer supplied an endpoint: refuse, naming every layer consulted."""

    def test_the_refusal_names_all_four_layers(self) -> None:
        with pytest.raises(RpcNotConfiguredError) as exc_info:
            resolve_http_rpc_uri(_UNCONFIGURED_CHAIN)

        msg = str(exc_info.value)
        assert f"DEGENBOT_RPC_CHAINID_{_UNCONFIGURED_CHAIN}" in msg
        assert f"nodes.endpoints[{_UNCONFIGURED_CHAIN}]" in msg
        assert "explicit node argument" in msg
        assert "there is no localhost default" in msg

    def test_it_stays_a_value_error(self) -> None:
        """Callers that already catch a misconfigured endpoint keep working."""
        with pytest.raises(ValueError):  # ruff: ignore[pytest-raises-too-broad] - the class is the assertion
            resolve_rpc_uris(_UNCONFIGURED_CHAIN)

    def test_the_pair_reports_which_capability_is_missing(self) -> None:
        with pytest.raises(RpcNotConfiguredError) as exc_info:
            resolve_rpc_uris(_UNCONFIGURED_CHAIN, node="https://only-http:8545")

        assert "subscription" in str(exc_info.value)


class TestRetiredOverrideKeywords:
    """The per-transport override keywords are gone, not translated."""

    @pytest.mark.parametrize(
        "fn",
        [resolve_http_rpc_uri, resolve_ws_rpc_uri, resolve_rpc_uris],
    )
    def test_fallback_keywords_are_refused(self, fn: Any) -> None:
        with pytest.raises(TypeError, match="fallback_http") as exc_info:
            fn(1, fallback_http="https://fallback:8545")

        assert "node=" in str(exc_info.value)

    def test_cli_keywords_are_refused(self) -> None:
        with pytest.raises(TypeError, match="cli_http") as exc_info:
            resolve_rpc_uris(1, cli_http="https://from-cli:8545")

        assert "node=" in str(exc_info.value)

    def test_an_unrecognized_keyword_is_a_plain_type_error(self) -> None:
        with pytest.raises(TypeError, match="unexpected keyword argument"):
            resolve_rpc_uris(1, endpoint="https://from-cli:8545")


class TestBotKeywordOverrides:
    """``Bot``'s keywords are the explicit layer, ahead of the file and the env.

    The suite's installed config names chain 1 (via ``tests/ambient_config.toml``
    and the developer's environment), so an override that lands on another chain
    is by construction outranking every configured layer.
    """

    def test_chain_and_database_overrides_beat_every_configured_layer(self, tmp_path: Path) -> None:
        database = tmp_path / "session.db"
        provider = offline_provider(4242)

        with Bot(chain_id=4242, database=str(database), provider=provider) as bot:
            assert bot.chain_id == 4242
            assert bot.database_path == database

    def test_the_node_override_reaches_the_provider_factory(self) -> None:
        """The endpoint the session asks for is the one the factory resolves."""
        recorded: dict[str, object] = {}

        def fake_factory(*, chain_id: int | str | None = None, node: str | None = None) -> Any:
            recorded["chain_id"] = chain_id
            recorded["node"] = node
            return offline_provider(1)

        with Bot(
            node="https://override-http:8545",
            database=":memory:",
            provider_factory=fake_factory,
        ) as bot:
            assert bot.chain_id == resolve_chain_id(None)

        assert recorded["node"] == "https://override-http:8545"

    def test_a_provider_from_another_chain_is_refused(self) -> None:
        from degenbot.exceptions.base import DegenbotValueError

        with (
            pytest.raises(DegenbotValueError, match="wrong chain"),
            Bot(
                chain_id=4242,
                database=":memory:",
                provider=offline_provider(1),
            ),
        ):
            pass


class TestDatabaseAndChainCascade:
    """The chain id and the database path cascade through the same four layers."""

    def test_the_database_path_cascades(self, tmp_path: Path) -> None:
        body = "[database]\npath = " + chr(34) + "/operator/operator.db" + chr(34) + "\n"

        declared = _probe(tmp_path, body, ["database_source", None])[0]
        from_env = _probe(
            tmp_path,
            body,
            ["database_source", None],
            DEGENBOT_DB_PATH=str(tmp_path / "env.db"),
        )[0]
        override = _probe(tmp_path, body, ["database_source", ":memory:"])[0]

        assert declared == {"path": "/operator/operator.db", "source": "file"}
        assert from_env == {"path": str(tmp_path / "env.db"), "source": "env"}
        assert override == {"path": ":memory:", "source": "cli"}

    def test_a_tilde_database_path_is_expanded_by_the_resolver(self, tmp_path: Path) -> None:
        """The file is hand-edited, so a ``~`` is what an operator writes.

        The resolver expands it; left literal it would resolve against the
        process cwd and SQLite could not open the file.
        """
        body = "[database]\npath = " + chr(34) + "~/operator.db" + chr(34) + "\n"

        resolved = _probe(tmp_path, body, ["database", None])[0]

        assert "~" not in resolved["path"]
        assert resolved["path"].startswith(str(pathlib.Path.home()))

    def test_the_session_chain_id_cascades(self, tmp_path: Path) -> None:
        body = "[session]\nchain_id = 8453\n"

        from_file = _probe(tmp_path, body, ["chain_source", None])[0]
        from_env = _probe(
            tmp_path,
            body,
            ["chain_source", None],
            DEGENBOT_DEFAULT_CHAIN_ID="42161",
        )[0]
        override = _probe(tmp_path, body, ["chain_source", "137"])[0]

        assert from_file == {"chain_id": 8453, "source": "file"}
        assert from_env == {"chain_id": 42161, "source": "env"}
        assert override == {"chain_id": 137, "source": "cli"}

    def test_a_non_integer_chain_id_is_refused_by_the_layer_that_owns_the_spelling(
        self,
    ) -> None:
        with pytest.raises(ValueError, match="explicit layer"):
            resolve_chain_id("mainnet")

    def test_the_core_reports_the_file_location(self) -> None:
        """The core owns the XDG/path logic; the module reports its verdict."""
        assert config_module.config_file_path() == resolved_config().config_file_path
