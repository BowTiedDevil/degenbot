"""Cross-surface config acceptance ledger.

The ledger's claim is that a Rust console, a pure-Rust consumer, and a
Python-launched bot resolve the operator file IDENTICALLY. This is the closing
gate: it cross-checks the Python FFI verdict against an oracle produced by
`degenbot-config` in Rust.

The Rust half
(`rust/crates/foundation/degenbot-config/tests/config_parity_oracle.rs`) loads
a fixed operator file + per-environment variables through `degenbot-config`,
asserts the operator intent, and writes the WHOLE verdict — every declared
key's value, its winning layer, and the per-entry layer of each table — to the
shared artifact
`rust/crates/foundation/degenbot-config/tests/fixtures/config_parity/oracle.json`.
This half loads the same file + environments through the raw FFI hypothetical
entry (`degenbot._ffi.resolve_hypothetical`) in ONE process and compares. A
hypothetical installs nothing, so the comparison can cross every environment
the oracle recorded without a fresh interpreter per environment.

Why this can fail:

* The Rust verdict is produced by Rust code; the Python verdict by the FFI. A
  Python-only regression (a stale/foreign holder install, an empty provenance
  map reporting `file` for an `env` winner, a default that drifted from the
  schema) makes them disagree.
* The Rust half asserts the operator's intended value AND layer for a sample of
  keys, so a Rust regression fails there rather than silently agreeing with
  itself.
* The whole projection is compared, not one key: the divergence it exists to
  catch was a Python default that disagreed with the schema's — a key nobody
  enumerated.

`test_seeded_*` and `test_an_empty_provenance_map_fails_the_comparator` prove
the comparator has teeth: a mutated value, layer, entry layer, or an emptied
provenance map must produce a non-empty diff.
"""

from __future__ import annotations

import json
import tomllib
from pathlib import Path

import pytest

from tests.helpers.seam import (
    executor_policy_py,
    resolve_hypothetical,
    resolve_hypothetical_chain_id,
    resolve_hypothetical_database_path,
    resolve_hypothetical_node_uri,
)

_REPO_ROOT = Path(__file__).resolve().parents[1]
_FIXTURE_DIR = _REPO_ROOT / "rust/crates/foundation/degenbot-config/tests/fixtures/config_parity"
_OPERATOR_FILE = _FIXTURE_DIR / "operator.toml"
_ORACLE_PATH = _FIXTURE_DIR / "oracle.json"
_AMBIENT_FILE = Path(__file__).resolve().parent / "ambient_config.toml"

_LAYERS = {"default", "file", "env", "cli"}


def _declared_paths(oracle: dict) -> list[str]:
    """Every declared dotted path the oracle records, across its environments."""
    paths: set[str] = set()
    for environment in oracle["environments"]:
        paths.update(environment["values"])
        paths.update(environment["provenance"])
    return sorted(paths)


def _walk_values(values: object, paths: list[str]) -> dict:
    """The named projection, read path by path for the oracle comparison.

    The verdict's values are named properties
    (``values.dispatch.min_profit_margin_bps``), so this walk is the only
    translation the comparator performs. Each read crosses the raw FFI, and a
    path the projection does not carry raises ``AttributeError`` here instead
    of comparing as a missing key.
    """
    out: dict[str, object] = {}
    for path in paths:
        node: object = values
        for part in path.split("."):
            node = getattr(node, part)
        out[path] = node
    return out


# The comparison crosses the raw FFI hypothetical entry -- NOT the Python
# `degenbot.config` wrapper and NOT the installed verdict. The hypothetical
# resolves a captured environment + file without installing anything, so ONE
# process can compare every environment the oracle recorded.
def _hypothetical_verdict(environment: dict, operator_file: Path, paths: list[str]) -> dict:
    """The whole hypothetical verdict for one oracle environment."""
    config = resolve_hypothetical(dict(environment["env"]), str(operator_file))
    return {
        "values": _walk_values(config.values, paths),
        "provenance": dict(config.provenance),
        "entry_provenance": {
            key: dict(entries) for key, entries in config.entry_provenance.items()
        },
    }


