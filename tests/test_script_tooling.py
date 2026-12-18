"""The scripts that turn cargo metadata and a diff into a shell-consumable test filter.

The mapping is a pure function over a metadata payload and the diff's change rows, so it is
proven here rather than through a shell pipeline: the pre-push tier's test
selection is only as trustworthy as this mapping.
"""

from __future__ import annotations

import json
import pathlib
from types import SimpleNamespace

import pytest

_ROOT = pathlib.Path(__file__).resolve().parents[1]


from tests.repo_script import load_script

rap = load_script("rust_affected_packages", _ROOT / "scripts" / "rust_affected_packages.py")
cmf = load_script("cargo_metadata_field", _ROOT / "scripts" / "cargo_metadata_field.py")

_METADATA = {
    "packages": [
        {
            "name": "degenbot-pools",
            "manifest_path": "/repo/rust/crates/foundation/degenbot-pools/Cargo.toml",
        },
        {"name": "degenbot-solver-lab", "manifest_path": "/repo/rust/tools/solver-lab/Cargo.toml"},
        {"name": "outside", "manifest_path": "/elsewhere/Cargo.toml"},
    ]
}


def test_a_crate_source_maps_to_its_package() -> None:
    selected = rap.affected_packages(
        _METADATA,
        _modified("rust/crates/foundation/degenbot-pools/src/solve/runtime.rs"),
        pathlib.Path("/repo"),
    )
    assert selected == ["degenbot-pools"]


def test_a_package_manifest_maps_to_its_package() -> None:
    selected = rap.affected_packages(
        _METADATA, _modified("rust/tools/solver-lab/Cargo.toml"), pathlib.Path("/repo")
    )
    assert selected == ["degenbot-solver-lab"]


def test_a_non_rust_path_selects_nothing() -> None:
    selected = rap.affected_packages(
        _METADATA, _modified(".github/workflows/ci.yml"), pathlib.Path("/repo")
    )
    assert selected == []


def test_selection_is_deduplicated_and_sorted() -> None:
    selected = rap.affected_packages(
        _METADATA,
        _modified(
            "rust/tools/solver-lab/src/bin/x/main.rs",
            "rust/crates/foundation/degenbot-pools/src/lib.rs",
            "rust/crates/foundation/degenbot-pools/Cargo.toml",
        ),
        pathlib.Path("/repo"),
    )
    assert selected == ["degenbot-pools", "degenbot-solver-lab"]


def test_a_package_outside_the_root_is_not_a_candidate() -> None:
    selected = rap.affected_packages(
        _METADATA, _modified("outside/src/lib.rs"), pathlib.Path("/repo")
    )
    assert selected == []


def _member(
    name: str, directory: str, *declared: dict[str, object], root: str | pathlib.Path = "/repo"
) -> dict[str, object]:
    """Build one synthetic `cargo metadata` package entry under `root`.

    Args:
        name: The package name Cargo reports, aliases notwithstanding.
        directory: The repo-relative directory holding the manifest.
        declared: The dependencies the package declares, one dict per edge.
        root: The repository root the manifest path is made absolute against.

    Returns:
        A package object shaped like a `cargo metadata --no-deps` entry.
    """
    package: dict[str, object] = {
        "name": name,
        "manifest_path": f"{root}/{directory}/Cargo.toml",
    }
    if declared:
        package["dependencies"] = list(declared)
    return package


_NESTED = {
    "packages": [
        _member("engine", "rust/engine"),
        _member("backend", "rust/engine/backend"),
    ]
}

# The nested pair plus a package that declares the nested one, so a direct hit
# has both a parent directory and a reverse edge to get wrong.
_WORKSPACE = {
    "packages": [
        _member("engine", "rust/engine"),
        _member("backend", "rust/engine/backend"),
        _member(
            "codegen",
            "rust/engine/codegen",
            {"name": "backend", "rename": "evm2_jit_backend", "kind": None},
        ),
    ]
}

_GLOBAL_INPUTS = [
    "rust/Cargo.toml",
    "rust/Cargo.lock",
    "rust/.config/nextest.toml",
    "rust-toolchain.toml",
    ".cargo/config.toml",
    "pyproject.toml",
]

