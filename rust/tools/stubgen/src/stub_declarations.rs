use std::collections::BTreeSet;

use crate::annotation_imports::{imports_name, insert_imports};

/// One module's stub-only declarations.
pub struct StubDeclaration {
    /// The dotted Python module whose stub carries the text.
    pub module: &'static str,
    /// The declarations, inserted ahead of the emitted `__all__`.
    pub text: &'static str,
    /// `(name, import)` the declarations spell.
    pub imports: &'static [&'static str],
}

/// The scripted session's two accepted event shapes.
///
/// The seam reads a plain `dict` keyed by `kind` (the engine stream's own
/// Python shape), so the accepted keys have no pyclass to introspect. The
/// required keys ride one base per shape and the optional ones the `total=False`
/// face inheriting it, which keeps the type as narrow as the door: a key the
/// extractor requires is required here, and one it treats as absent-or-null is
/// optional-and-nullable.
const SCRIPTED_EVENT_SHAPES: &str = r#"@type_check_only
class _ScriptedBlockEventRequired(TypedDict):
    """The scripted block notification's required fields."""

    kind: Literal["block"]
    number: int
    timestamp: int
    gas_used: int
    gas_limit: int


@type_check_only
class _ScriptedBlockEvent(_ScriptedBlockEventRequired, total=False):
    """A block notification replayed from the engine stream."""

    base_fee_per_gas: int | None


@type_check_only
class _ScriptedBatchEventRequired(TypedDict):
    """The scripted result-batch notification's required fields."""

    kind: Literal["batch"]
    solve_block: int


@type_check_only
class _ScriptedBatchEvent(_ScriptedBatchEventRequired, total=False):
    """A result-batch notification replayed from the engine stream.

    `fresh`/`updated` rows are the engine's six-tuples
    `(path_id, optimal_input, profit, hop_outputs, consumed_inputs,
    state_nonces)`; `payloads` maps a path id to the result-channel payload
    dict the seam's own parser reads.
    """

    timestamp: int | None
    base_fee_per_gas: int | None
    gas_used: int | None
    gas_limit: int | None
    fresh: (
        list[
            tuple[
                int,
                int,
                int,
                list[int] | tuple[int, ...],
                list[int] | tuple[int, ...],
                list[int] | tuple[int, ...],
            ]
        ]
        | None
    )
    updated: (
        list[
            tuple[
                int,
                int,
                int,
                list[int] | tuple[int, ...],
                list[int] | tuple[int, ...],
                list[int] | tuple[int, ...],
            ]
        ]
        | None
    )
    expired: list[int] | None
    removed: list[int] | None
    payloads: dict[int, dict[str, Any]] | None
    chain_id: int | None
    solve_block_hash: str | bytes | None
    solve_block_parent_hash: str | bytes | None
"#;

/// The stub-only declarations this generator emits.
pub const STUB_DECLARATIONS: &[StubDeclaration] = &[StubDeclaration {
    module: "degenbot._ffi.simulation",
    text: SCRIPTED_EVENT_SHAPES,
    imports: &[
        "from typing import Any",
        "from typing import Literal",
        "from typing import TypedDict",
        "from typing import type_check_only",
    ],
}];

/// Insert `module`'s declarations into its stub (unchanged for a module the
/// table does not name).
pub fn apply(module: &str, stub: &str) -> String {
    let Some(declaration) = STUB_DECLARATIONS
        .iter()
        .find(|declaration| declaration.module == module)
    else {
        return stub.to_string();
    };
    let needed: Vec<&str> = declaration
        .imports
        .iter()
        .copied()
        .filter(|line| !imports_name(stub, bound_name(line)))
        .collect();
    let with_imports = if needed.is_empty() {
        stub.to_string()
    } else {
        insert_imports(stub, &needed)
    };
    insert_declarations(&with_imports, declaration.text)
}

/// The declared modules the emitted tree never carried.
pub fn missing(emitted: &BTreeSet<String>) -> Vec<&'static str> {
    STUB_DECLARATIONS
        .iter()
        .filter(|declaration| !emitted.contains(declaration.module))
        .map(|declaration| declaration.module)
        .collect()
}

/// The name one import line binds (`from x import a, b` binds `a` and `b`;
/// `import x` binds `x`).
fn bound_name(line: &str) -> &str {
    let after_import = line
        .split_once(" import ")
        .map_or_else(|| line.trim_start_matches("import "), |(_, tail)| tail);
    after_import
        .split(',')
        .next()
        .unwrap_or(after_import)
        .trim()
}

/// Place the declarations ahead of the emitted `__all__` (which the generator
/// appends last), or at the end of a stub that carries none yet.
fn insert_declarations(stub: &str, text: &str) -> String {
    let mut out = String::with_capacity(stub.len() + text.len() + 4);
    // The emitted `__all__` is appended last, so a stub that already carries one
    // (a hand-run over generated output) keeps it at the end.
    if let Some(at) = stub.find("\n__all__ = [") {
        out.push_str(stub[..at].trim_end());
        out.push_str("\n\n");
        out.push_str(text.trim_end());
        out.push('\n');
        out.push_str(&stub[at..]);
    } else {
        out.push_str(stub.trim_end());
        out.push_str("\n\n");
        out.push_str(text.trim_end());
        out.push('\n');
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    const SIMULATION_STUB: &str = concat!(
        "from typing import Any\n",
        "\n",
        "class SessionConsumer:\n",
        "    pass\n",
        "\n__all__ = [\n    \"SessionConsumer\",\n]\n",
    );

    #[test]
    fn the_scripted_event_shapes_land_ahead_of_dunder_all() {
        let out = apply("degenbot._ffi.simulation", SIMULATION_STUB);
        assert!(
            matches!(
                (
                    out.find("class _ScriptedBlockEvent"),
                    out.find("__all__")
                ),
                (Some(shapes), Some(all)) if shapes < all
            ),
            "the declared shapes precede the emitted __all__: {out}"
        );
        assert!(out.contains("class _ScriptedBatchEvent"), "{out}");
        assert!(out.contains("kind: Literal[\"block\"]"), "{out}");
        assert!(out.contains("kind: Literal[\"batch\"]"), "{out}");
        assert!(
            out.contains("from typing import Literal"),
            "the declaration's imports are the generator's job: {out}"
        );
        assert!(
            !out.contains("\"_ScriptedBlockEvent\","),
            "stub-only names stay out of __all__: {out}"
        );
    }

    #[test]
    fn a_module_the_table_does_not_name_is_untouched() {
        assert_eq!(
            apply("degenbot._ffi.submission", SIMULATION_STUB),
            SIMULATION_STUB
        );
    }

    #[test]
    fn a_declared_module_the_stub_tree_lacks_is_reported() {
        let emitted = BTreeSet::from(["degenbot._ffi.submission".to_string()]);
        assert_eq!(missing(&emitted), vec!["degenbot._ffi.simulation"]);
        let complete = BTreeSet::from(["degenbot._ffi.simulation".to_string()]);
        assert_eq!(missing(&complete), Vec::<&str>::new());
    }
}