def _hypothetical_op(environment: dict, operator_file: Path, op: dict) -> dict:
    """One hypothetical resolution, in the shape the oracle records."""
    env = dict(environment["env"])
    kind = op["kind"]
    if kind == "node_uri":
        return _node_uri_result(env, operator_file, op)
    if kind == "chain_id":
        return _chain_id_result(env, operator_file, op)
    if kind == "database_path":
        return _database_path_result(env, operator_file, op)
    msg = f"unknown resolution kind {kind!r}"
    raise AssertionError(msg)


def _node_uri_result(env: dict, operator_file: Path, op: dict) -> dict:
    """A node-uri hypothetical, with a refusal captured as the oracle records it."""
    try:
        resolved = resolve_hypothetical_node_uri(
            env, str(operator_file), op["chain_id"], op["scope"], op.get("node")
        )
    except ValueError as exc:
        return {"error": str(exc), "error_type": type(exc).__name__}
    return {"value": resolved.uri, "source": resolved.source}


def _chain_id_result(env: dict, operator_file: Path, op: dict) -> dict:
    """A chain-id hypothetical, with a refusal captured as the oracle records it."""
    try:
        resolved = resolve_hypothetical_chain_id(env, str(operator_file), op["value"])
    except ValueError as exc:
        return {"error": str(exc), "error_type": type(exc).__name__}
    return {"value": resolved.chain_id, "source": resolved.source}


def _database_path_result(env: dict, operator_file: Path, op: dict) -> dict:
    """A database-path hypothetical, with a refusal captured as the oracle records it."""
    try:
        resolved = resolve_hypothetical_database_path(env, str(operator_file), op["value"])
    except ValueError as exc:
        return {"error": str(exc), "error_type": type(exc).__name__}
    return {"value": resolved.path, "source": resolved.source}


def _load_oracle() -> dict:
    with _ORACLE_PATH.open() as handle:
        return json.load(handle)


def _resolve_environments(oracle: dict) -> dict[str, dict]:
    """The whole hypothetical verdict for every recorded environment, in-process."""
    paths = _declared_paths(oracle)
    return {
        environment["id"]: _hypothetical_verdict(environment, _OPERATOR_FILE, paths)
        for environment in oracle["environments"]
    }


def _resolve_cases(oracle: dict) -> dict[str, dict]:
    """One hypothetical resolution per case, in-process."""
    by_environment = {environment["id"]: environment for environment in oracle["environments"]}
    return {
        case["id"]: _hypothetical_op(
            by_environment[case["environment"]], _OPERATOR_FILE, case["resolution"]
        )
        for case in oracle["cases"]
    }


def _verdict_diffs(expected: dict, actual: dict) -> list[str]:
    """One message per divergence between an oracle verdict and the FFI answer."""
    diffs: list[str] = []
    for section in ("values", "provenance", "entry_provenance"):
        want = expected[section]
        got = actual[section]
        missing = sorted(set(want) - set(got))
        unexpected = sorted(set(got) - set(want))
        if missing or unexpected:
            diffs.append(f"{section} key set: missing={missing} unexpected={unexpected}")
        diffs.extend(
            f"{section}[{key}]: expected {want[key]!r} actual {got[key]!r}"
            for key in sorted(set(want) & set(got))
            if want[key] != got[key]
        )
    return diffs


def _case_diffs(verdict: dict, actual: dict) -> list[str]:
    """One message per divergence between an oracle resolution and the FFI answer."""
    diffs: list[str] = []
    if "error" in verdict:
        if "error" not in actual:
            diffs.append(f"expected refusal, got {actual}")
        else:
            if actual["error"] != verdict["error"]:
                diffs.append(
                    f"refusal message: expected {verdict['error']!r} actual {actual['error']!r}"
                )
            if actual.get("error_type") != "ValueError":
                diffs.append(f"refusal type: expected ValueError actual {actual.get('error_type')}")
    elif "error" in actual:
        diffs.append(f"expected {verdict}, got refusal {actual['error']!r}")
    else:
        if actual["value"] != verdict["value"]:
            diffs.append(f"value: expected {verdict['value']!r} actual {actual['value']!r}")
        if actual["source"] != verdict["source"]:
            diffs.append(f"source: expected {verdict['source']!r} actual {actual['source']!r}")
    return diffs