_EDGE_DECLARATIONS = [
    pytest.param({"name": "core", "kind": None}, id="normal"),
    pytest.param({"name": "core", "kind": "dev"}, id="dev"),
    pytest.param({"name": "core", "kind": "build"}, id="build"),
    pytest.param({"name": "core", "kind": None, "optional": True}, id="optional"),
    pytest.param({"name": "core", "kind": "dev", "target": "cfg(unix)"}, id="target"),
]


def _completed(returncode: int, stdout: str = "", stderr: str = "") -> SimpleNamespace:
    """Stand in for the attributes this module reads off a completed process."""
    return SimpleNamespace(returncode=returncode, stdout=stdout, stderr=stderr)


def _modified(*paths: str) -> list[rap.Change]:
    """Build the change rows of a diff that keeps every `paths` entry in the tree.

    Args:
        paths: Repo-relative paths the diff modifies in place.

    Returns:
        One modified change row per path.
    """
    return [rap.Change("M", path) for path in paths]


def test_a_nested_member_owns_its_own_directory() -> None:
    selected = rap.affected_packages(
        _NESTED, _modified("rust/engine/backend/src/lib.rs"), pathlib.Path("/repo")
    )
    assert selected == ["backend"]


def test_a_directly_touched_package_selects_its_dependents() -> None:
    selected = rap.affected_packages(
        _WORKSPACE, _modified("rust/engine/backend/src/lib.rs"), pathlib.Path("/repo")
    )
    assert selected == ["backend", "codegen"]


def test_selection_closes_over_multi_level_dependent_chains() -> None:
    metadata = {
        "packages": [
            _member("core", "rust/core"),
            _member("mid", "rust/mid", {"name": "core", "kind": None}),
            _member("top", "rust/top", {"name": "mid", "kind": "dev"}),
        ]
    }
    selected = rap.affected_packages(
        metadata,
        _modified("rust/core/src/lib.rs", "rust/mid/Cargo.toml"),
        pathlib.Path("/repo"),
    )
    assert selected == ["core", "mid", "top"]


@pytest.mark.parametrize("declared", _EDGE_DECLARATIONS)
def test_every_declared_edge_kind_carries_selection(declared: dict[str, object]) -> None:
    metadata = {
        "packages": [
            _member("core", "rust/core"),
            _member("dependent", "rust/dependent", declared, {"name": "serde", "kind": None}),
        ]
    }
    selected = rap.affected_packages(
        metadata, _modified("rust/core/src/lib.rs"), pathlib.Path("/repo")
    )
    assert selected == ["core", "dependent"]


@pytest.mark.parametrize("path", _GLOBAL_INPUTS)
def test_a_global_build_input_selects_every_member(path: str) -> None:
    selected = rap.affected_packages(_WORKSPACE, _modified(path), pathlib.Path("/repo"))
    assert selected == [
        "backend",
        "codegen",
        "engine",
    ]


def test_a_shared_test_surface_selects_the_member_that_runs_it() -> None:
    """The config crate's tests execute `scripts/env_surface.py`.

    A gate that shells out to a script is only as current as that script, so the
    edit selects that member -- and only it: no build reads the script, so the
    dependents are not one script edit older.
    """
    metadata = {
        "packages": [
            _member("degenbot-config", "rust/crates/foundation/degenbot-config"),
            _member(
                "degenbot-core",
                "rust/crates/foundation/degenbot-core",
                {"name": "degenbot-config", "kind": None},
            ),
        ]
    }

    selected = rap.affected_packages(
        metadata, _modified("scripts/env_surface.py"), pathlib.Path("/repo")
    )

    assert selected == ["degenbot-config"]


def test_a_cross_package_rename_selects_both_ownerships() -> None:
    selected = rap.affected_packages(
        _WORKSPACE,
        [
            rap.Change("D", "rust/engine/backend/src/moved.rs"),
            rap.Change("A", "rust/engine/codegen/src/moved.rs"),
        ],
        pathlib.Path("/repo"),
    )
    assert selected == ["backend", "codegen"]


def test_an_empty_diff_selects_nothing() -> None:
    assert rap.affected_packages(_WORKSPACE, [], pathlib.Path("/repo")) == []


