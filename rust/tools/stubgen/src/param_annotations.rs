use crate::annotation_imports::{imports_name, insert_imports};

/// One parameter whose public type the model cannot state.
pub struct ParamAnnotation {
    /// The class owning the `def` (`None` for a module-level function).
    pub owner: Option<&'static str>,
    /// The `def` the parameter belongs to.
    pub function: &'static str,
    /// The parameter name, as the emitted signature spells it.
    pub parameter: &'static str,
    /// The declared type, spelled exactly as the stub must carry it.
    pub annotation: &'static str,
    /// `(name, import line)` pairs the annotation's spelling needs.
    pub imports: &'static [(&'static str, &'static str)],
}

/// The parameters the emitted model spells as `Any`, typed as the door accepts
/// them.
pub const PARAM_ANNOTATIONS: &[ParamAnnotation] = &[
    ParamAnnotation {
        owner: Some("Bot"),
        function: "register_v3_pool",
        parameter: "known_bitmap_words",
        annotation: "Iterable[SupportsIndex] | None",
        imports: &[
            ("Iterable", "from collections.abc import Iterable"),
            ("SupportsIndex", "from typing import SupportsIndex"),
        ],
    },
    ParamAnnotation {
        owner: Some("Bot"),
        function: "register_v4_pool",
        parameter: "known_bitmap_words",
        annotation: "Iterable[SupportsIndex] | None",
        imports: &[
            ("Iterable", "from collections.abc import Iterable"),
            ("SupportsIndex", "from typing import SupportsIndex"),
        ],
    },
    ParamAnnotation {
        owner: Some("SubmitCandidate"),
        function: "__new__",
        parameter: "path_pools",
        annotation: "set[str] | list[str] | tuple[str, ...] | None",
        imports: &[],
    },
    ParamAnnotation {
        owner: Some("SessionConsumer"),
        function: "scripted",
        parameter: "events",
        annotation: "list[_ScriptedBlockEvent | _ScriptedBatchEvent]",
        imports: &[],
    },
];

impl ParamAnnotation {
    /// `Owner.def.parameter`, the table's identity and a coverage report's row.
    pub fn label(&self) -> String {
        match self.owner {
            Some(owner) => format!("{owner}.{}.{}", self.function, self.parameter),
            None => format!("{}.{}", self.function, self.parameter),
        }
    }
}

/// Rewrite every table parameter the stub carries, returning the text and the
/// indices of the entries applied.
pub fn apply(stub: &str) -> (String, Vec<usize>) {
    let mut applied = Vec::new();
    let mut out = String::with_capacity(stub.len());
    let mut cursor = 0usize;
    let mut search = 0usize;
    while let Some(relative) = stub[search..].find("def ") {
        let def_at = search + relative;
        let line_start = stub[..def_at].rfind('\n').map_or(0, |index| index + 1);
        let indent = &stub[line_start..def_at];
        if !indent.trim().is_empty() {
            // A `def ` inside prose or another token is not a declaration.
            search = def_at + 4;
            continue;
        }
        let Some(name_end) = stub[def_at + 4..].find('(') else {
            break;
        };
        let function = stub[def_at + 4..def_at + 4 + name_end].trim();
        let open = def_at + 4 + name_end;
        let Some(close) = matching_paren(stub, open) else {
            break;
        };
        let owner = if indent.is_empty() {
            None
        } else {
            enclosing_class(stub, line_start)
        };
        let (rewritten, hits) = rewrite_parameters(&stub[open + 1..close], owner, function);
        applied.extend(hits);
        out.push_str(&stub[cursor..=open]);
        out.push_str(&rewritten);
        cursor = close;
        search = close + 1;
    }
    out.push_str(&stub[cursor..]);
    let annotated = add_imports(&out, &applied);
    (annotated, applied)
}