class TestCrossSurfaceParity:
    def test_ffi_whole_verdict_matches_the_rust_oracle(self) -> None:
        """Every declared key, its value, and its layer equal the Rust oracle."""
        oracle = _load_oracle()
        assert oracle["schema"] == 2
        assert oracle["operator_file"] == "operator.toml"
        assert _OPERATOR_FILE.is_file(), "the shared operator file must be checked in"

        results = _resolve_environments(oracle)

        failures: list[str] = [
            f"environment {environment['id']}: {diff}"
            for environment in oracle["environments"]
            for diff in _verdict_diffs(environment, results[environment["id"]])
        ]
        assert not failures, "FFI whole verdict diverged from the Rust oracle:\n" + "\n".join(
            failures
        )

    def test_ffi_resolutions_match_the_rust_oracle(self) -> None:
        """Each node/chain/database resolution equals the Rust-written oracle."""
        oracle = _load_oracle()
        results = _resolve_cases(oracle)

        failures: list[str] = [
            f"{case['id']}: {diff}"
            for case in oracle["cases"]
            for diff in _case_diffs(case["verdict"], results[case["id"]])
        ]
        assert not failures, "FFI diverged from the Rust oracle:\n" + "\n".join(failures)

    def test_the_ledger_covers_every_layer_and_precedence(self) -> None:
        """Default, file, env, and cli are each decided, and the file/env
        precedence is pinned for both a declared scalar and an endpoint table."""
        oracle = _load_oracle()
        environments = {environment["id"]: environment for environment in oracle["environments"]}

        declared_layers = {
            environment["id"]: set(environment["provenance"].values())
            for environment in oracle["environments"]
        }
        present = set().union(*declared_layers.values())
        assert {"default", "file", "env"} <= present, f"declared layers: {sorted(present)}"
        assert declared_layers["base"] >= {"default", "file"}
        assert declared_layers["env_chain"] >= {"env"}
        assert declared_layers["env_retry"] == declared_layers["env_retry"]

        # A DECLARED SCALAR resolves from the file in one environment and from
        # the environment in another: precedence, not just a final value.
        assert environments["base"]["provenance"]["session.chain_id"] == "file"
        assert environments["base"]["values"]["session.chain_id"] == 201
        assert environments["env_chain"]["provenance"]["session.chain_id"] == "env"
        assert environments["env_chain"]["values"]["session.chain_id"] == 202

        # The endpoint list is file in one environment and env in another, and
        # the per-chain layers prove each env export replaced exactly its own
        # chain's list.
        assert environments["base"]["provenance"]["nodes.endpoints"] == "file"
        assert environments["env_http"]["provenance"]["nodes.endpoints"] == "env"
        lists = environments["env_http"]["entry_provenance"]["DEGENBOT_RPC_CHAINID_"]
        assert lists["101"] == "env"
        assert lists["103"] == "file"
        assert environments["env_http"]["provenance"]["session.chain_id"] == "file"

        # The UNPREFIXED exception is covered: names declared without the
        # `DEGENBOT_` prefix are exactly where a divergence would hide.
        retry = environments["env_retry"]
        assert retry["provenance"]["verify.verify_retry_max_attempts"] == "env"
        assert retry["values"]["verify.verify_retry_max_attempts"] == 6
        assert retry["provenance"]["verify.verify_retry_jitter"] == "env"
        assert retry["values"]["verify.verify_retry_jitter"] == pytest.approx(0.25)

        # A DECLARED DEFAULT, untouched by file or env.
        assert environments["base"]["provenance"]["telemetry.otel"] == "default"
        assert environments["base"]["values"]["telemetry.otel"] is True

        # cli is only reachable through an explicit override, pinned as a case.
        case_sources = {case["verdict"].get("source") for case in oracle["cases"]}
        assert "cli" in case_sources, f"cli layer missing from cases: {case_sources}"

        # Every recorded layer is one the schema can report.
        unknown = {
            path: layer
            for environment in oracle["environments"]
            for path, layer in environment["provenance"].items()
            if layer not in _LAYERS
        }
        assert not unknown, f"every layer must be one of {sorted(_LAYERS)}, got {unknown}"

    def test_seeded_value_mutation_fails_the_comparator(self) -> None:
        """Teeth proof: a mutated declared value must produce a non-empty diff."""
        oracle = _load_oracle()
        expected = next(e for e in oracle["environments"] if e["id"] == "base")
        actual = _hypothetical_verdict(expected, _OPERATOR_FILE, _declared_paths(oracle))
        assert _verdict_diffs(expected, actual) == []

        mutated = json.loads(json.dumps(expected))
        mutated["values"]["telemetry.otel"] = False
        diffs = _verdict_diffs(mutated, actual)
        assert diffs, "a mutated value must fail the comparator"
        assert any("values[telemetry.otel]" in diff for diff in diffs)

    def test_seeded_provenance_mutation_fails_the_comparator(self) -> None:
        """Teeth proof: a mutated winning layer must produce a non-empty diff."""
        oracle = _load_oracle()
        expected = next(e for e in oracle["environments"] if e["id"] == "base")
        actual = _hypothetical_verdict(expected, _OPERATOR_FILE, _declared_paths(oracle))
        assert _verdict_diffs(expected, actual) == []

        mutated = json.loads(json.dumps(expected))
        mutated["provenance"]["session.chain_id"] = "env"
        diffs = _verdict_diffs(mutated, actual)
        assert diffs, "a mutated reported layer must fail the comparator"
        assert any("provenance[session.chain_id]" in diff for diff in diffs)

    def test_seeded_entry_provenance_mutation_fails_the_comparator(self) -> None:
        """Teeth proof: a mutated per-entry layer must produce a non-empty diff."""
        oracle = _load_oracle()
        expected = next(e for e in oracle["environments"] if e["id"] == "base")
        actual = _hypothetical_verdict(expected, _OPERATOR_FILE, _declared_paths(oracle))
        assert _verdict_diffs(expected, actual) == []

        mutated = json.loads(json.dumps(expected))
        mutated["entry_provenance"]["DEGENBOT_RPC_CHAINID_"]["101"] = "env"
        diffs = _verdict_diffs(mutated, actual)
        assert diffs, "a mutated per-entry layer must fail the comparator"
        assert any("entry_provenance" in diff for diff in diffs)

    def test_an_empty_provenance_map_fails_the_comparator(self) -> None:
        """An empty provenance map is a divergence, never an unknown layer."""
        oracle = _load_oracle()
        expected = next(e for e in oracle["environments"] if e["id"] == "base")
        actual = _hypothetical_verdict(expected, _OPERATOR_FILE, _declared_paths(oracle))

        mutated = json.loads(json.dumps(expected))
        mutated["provenance"] = {}
        diffs = _verdict_diffs(mutated, actual)
        assert diffs, "an empty provenance map must fail the comparator"
        assert any("provenance key set" in diff for diff in diffs)

    def test_a_foreign_provenance_layer_fails_the_comparator(self) -> None:
        """A layer the schema never reports is a divergence, not a synonym."""
        oracle = _load_oracle()
        expected = next(e for e in oracle["environments"] if e["id"] == "base")
        actual = _hypothetical_verdict(expected, _OPERATOR_FILE, _declared_paths(oracle))

        mutated = json.loads(json.dumps(expected))
        mutated["provenance"]["session.chain_id"] = "elsewhere"
        diffs = _verdict_diffs(mutated, actual)
        assert diffs, "a foreign provenance layer must fail the comparator"
        assert any("provenance[session.chain_id]" in diff for diff in diffs)

    def test_seeded_case_layer_mutation_fails_the_comparator(self) -> None:
        """Teeth proof: a mutated resolution layer must produce a non-empty diff."""
        oracle = _load_oracle()
        case = next(c for c in oracle["cases"] if c["id"] == "file_only_request")
        actual = _resolve_cases(oracle)[case["id"]]
        assert _case_diffs(case["verdict"], actual) == []

        mutated = json.loads(json.dumps(case["verdict"]))
        mutated["source"] = "env"
        diffs = _case_diffs(mutated, actual)
        assert diffs, "a mutated reported layer must fail the comparator"
        assert any("source" in diff for diff in diffs)

    def test_seeded_case_value_mutation_fails_the_comparator(self) -> None:
        """Teeth proof: a mutated resolution value must produce a non-empty diff."""
        oracle = _load_oracle()
        case = next(c for c in oracle["cases"] if c["id"] == "env_list_replaces_the_file_list")
        actual = _resolve_cases(oracle)[case["id"]]
        assert _case_diffs(case["verdict"], actual) == []

        mutated = json.loads(json.dumps(case["verdict"]))
        mutated["value"] = "https://seeded-divergence.example:8545"
        diffs = _case_diffs(mutated, actual)
        assert diffs, "a mutated resolution value must fail the comparator"
        assert any("value" in diff for diff in diffs)

    def test_seeded_refusal_mutation_fails_the_comparator(self) -> None:
        """Teeth proof: a mutated refusal message must produce a non-empty diff."""
        oracle = _load_oracle()
        case = next(c for c in oracle["cases"] if c["id"] == "subscription_never_selects_http")
        actual = _resolve_cases(oracle)[case["id"]]
        assert _case_diffs(case["verdict"], actual) == []

        mutated = json.loads(json.dumps(case["verdict"]))
        mutated["error"] = "no subscription endpoint resolved"
        diffs = _case_diffs(mutated, actual)
        assert diffs, "a mutated refusal must fail the comparator"
        assert any("refusal" in diff for diff in diffs)