@pytest.mark.parametrize("path", ["rust/README.md", "rust/tools/README.md"])
def test_documentation_under_rust_selects_nothing(path: str) -> None:
    assert rap.affected_packages(_WORKSPACE, _modified(path), pathlib.Path("/repo")) == []


def test_an_unmapped_rust_path_refuses_selection() -> None:
    with pytest.raises(rap.SelectionRefused, match="rust/tools/notes"):
        rap.affected_packages(_WORKSPACE, _modified("rust/tools/notes.toml"), pathlib.Path("/repo"))


def test_a_deleted_unmapped_rust_path_selects_every_member() -> None:
    """A deletion leaves no owner behind to declare itself.

    The tree that owned the path may have gone with it, and the members that
    consumed it can only show up through their own changed files. Incomplete
    knowledge must not read as "no test needs to run", so the closure is every
    member -- the same over-approximation a global build input earns.
    """
    selected = rap.affected_packages(
        _WORKSPACE, [rap.Change("D", "rust/tools/notes.toml")], pathlib.Path("/repo")
    )
    assert selected == ["backend", "codegen", "engine"]


def test_a_deleted_documentation_path_selects_nothing() -> None:
    assert (
        rap.affected_packages(
            _WORKSPACE, [rap.Change("D", "rust/tools/README.md")], pathlib.Path("/repo")
        )
        == []
    )


def test_a_deleted_path_in_a_member_directory_selects_only_that_member() -> None:
    selected = rap.affected_packages(
        _NESTED, [rap.Change("D", "rust/engine/backend/src/gone.rs")], pathlib.Path("/repo")
    )
    assert selected == ["backend"]


def test_the_outgoing_diff_reads_both_ends_of_a_rename(monkeypatch: pytest.MonkeyPatch) -> None:
    calls: list[list[str]] = []

    def fake_run(argv: list[str], *, check: bool = False) -> SimpleNamespace:
        calls.append(argv)
        if "--abbrev-ref" in argv:
            return _completed(0, "origin/main\n")
        return _completed(
            0,
            "D\trust/engine/backend/src/moved.rs\nA\trust/engine/codegen/src/moved.rs\n",
        )

    monkeypatch.setattr(rap, "_run", fake_run)
    assert rap.outgoing_changes() == [
        rap.Change("D", "rust/engine/backend/src/moved.rs"),
        rap.Change("A", "rust/engine/codegen/src/moved.rs"),
    ]
    assert "--no-renames" in calls[-1]
    assert "--name-status" in calls[-1]
    assert calls[-1][-1] == "origin/main...HEAD"


def test_a_failed_diff_refuses_selection(monkeypatch: pytest.MonkeyPatch) -> None:
    def fake_run(argv: list[str], *, check: bool = False) -> SimpleNamespace:
        if "--abbrev-ref" in argv:
            return _completed(0, "origin/main\n")
        if "diff" in argv:
            return _completed(128, "", "fatal: bad revision 'origin/main...HEAD'")
        return _completed(0, "origin/main\n")

    monkeypatch.setattr(rap, "_run", fake_run)
    with pytest.raises(rap.SelectionRefused, match="git diff"):
        rap.outgoing_changes()


def test_an_unresolvable_base_refuses_selection(monkeypatch: pytest.MonkeyPatch) -> None:
    monkeypatch.setattr(
        rap, "_run", lambda argv, *, check=False: _completed(1, "", "fatal: no upstream")
    )
    with pytest.raises(rap.SelectionRefused, match="base"):
        rap.outgoing_changes()


def test_the_metadata_read_is_offline(monkeypatch: pytest.MonkeyPatch) -> None:
    calls: list[list[str]] = []

    def fake_run(argv: list[str], *, check: bool = False) -> SimpleNamespace:
        calls.append(argv)
        return _completed(0, json.dumps({"packages": []}))

    monkeypatch.setattr(rap, "_run", fake_run)
    assert rap._metadata() == {"packages": []}
    assert calls == [
        [
            "cargo",
            "metadata",
            "--no-deps",
            "--offline",
            "--format-version",
            "1",
            "--manifest-path",
            "rust/Cargo.toml",
        ]
    ]