/// The labels of the table entries `applied` never matched.
pub fn unmatched(applied: &[usize]) -> Vec<String> {
    PARAM_ANNOTATIONS
        .iter()
        .enumerate()
        .filter(|(index, _)| !applied.contains(index))
        .map(|(_, entry)| entry.label())
        .collect()
}

/// The index of the `)` closing the `(` at `open`.
fn matching_paren(text: &str, open: usize) -> Option<usize> {
    let mut depth = 0usize;
    for (offset, character) in text[open..].char_indices() {
        match character {
            '(' | '[' | '{' => depth += 1,
            ')' | ']' | '}' => {
                depth = depth.checked_sub(1)?;
                if depth == 0 {
                    return Some(open + offset);
                }
            }
            _ => {}
        }
    }
    None
}

/// The class whose body holds the `def` beginning at `before`: the closest
/// top-level `class` line above it.
fn enclosing_class(stub: &str, before: usize) -> Option<&str> {
    for line in stub[..before].lines().rev() {
        if let Some(rest) = line.strip_prefix("class ") {
            let end = rest.find([':', '(', ' ']).unwrap_or(rest.len());
            return Some(rest[..end].trim());
        }
    }
    None
}

/// Rewrite the matching table parameters in one signature's parameter span.
fn rewrite_parameters(span: &str, owner: Option<&str>, function: &str) -> (String, Vec<usize>) {
    let mut applied = Vec::new();
    let mut out = String::with_capacity(span.len());
    let mut depth = 0usize;
    let mut start = 0usize;
    for (offset, character) in span.char_indices() {
        match character {
            '(' | '[' | '{' => depth += 1,
            ')' | ']' | '}' => depth = depth.saturating_sub(1),
            ',' if depth == 0 => {
                out.push_str(&rewrite_parameter(
                    &span[start..offset],
                    owner,
                    function,
                    &mut applied,
                ));
                out.push(',');
                start = offset + 1;
            }
            _ => {}
        }
    }
    out.push_str(&rewrite_parameter(
        &span[start..],
        owner,
        function,
        &mut applied,
    ));
    (out, applied)
}

/// Rewrite one parameter segment (`name: type [= default]`) when the table
/// names it, keeping its leading whitespace and default verbatim.
fn rewrite_parameter(
    segment: &str,
    owner: Option<&str>,
    function: &str,
    applied: &mut Vec<usize>,
) -> String {
    let trimmed = segment.trim_start();
    if trimmed.is_empty() || trimmed.starts_with('*') || trimmed.starts_with('/') {
        return segment.to_string();
    }
    let Some(colon) = trimmed.find(':') else {
        return segment.to_string();
    };
    let name = trimmed[..colon].trim();
    let Some(index) = PARAM_ANNOTATIONS.iter().position(|entry| {
        entry.owner == owner && entry.function == function && entry.parameter == name
    }) else {
        return segment.to_string();
    };
    let leading = &segment[..segment.len() - trimmed.len()];
    let tail = &trimmed[colon + 1..];
    let default = default_offset(tail).map_or("", |at| &tail[at..]);
    applied.push(index);
    format!(
        "{leading}{name}: {}{default}",
        PARAM_ANNOTATIONS[index].annotation
    )
}

/// Where a parameter's default begins in its post-colon text: the first `=`
/// outside brackets, backed up over the separating spaces.
fn default_offset(tail: &str) -> Option<usize> {
    let bytes = tail.as_bytes();
    let mut depth = 0usize;
    for (index, byte) in bytes.iter().enumerate() {
        match byte {
            b'(' | b'[' | b'{' => depth += 1,
            b')' | b']' | b'}' => depth = depth.saturating_sub(1),
            b'=' if depth == 0 => {
                let mut start = index;
                while start > 0 && bytes[start - 1] == b' ' {
                    start -= 1;
                }
                return Some(start);
            }
            _ => {}
        }
    }
    None
}