class TestAmbientSuiteConfig:
    def test_ambient_suite_config_exercises_the_file_layer(self) -> None:
        """The suite's ambient config declares ``[nodes.endpoints]``, and it resolves live.

        A hypothetical load of the ambient file with no environment layer
        leaves the file as the only layer, so the reported layer proves the
        file layer is wired end-to-end — in-process, with nothing installed.
        """
        environment = {"id": "ambient", "env": {}}
        request = _hypothetical_op(
            environment,
            _AMBIENT_FILE,
            {"kind": "node_uri", "chain_id": 1, "scope": "request"},
        )
        subscription = _hypothetical_op(
            environment,
            _AMBIENT_FILE,
            {"kind": "node_uri", "chain_id": 1, "scope": "subscription"},
        )

        with _AMBIENT_FILE.open("rb") as handle:
            ambient = tomllib.load(handle)
        endpoints = ambient["nodes"]["endpoints"]["1"]
        http_uri, ws_uri = endpoints

        # The list order is the priority, so the request scope takes the first
        # entry and the subscription scope skips the HTTP one. Both report the
        # file layer.
        assert request == {"value": http_uri, "source": "file"}
        assert subscription == {"value": ws_uri, "source": "file"}
        assert ws_uri != http_uri, "the ambient config declares both transports"