def test_a_metadata_failure_refuses_selection(
    monkeypatch: pytest.MonkeyPatch, capsys: pytest.CaptureFixture[str]
) -> None:
    monkeypatch.setattr(
        rap,
        "_run",
        lambda argv, *, check=False: _completed(1, "", "error: manifest not found"),
    )
    assert rap.main([]) == 1
    assert "rust/Cargo.toml" in capsys.readouterr().err


def test_the_cli_reports_a_refusal_without_a_traceback(
    monkeypatch: pytest.MonkeyPatch, capsys: pytest.CaptureFixture[str], tmp_path: pathlib.Path
) -> None:
    monkeypatch.chdir(tmp_path)
    monkeypatch.setattr(
        rap,
        "_run",
        lambda argv, *, check=False: _completed(
            0, json.dumps({"packages": [_member("core", "rust/core", root=tmp_path)]})
        ),
    )
    assert rap.main(["rust/tools/notes.toml"]) == 1
    assert "rust/tools/notes.toml" in capsys.readouterr().err


def test_the_cli_emits_a_nextest_package_filter(
    monkeypatch: pytest.MonkeyPatch, capsys: pytest.CaptureFixture[str], tmp_path: pathlib.Path
) -> None:
    monkeypatch.chdir(tmp_path)
    metadata = {
        "packages": [
            _member("backend", "rust/engine/backend", root=tmp_path),
            _member(
                "codegen",
                "rust/engine/codegen",
                {"name": "backend", "kind": None},
                root=tmp_path,
            ),
        ]
    }
    monkeypatch.setattr(
        rap, "_run", lambda argv, *, check=False: _completed(0, json.dumps(metadata))
    )
    assert rap.main(["rust/engine/backend/src/lib.rs"]) == 0
    assert capsys.readouterr().out == "package(=backend) or package(=codegen)\n"


def test_a_global_input_selects_a_member_outside_the_repo_root() -> None:
    selected = rap.affected_packages(_METADATA, _modified("rust/Cargo.toml"), pathlib.Path("/repo"))
    assert selected == ["degenbot-pools", "degenbot-solver-lab", "outside"]


def test_nextest_filter_gate_parses_toml_not_regex(tmp_path: pathlib.Path) -> None:
    gate = load_script(
        "nextest_filter_resolution",
        _ROOT / "scripts" / "hooks" / "nextest_filter_resolution.py",
    )
    config = tmp_path / "nextest.toml"
    config.write_text(
        "[profile.ci]\n"
        'slow-timeout = { period = "10s", terminate-after = 2 }\n'
        "\n"
        "[[profile.ci.overrides]]\n"
        "filter = '''test(alpha)'''\n"
        "slow-timeout = {\n"
        '  period = "10s",\n'
        "  terminate-after = 1,\n"
        "}\n",
        encoding="utf-8",
    )
    assert [name for _, name in gate.selectors(config)] == ["alpha"]
    default, overrides = gate.budgets(config)
    assert default == 20_000
    assert [total for _, total in overrides] == [10_000]


def test_nextest_gate_only_counts_test_functions(tmp_path: pathlib.Path) -> None:
    gate = load_script(
        "nextest_filter_resolution",
        _ROOT / "scripts" / "hooks" / "nextest_filter_resolution.py",
    )
    source = tmp_path / "crate" / "src"
    source.mkdir(parents=True)
    (source / "lib.rs").write_text(
        "#[test]\n"
        "fn real_test() {}\n"
        "fn helper() {}\n"
        "#[cfg(test)]\n"
        "fn cfg_helper() {}\n"
        "#[tokio::test]\n"
        "async fn tokio_test() {}\n",
        encoding="utf-8",
    )
    assert gate.defined_tests(tmp_path / "crate") == {"real_test", "tokio_test"}


def test_a_metadata_field_reads_top_level_values() -> None:
    payload = {"target_directory": "/repo/rust/target", "workspace_root": None}
    assert cmf.field_value(payload, "target_directory") == "/repo/rust/target"
    assert not cmf.field_value(payload, "workspace_root")
    assert not cmf.field_value(payload, "absent")