/// Add the import lines the applied annotations need, once each.
fn add_imports(stub: &str, applied: &[usize]) -> String {
    let mut lines: Vec<&str> = Vec::new();
    for index in applied {
        for (name, line) in PARAM_ANNOTATIONS[*index].imports {
            if !imports_name(stub, name) && !lines.contains(line) {
                lines.push(line);
            }
        }
    }
    if lines.is_empty() {
        stub.to_string()
    } else {
        insert_imports(stub, &lines)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_known_bitmap_words_doors_declare_the_iterable_contract() {
        let stub = concat!(
            "from typing import Any, SupportsIndex\n",
            "\n",
            "class Bot:\n",
            "    def register_v3_pool(\n",
            "        self,\n",
            "        /,\n",
            "        pool_manager: str,\n",
            "        known_bitmap_words: Any |None = None,\n",
            "    ) -> tuple[int, str]:\n",
            "        \"\"\"doc.\"\"\"\n",
            "    def register_v4_pool(\n",
            "        self,\n",
            "        /,\n",
            "        pool_manager: str,\n",
            "        known_bitmap_words: Any |None = None,\n",
            "    ) -> int:\n",
            "        \"\"\"doc.\"\"\"\n",
        );
        let (out, applied) = apply(stub);
        let missing = unmatched(&applied);
        for door in [
            "Bot.register_v3_pool.known_bitmap_words",
            "Bot.register_v4_pool.known_bitmap_words",
        ] {
            assert!(
                !missing.contains(&door.to_string()),
                "the V3/V4 doors must both match: {missing:?}"
            );
        }
        assert_eq!(
            out.matches("known_bitmap_words: Iterable[SupportsIndex] | None = None")
                .count(),
            2,
            "{out}"
        );
        assert!(
            out.contains("from collections.abc import Iterable"),
            "the annotation's import is the generator's job: {out}"
        );
    }

    #[test]
    fn the_submit_candidate_ctor_states_the_path_pool_shapes() {
        let stub = concat!(
            "from typing import Any\n",
            "\n",
            "class SubmitCandidate:\n",
            "    def __new__(\n",
            "        cls,\n",
            "        /,\n",
            "        candidate_id: CandidateId,\n",
            "        path_pools: Any |None = None,\n",
            "    ) -> SubmitCandidate: ...\n",
        );
        let (out, _) = apply(stub);
        assert!(
            out.contains("path_pools: set[str] | list[str] | tuple[str, ...] | None = None"),
            "{out}"
        );
    }

    #[test]
    fn the_scripted_events_state_the_two_event_shapes() {
        let stub = concat!(
            "class SessionConsumer:\n",
            "    @staticmethod\n",
            "    def scripted(\n",
            "        executor: BatchExecutor, events: list, *, allow_quiet_end: bool = True\n",
            "    ) -> SessionConsumer: ...\n",
        );
        let (out, _) = apply(stub);
        assert!(
            out.contains("events: list[_ScriptedBlockEvent | _ScriptedBatchEvent]"),
            "{out}"
        );
    }

    #[test]
    fn a_parameter_the_table_does_not_name_is_untouched() {
        let stub =
            "class Bot:\n    def register_v3_pool(self, /, tick_data: Any |None = None) -> int: ...\n";
        let (out, applied) = apply(stub);
        assert_eq!(out, stub);
        assert!(
            applied.is_empty(),
            "no table entry names this parameter: {applied:?}"
        );
    }

    #[test]
    fn a_table_entry_that_matches_no_signature_is_reported() {
        let stub = concat!(
            "class Bot:\n",
            "    def register_v3_pool(self, /, known_bitmap_words: Any |None = None) -> int: ...\n",
        );
        let (_, applied) = apply(stub);
        let missing = unmatched(&applied);
        assert!(
            missing.contains(&"Bot.register_v4_pool.known_bitmap_words".to_string()),
            "the absent V4 door must be reported: {missing:?}"
        );
        assert!(
            !missing.contains(&"Bot.register_v3_pool.known_bitmap_words".to_string()),
            "the present V3 door must not be: {missing:?}"
        );
    }
}