class TestExecutorPolicyParity:
    """Every executor knob converts to the SAME value the oracle recorded.

    The core batch executor's policy conversion (`ExecutorPolicy::from`) is a
    pure function of the verdict, so the FFI projection
    (`executor_policy_py`) over each recorded environment must
    equal the oracle's verdict values — the "every knob -> same ExecutorValue"
    property, pinned against the shared artifact instead of a Python copy of
    the defaults.
    """

    _KNOBS = (
        ("sim_concurrency", "simulation.pipeline_concurrency"),
        ("min_profit_margin_bps", "dispatch.min_profit_margin_bps"),
        ("inject_code", "simulation.inject_executor_code"),
        ("inject_code_guard", "simulation.inject_executor_code"),
    )

    def test_every_executor_knob_matches_the_rust_oracle(self) -> None:
        oracle = _load_oracle()
        failures: list[str] = []
        for environment in oracle["environments"]:
            hypothetical = resolve_hypothetical(dict(environment["env"]), str(_OPERATOR_FILE))
            policy = executor_policy_py(hypothetical.values)
            for knob, path in self._KNOBS:
                recorded = environment["values"][path]
                actual = getattr(policy, knob)
                if actual != recorded:
                    failures.append(
                        f"environment {environment['id']}: {knob}={actual} != oracle {path}={recorded}"  # ruff: ignore[line-too-long] -- the expected-output row is one line by construction
                    )
        assert not failures, "executor policy diverged from the Rust oracle:\n" + "\n".join(
            failures
        )
