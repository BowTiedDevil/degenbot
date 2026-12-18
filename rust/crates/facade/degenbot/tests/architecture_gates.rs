//! Architecture invariant gates.
//!
//! The `check-*` invariant scans are cargo tests on the umbrella crate: the
//! crate list derives from `cargo metadata`, the scans run under every
//! `cargo test` track, and the justfile recipes are thin aliases
//! (ADR-043 §10-style precedent:
//! `degenbot-python/tests/gil_state_write_concurrency.rs`).

#![expect(clippy::expect_used)]

use std::collections::BTreeSet;
use std::path::{Path, PathBuf};
use std::process::Command;

fn workspace_root() -> PathBuf {
    // The role directory adds one level above the former flat crate layout.
    Path::new(env!("CARGO_MANIFEST_DIR"))
        .ancestors()
        .nth(3)
        .expect("manifest dir has rust/ ancestor")
        .to_path_buf()
}

fn repo_root() -> PathBuf {
    workspace_root()
        .parent()
        .expect("rust/ has a repo parent")
        .to_path_buf()
}

fn manifest_flag() -> PathBuf {
    workspace_root().join("Cargo.toml")
}

/// One `cargo tree` spawn covering every named member, resolved at the
/// workspace manifest.
///
/// `-e normal` is what the published contract means: a dev-dependency is not
/// shipped, and the opt-in fixture lanes that enable a C-build codec from a
/// test target (ADR-084 D3's documented residual) must not read as a product
/// edge.
fn batched_cargo_tree(members: &[String]) -> String {
    let mut command = Command::new("cargo");
    command
        .arg("tree")
        .arg("--edges")
        .arg("normal")
        .arg("--manifest-path")
        .arg(manifest_flag());
    for member in members {
        command.arg("-p").arg(member);
    }
    let out = command.output().expect("cargo tree spawn");
    assert!(
        out.status.success(),
        "cargo tree for {members:?} failed: {}",
        String::from_utf8_lossy(&out.stderr)
    );
    String::from_utf8(out.stdout).expect("cargo tree output is utf8")
}

/// `cargo tree` of `member` resolved at the workspace manifest (default
/// features, normal edges only — see [`batched_cargo_tree`]).
fn cargo_tree_of(member: &str) -> String {
    let out = Command::new("cargo")
        .arg("tree")
        .arg("--edges")
        .arg("normal")
        .arg("--manifest-path")
        .arg(manifest_flag())
        .arg("-p")
        .arg(member)
        .output()
        .expect("cargo tree spawn");
    assert!(
        out.status.success(),
        "cargo tree -p {member} failed: {}",
        String::from_utf8_lossy(&out.stderr)
    );
    String::from_utf8(out.stdout).expect("cargo tree output is utf8")
}

fn workspace_packages() -> Vec<(String, String)> {
    let out = Command::new("cargo")
        .arg("metadata")
        .arg("--format-version")
        .arg("1")
        .arg("--manifest-path")
        .arg(manifest_flag())
        .arg("--no-deps")
        .output()
        .expect("cargo metadata spawn");
    assert!(out.status.success(), "cargo metadata failed");
    let v: serde_json::Value = serde_json::from_slice(&out.stdout).expect("cargo metadata json");
    v["packages"]
        .as_array()
        .expect("packages array")
        .iter()
        .map(|package| {
            (
                package["name"].as_str().expect("package name").to_owned(),
                package["manifest_path"]
                    .as_str()
                    .expect("package manifest path")
                    .to_owned(),
            )
        })
        .collect()
}

/// Workspace member names whose crate name starts with `degenbot`.
fn core_member_names() -> Vec<String> {
    workspace_packages()
        .into_iter()
        .map(|(name, _)| name)
        .filter(|name| name.starts_with("degenbot"))
        .collect()
}

/// Walk `dir` recursively, calling `f` on every `*.rs` file path + content.
fn for_each_rust_source(dir: &Path, f: &mut dyn FnMut(&Path, &str)) {
    for entry in std::fs::read_dir(dir).expect("read_dir") {
        let entry = entry.expect("dir entry");
        let path = entry.path();
        let ft = entry.file_type().expect("file type");
        if ft.is_dir() {
            for_each_rust_source(&path, f);
        } else if ft.is_file() && path.extension().is_some_and(|e| e == "rs") {
            let text = std::fs::read_to_string(&path).expect("read rust source");
            f(&path, &text);
        }
    }
}

/// Every `` Python|Python's `symbol` [noun] <verb> `` occurrence in a comment
/// line, as `(symbol, following_lowercase_noun, next_word)`.
///
/// Returned ungated so the CALLER decides: the same phrase is a definition in
/// one sentence and a parity note in another, and which one it is depends on
/// the verb, not the phrase.
fn python_phrases(line: &str) -> Vec<(String, String, String)> {
    let bytes: Vec<char> = line.chars().collect();
    let mut found = Vec::new();
    let mut index = 0;
    while index < bytes.len() {
        if index + 6 > bytes.len() || !bytes[index..].starts_with(&['P', 'y', 't', 'h', 'o', 'n']) {
            index += 1;
            continue;
        }
        let mut cursor = index + 6;
        if bytes.get(cursor) == Some(&'\'') {
            cursor += 1;
            if bytes.get(cursor) == Some(&'s') {
                cursor += 1;
            }
        }
        if bytes.get(cursor) != Some(&' ') {
            index += 1;
            continue;
        }
        while bytes.get(cursor) == Some(&' ') {
            cursor += 1;
        }
        if bytes.get(cursor) != Some(&'`') {
            index += 1;
            continue;
        }
        let symbol_start = cursor + 1;
        let Some(symbol_end) = bytes[symbol_start..].iter().position(|c| *c == '`') else {
            index += 1;
            continue;
        };
        let symbol: String = bytes[symbol_start..symbol_start + symbol_end]
            .iter()
            .collect();
        cursor = symbol_start + symbol_end + 1;

        // An optional lowercase noun travels with the phrase ("the Python
        // `X` enum uses"); it is part of what names the symbol, so the test
        // artifact exemption can see it.
        let mut look = cursor;
        while look < bytes.len() && bytes[look] == ' ' {
            look += 1;
        }
        let noun_start = look;
        while look < bytes.len() && bytes[look].is_ascii_lowercase() {
            look += 1;
        }
        let noun: String = bytes[noun_start..look].iter().collect();

        // The next word is the verb, when the phrase names the agent.
        while look < bytes.len() && bytes[look] == ' ' {
            look += 1;
        }
        let verb_start = look;
        while look < bytes.len() && (bytes[look].is_ascii_alphanumeric() || bytes[look] == '_') {
            look += 1;
        }
        let verb: String = bytes[verb_start..look].iter().collect();
        found.push((symbol, noun, verb));
        index = cursor;
    }
    found
}

#[test]
fn workspace_membership_is_exact_and_role_grouped() {
    const EXPECTED_NAMES: [&str; 40] = [
        "degenbot",
        "degenbot-aave",
        "degenbot-abi",
        "degenbot-arbitrage",
        "degenbot-batch-executor",
        "degenbot-bot",
        "degenbot-cli",
        "degenbot-cli-core",
        "degenbot-config",
        "degenbot-core",
        "degenbot-db",
        "degenbot-decoders",
        "degenbot-engine-lab",
        "degenbot-eventhub",
        "degenbot-execution",
        "degenbot-execution-sample",
        "degenbot-executor",
        "degenbot-executor-fixture-tools",
        "degenbot-fixture-tools",
        "degenbot-fork",
        "degenbot-ingestion",
        "degenbot-math",
        "degenbot-order-index",
        "degenbot-pathfinding",
        "degenbot-pool-updater",
        "degenbot-pools",
        "degenbot-price",
        "degenbot-primitives",
        "degenbot-rpc",
        "degenbot-runs",
        "degenbot-settlement-bot-example",
        "degenbot-simulation",
        "degenbot-solver-lab",
        "degenbot-strategy",
        "degenbot-stubgen",
        "degenbot-submission",
        "degenbot-substrate",
        "degenbot-uniswap",
        "degenbot-workers",
        "degenbot_rs",
    ];
    const ROLES: [&str; 5] = ["facade", "foundation", "engine", "integrations", "shells"];

    let mut packages = workspace_packages();
    packages.sort();
    let names: Vec<&str> = packages.iter().map(|(name, _)| name.as_str()).collect();
    assert_eq!(
        names, EXPECTED_NAMES,
        "workspace package identities changed"
    );

    let crates_root = workspace_root().join("crates");
    for (_, manifest) in &packages {
        let path = Path::new(manifest);
        if path.starts_with(&crates_root) {
            let relative = path.strip_prefix(&crates_root).expect("role-grouped crate");
            let mut components = relative.components();
            let role = components.next().expect("role component").as_os_str();
            assert!(
                ROLES.iter().any(|candidate| role == *candidate),
                "crate escaped the explicit role directories: {}",
                path.display()
            );
        } else {
            // Non-role packages live only in the tool/sample homes.
            let examples_root = workspace_root().join("examples");
            let tools_root = workspace_root().join("tools");
            assert!(
                path.starts_with(&examples_root) || path.starts_with(&tools_root),
                "non-role package escaped the examples or tools directories: {}",
                path.display()
            );
        }
    }
}

/// live-invariant gate (ADR-087 D2): watches the external dependency allowlist of the live `degenbot-cli` facade; not tripwire precedent.
#[test]
fn cli_shell_names_only_allowlisted_externals() {
    // ADR-051 D2: the argv facade may name workspace members + the small
    // argv/sink plumbing allowlist (reads the manifest's dep tables).
    let manifest = workspace_root().join("crates/shells/degenbot-cli/Cargo.toml");
    let text = std::fs::read_to_string(&manifest).expect("read cli manifest");
    let allow = [
        "clap",
        "indicatif",
        "tokio",
        "tracing",
        "tracing-subscriber",
    ];
    let mut offenders = Vec::new();
    let mut in_deps = false;
    for (i, line) in text.lines().enumerate() {
        let t = line.trim();
        if matches!(
            t,
            "[dependencies]" | "[build-dependencies]" | "[dev-dependencies]"
        ) {
            in_deps = true;
            continue;
        }
        if t.starts_with('[') {
            in_deps = false;
            continue;
        }
        if !in_deps || t.starts_with('#') || t.is_empty() {
            continue;
        }
        let Some((name, _)) = t.split_once('=') else {
            continue;
        };
        let name = name.trim();
        if name.is_empty() || t.contains("workspace") && t.contains("true") {
            continue;
        }
        if !allow.contains(&name) {
            offenders.push(format!("{}: {name}", i + 1));
        }
    }
    assert!(
        offenders.is_empty(),
        "degenbot-cli may list only workspace members + argv/sink plumbing; offenders: {offenders:?}"
    );
}

/// live-invariant gate (ADR-087 D2): watches the live `degenbot::solvers` re-export wiring to `degenbot_pools::solve`; not tripwire precedent.
#[test]
fn facade_solvers_reexport_reaches_pools_solve() {
    // ADR-073 amendment A5 dissolved the `degenbot-solvers` crate; the facade
    // re-export name `degenbot::solvers` must stay wired to
    // `degenbot_pools::solve`. `type_name` reports the type's canonical
    // definition path, so equality proves the re-export resolves to the
    // re-homed module rather than some other item.
    assert_eq!(
        std::any::type_name::<degenbot::solvers::runtime::SolveRuntimeConfig>(),
        "degenbot_pools::solve::runtime::SolveRuntimeConfig",
        "the `degenbot::solvers` re-export must resolve to `degenbot_pools::solve`"
    );
}

/// live-invariant gate (ADR-087 D2): watches the default-feature dependency set of every live core crate; not tripwire precedent.
#[test]
fn core_crates_are_pyo3_free_under_default_features() {
    // The pyo3-free charter (AGENTS.md). The binding crate `degenbot_rs` is the
    // ONLY member that
    // may touch pyo3 — it is the PyO3 wrapper layer.
    let mut violations = Vec::new();
    let members: Vec<String> = core_member_names()
        .into_iter()
        .filter(|name| name != "degenbot_rs") // the PyO3 binding layer, pyo3 by construction
        .collect();
    assert!(
        members.len() >= 20,
        "member census drifted suspiciously low: {} members",
        members.len()
    );
    // One spawn settles a clean census: feature unification across the
    // selected members can only ADD edges, so a batch without a `pyo3 v` line
    // proves every member's default-features closure pyo3-free. A dirty batch
    // pays the per-member attribution loop — the only exact semantics, since
    // any workspace-wide resolution (metadata included) false-flags everyone:
    // the binding layer enables a `pyo3` feature on every core crate.
    if batched_cargo_tree(&members)
        .lines()
        .any(|l| l.contains("pyo3 v"))
    {
        for member in &members {
            if cargo_tree_of(member).lines().any(|l| l.contains("pyo3 v")) {
                violations.push(member.clone());
            }
        }
    }
    assert!(
        violations.is_empty(),
        "core crates pulling pyo3 under default features: {violations:?}"
    );
}

/// live-invariant gate (ADR-087 D2): watches the live `degenbot-cli-core` dependency set, which must stay clap- and indicatif-free; not tripwire precedent.
#[test]
fn cli_core_is_clap_and_indicatif_free() {
    // ADR-051 D2: the argv facade owns clap + indicatif; the semantics crate
    // never touches them.
    let tree = cargo_tree_of("degenbot-cli-core");
    for offender in ["clap", "clap_derive", "clap_builder", "indicatif"] {
        let bad = tree
            .lines()
            .filter(|l| {
                l.trim_start_matches(|c: char| !c.is_ascii_alphanumeric()) == offender
                    || l.starts_with(&format!("{offender} v"))
                    || l.contains(&format!(" {offender} v")) && !l.contains("degenbot")
            })
            .collect::<Vec<_>>();
        assert!(
            bad.is_empty(),
            "degenbot-cli-core pulls {offender}: {bad:?}"
        );
    }
}

/// live-invariant gate (ADR-087 D2): watches the one live `impl ArbitrageEngine` block in `arb_engine/mod.rs` and the single `ArbitrageEngine` pyclass compat string; not tripwire precedent.
#[test]
fn one_engine_impl_block() {
    // exactly one `impl ArbitrageEngine` block, in arb_engine/mod.rs.
    let bot_src = workspace_root().join("crates/engine/degenbot-bot/src");
    let mut hits: Vec<(String, usize)> = Vec::new();
    for_each_rust_source(&bot_src, &mut |path, text| {
        let clean_path = path.display().to_string().replace('\\', "/");
        for (i, line) in text.lines().enumerate() {
            let t = line.trim();
            if t.starts_with("impl ArbitrageEngine") && t.ends_with('{') {
                hits.push((clean_path.clone(), i + 1));
            }
        }
    });
    assert_eq!(
        hits.len(),
        1,
        "expected exactly 1 impl ArbitrageEngine block; found {hits:?}"
    );
    assert!(
        hits[0].0.ends_with("arb_engine/mod.rs"),
        "the sole engine impl block must live in arb_engine/mod.rs; found {}",
        hits[0].0
    );

    // The Python wrapper may name the compat pyclass string exactly once.
    let py_src = workspace_root().join("crates/shells/degenbot-python/src");
    let mut py_hits: Vec<String> = Vec::new();
    for_each_rust_source(&py_src, &mut |path, text| {
        if text.contains("ArbitrageEngine") {
            for line in text.lines().filter(|l| l.contains("ArbitrageEngine")) {
                py_hits.push(format!("{}: {}", path.display(), line.trim()));
            }
        }
    });
    assert_eq!(
        py_hits.len(),
        1,
        "degenbot-python must name ArbitrageEngine only as the pyclass compat string; found {py_hits:?}"
    );
    assert!(
        py_hits[0].contains("name = \"ArbitrageEngine\","),
        "the single mention must be the pyclass name string; got {}",
        py_hits[0]
    );
}

/// live-invariant gate (ADR-087 D2): watches the live `rust/crates` sources for inner `#![allow]` attributes; not tripwire precedent.
#[test]
fn no_inner_allow_attributes() {
    // `#![allow]` inner attributes are forbidden; reasoned outer #[allow]/#[expect]
    // is the sanctioned form.
    let mut violations = Vec::new();
    for_each_rust_source(&workspace_root().join("crates"), &mut |path, text| {
        for (i, line) in text.lines().enumerate() {
            if line.trim_start().starts_with("#![allow(") {
                violations.push(format!("{}:{}", path.display(), i + 1));
            }
        }
    });
    assert!(
        violations.is_empty(),
        "inner #![allow] forbidden (use #[expect] or a reasoned outer #[allow]): {violations:?}"
    );
}

/// Whether `text` (already comment/string-blanked) mentions a tracing or
/// facade-macro call that is unsafe from a post-TLS exit hook.
fn forbidden_exit_token(text: &str) -> Option<&'static str> {
    let bytes = text.as_bytes();
    let mut i = 0;
    while i < bytes.len() {
        if !is_ident_byte(bytes[i]) {
            i += 1;
            continue;
        }
        let start = i;
        while i < bytes.len() && is_ident_byte(bytes[i]) {
            i += 1;
        }
        let word = &text[start..i];
        if word == "tracing" {
            let mut j = i;
            while j < bytes.len() && bytes[j].is_ascii_whitespace() {
                j += 1;
            }
            if bytes.get(j) == Some(&b':') && bytes.get(j + 1) == Some(&b':') {
                return Some("tracing::");
            }
        }
        if word.starts_with("op_") {
            let mut j = i;
            while j < bytes.len() && bytes[j].is_ascii_whitespace() {
                j += 1;
            }
            if bytes.get(j) == Some(&b'!') {
                return Some("an op_*! macro");
            }
        }
    }
    None
}

/// The `{...}` body spans of every function named `name` in masked source.
fn function_body_spans(masked: &str, name: &str) -> Vec<(usize, usize)> {
    let bytes = masked.as_bytes();
    let mut spans = Vec::new();
    let mut i = 0;
    while i + 2 <= bytes.len() {
        if &bytes[i..i + 2] != b"fn"
            || (i > 0 && is_ident_byte(bytes[i - 1]))
            || (i + 2 < bytes.len() && is_ident_byte(bytes[i + 2]))
        {
            i += 1;
            continue;
        }
        let mut j = i + 2;
        while j < bytes.len() && bytes[j].is_ascii_whitespace() {
            j += 1;
        }
        let start = j;
        while j < bytes.len() && is_ident_byte(bytes[j]) {
            j += 1;
        }
        if &masked[start..j] == name {
            let mut k = j;
            while k < bytes.len() && bytes[k] != b'{' && bytes[k] != b';' {
                k += 1;
            }
            if k < bytes.len() && bytes[k] == b'{' {
                let mut depth = 0_i64;
                let mut end = k;
                while end < bytes.len() {
                    match bytes[end] {
                        b'{' => depth += 1,
                        b'}' => {
                            depth -= 1;
                            if depth == 0 {
                                break;
                            }
                        }
                        _ => {}
                    }
                    end += 1;
                }
                if end < bytes.len() {
                    spans.push((k, end));
                    i = end + 1;
                    continue;
                }
            }
        }
        i += 1;
    }
    spans
}

/// Finds `register_exit` calls whose hook body — an inline closure or a local
/// named function — touches `tracing` or an `op_*!` macro.
///
/// Clean-stop hooks are intentionally out of scope: they run at normal runtime
/// and keep structured tracing (ADR-043).
fn exit_hook_tracing_findings(clean_path: &str, source: &str) -> Vec<String> {
    let masked = mask_strings_and_comments(source);
    let bytes = masked.as_bytes();
    let callee = "register_exit";
    let mut findings = Vec::new();
    let mut i = 0;
    while i + callee.len() <= bytes.len() {
        if &bytes[i..i + callee.len()] != callee.as_bytes()
            || (i > 0 && is_ident_byte(bytes[i - 1]))
            || (i + callee.len() < bytes.len() && is_ident_byte(bytes[i + callee.len()]))
        {
            i += 1;
            continue;
        }
        let mut back = i;
        while back > 0 && bytes[back - 1].is_ascii_whitespace() {
            back -= 1;
        }
        let is_fn_def = back >= 2
            && &bytes[back - 2..back] == b"fn"
            && (back == 2 || !is_ident_byte(bytes[back - 3]));
        let mut open = i + callee.len();
        while open < bytes.len() && bytes[open].is_ascii_whitespace() {
            open += 1;
        }
        if is_fn_def || bytes.get(open) != Some(&b'(') {
            i += callee.len();
            continue;
        }
        let Some(close) = matching_paren(bytes, open) else {
            i += callee.len();
            continue;
        };
        let args = split_top_level(&masked[open + 1..close]);
        let line = masked[..open].matches('\n').count() + 1;
        if args.len() >= 2 {
            let hook = args[1..].join(",");
            if let Some(token) = forbidden_exit_token(&hook) {
                findings.push(format!(
                    "{clean_path}:{line}: register_exit hook uses {token}"
                ));
            } else {
                let hook = hook.trim();
                if !hook.is_empty()
                    && hook
                        .bytes()
                        .all(|byte| byte.is_ascii_alphanumeric() || byte == b'_')
                {
                    for (start, end) in function_body_spans(&masked, hook) {
                        if let Some(token) = forbidden_exit_token(&masked[start..=end]) {
                            let fn_line = masked[..start].matches('\n').count() + 1;
                            findings.push(format!(
                                "{clean_path}:{fn_line}: exit hook fn {hook} uses {token}"
                            ));
                        }
                    }
                }
            }
        }
        i = close + 1;
    }
    findings
}

/// live-invariant gate (ADR-087 D2): watches every `register_exit` hook in rust/crates for tracing/op_* diagnostics after TLS teardown; not tripwire precedent.
#[test]
fn exit_hooks_are_tls_free() {
    let mut violations = Vec::new();
    for_each_rust_source(&workspace_root().join("crates"), &mut |path, text| {
        let clean = path.display().to_string().replace('\\', "/");
        violations.extend(exit_hook_tracing_findings(&clean, text));
    });
    assert!(
        violations.is_empty(),
        "exit hooks run after libc TLS destructors; they must not call tracing or op_*! macros: {violations:?}"
    );
}

#[test]
fn exit_hook_tracing_scan_rejects_tracing_and_accepts_tls_free_neighbors() {
    let closure =
        "fn x() { register_exit(\"bad\", || { degenbot_core::op_info!(domain = sim, \"no\"); }); }";
    assert!(
        !exit_hook_tracing_findings("bad.rs", closure).is_empty(),
        "an inline closure with op_info! must be rejected"
    );

    let named = r#"fn hook() { tracing::info!("no"); } fn x() { register_exit("bad", hook); }"#;
    assert!(
        !exit_hook_tracing_findings("bad.rs", named).is_empty(),
        "a local named exit hook using tracing must be rejected"
    );

    let clean = "fn hook() { degenbot_core::exit_report::write_line(format_args!(\"ok\")); } fn x() { register_exit(\"ok\", || hook()); }";
    assert!(
        exit_hook_tracing_findings("ok.rs", clean).is_empty(),
        "the TLS-free raw-fd neighbour must pass"
    );

    let clean_stop = "fn x() { register_clean_stop(\"ok\", || { degenbot_core::op_info!(domain = sim, \"allowed\"); }); }";
    assert!(
        exit_hook_tracing_findings("ok.rs", clean_stop).is_empty(),
        "clean-stop hooks run at normal runtime and keep tracing"
    );
}

/// The body of the first `header` block in `text` — the lines up to the brace
/// that closes it, matched by DEPTH so a nested block cannot end it early —
/// or `None` when the header is absent.
fn block_body(text: &str, header: &str) -> Option<String> {
    let mut body = String::new();
    let mut inside = false;
    let mut depth = 0_usize;
    for line in text.lines() {
        if !inside {
            if line.trim() == header {
                // The header line is the opening brace; start counting there so
                // a body line that holds no brace is not mistaken for the end.
                inside = true;
                depth = 1;
            }
            continue;
        }
        for ch in line.split("//").next().unwrap_or_default().chars() {
            match ch {
                '{' => depth += 1,
                '}' => depth -= 1,
                _ => {}
            }
        }
        if depth == 0 {
            return Some(body);
        }
        body.push_str(line);
        body.push('\n');
    }
    None
}

/// The declared field names of a struct body, in declaration order.
fn field_names(body: &str) -> Vec<String> {
    body.lines()
        .map(str::trim)
        .filter(|line| !line.is_empty() && !line.starts_with("//"))
        .filter_map(|line| line.split_once(':').map(|(name, _)| name.trim().to_owned()))
        .collect()
}

/// Every `impl` block in `text`, as `(header, body)`.
///
/// Located by brace depth rather than by a hand-listed set of headers: a fixed
/// list silently skips any `impl` it did not name, and a scanner that cannot
/// see a block cannot report the policy inside it. Comment-only lines
/// contribute no depth (no doc comment in the scanned file holds a brace).
fn impl_blocks(text: &str) -> Vec<(String, String)> {
    let lines: Vec<&str> = text.lines().collect();
    let mut blocks: Vec<(String, String)> = Vec::new();
    let mut index = 0;
    while index < lines.len() {
        let header = lines[index].trim();
        if !(header.starts_with("impl ") && header.ends_with('{')) {
            index += 1;
            continue;
        }
        let mut depth = 1_usize;
        let mut body = String::new();
        index += 1;
        while index < lines.len() && depth > 0 {
            for ch in lines[index].split("//").next().unwrap_or_default().chars() {
                match ch {
                    '{' => depth += 1,
                    '}' => depth -= 1,
                    _ => {}
                }
            }
            body.push_str(lines[index]);
            body.push('\n');
            index += 1;
        }
        blocks.push((header.to_owned(), body));
    }
    blocks
}

/// live-invariant gate (ADR-087 D2): watches the single live `PathObject` owner, its adapter impl, and the one path-signature index; not tripwire precedent.
#[test]
fn one_path_identity_owner_is_declared_once() {
    // A DECLARATION census, not a wiring check: a session can reach canonical
    // path identity only through one owner type, one adapter implementation,
    // and one dedup index, because a second of any of them is a second
    // path-id space. That the live owner is actually BOUND at the production
    // boot is a behavioral fact, not a textual one, and it is proved by
    // booting the real composition (degenbot-bot's `EngineDriver`-backed
    // session-path tests assert `has_path_owner` without hand-installing).
    let crates_root = workspace_root().join("crates");
    let mut object_defs: Vec<String> = Vec::new();
    let mut adapter_impls: Vec<String> = Vec::new();
    let mut signature_indexes: Vec<String> = Vec::new();
    for_each_rust_source(&crates_root, &mut |path, text| {
        let clean = path.display().to_string().replace('\\', "/");
        for (line_number, line) in text.lines().enumerate() {
            let trimmed = line.trim();
            if trimmed == "pub struct PathObject {" {
                object_defs.push(format!("{clean}:{}", line_number + 1));
            }
            if trimmed.starts_with("impl PathObjectAdapter for ") {
                adapter_impls.push(format!("{clean}:{}", line_number + 1));
            }
            // The field DECLARATION, not the constructor initializer: the
            // type is spelled out only where the index is declared.
            if trimmed.starts_with("path_signatures: HashMap<") {
                signature_indexes.push(format!("{clean}:{}", line_number + 1));
            }
        }
    });
    assert_eq!(
        object_defs.len(),
        1,
        "the canonical path object must be declared exactly once; found {object_defs:?}"
    );
    assert!(
        object_defs[0].contains("degenbot-substrate/src/session_registry/path.rs"),
        "the canonical path object belongs to the session registry; found {}",
        object_defs[0]
    );
    assert_eq!(
        adapter_impls.len(),
        1,
        "the path-object adapter must be implemented exactly once; found {adapter_impls:?}"
    );
    assert!(
        adapter_impls[0].contains("arb_engine/path_objects.rs"),
        "the adapter belongs to the path-identity owner; found {}",
        adapter_impls[0]
    );
    assert_eq!(
        signature_indexes.len(),
        1,
        "the path-signature dedup index must be declared exactly once; found {signature_indexes:?}"
    );
    assert!(
        signature_indexes[0].contains("arb_engine/path_registry.rs"),
        "the path-signature dedup index belongs to the engine's path registry; found {}",
        signature_indexes[0]
    );
}

/// live-invariant gate (ADR-087 D2): watches the live canonical path module, which must hold no collection; not tripwire precedent.
#[test]
fn the_session_registers_no_path_store_of_its_own() {
    // The session registry reaches path identity through the adapter, so the
    // module that DEFINES the canonical path object must hold no collection
    // at all: a map keyed by hop signature here would be the second store
    // that can disagree with the engine's PathRegistry about which route is
    // which. (The pool/token kinds legitimately keep maps in
    // `session_registry.rs` itself; only the path module must be collection-free.)
    let path_module =
        workspace_root().join("crates/foundation/degenbot-substrate/src/session_registry/path.rs");
    let text = std::fs::read_to_string(&path_module).expect("read the path module");
    let mut offenders = Vec::new();
    for (line_number, line) in text.lines().enumerate() {
        let trimmed = line.trim();
        if trimmed.starts_with("//") {
            continue;
        }
        for collection in ["DashMap<", "HashMap<", "BTreeMap<", "HashSet<", "BTreeSet<"] {
            if trimmed.contains(collection) {
                offenders.push(format!(
                    "{}:{line_number}: {collection}",
                    path_module.display()
                ));
            }
        }
    }
    assert!(
        offenders.is_empty(),
        "the canonical path module must hold no collection (it is reached, not stored): {offenders:?}"
    );

    // And the registry itself stores the owner as a handle, not a map of paths.
    let registry = std::fs::read_to_string(
        workspace_root().join("crates/foundation/degenbot-substrate/src/session_registry/mod.rs"),
    )
    .expect("read the session registry");
    let struct_body = block_body(&registry, "pub struct SessionObjectRegistry {")
        .expect("the session registry struct");
    let path_fields: Vec<String> = field_names(&struct_body)
        .into_iter()
        .filter(|name| name.contains("path"))
        .collect();
    assert_eq!(
        path_fields,
        vec![String::from("paths")],
        "the registry's only path member is the owner handle"
    );
    assert!(
        struct_body.contains("OnceLock<Arc<dyn PathObjectAdapter>>"),
        "the path owner is a once-installed handle; got {struct_body}"
    );
}

/// live-invariant gate (ADR-087 D2): watches the public surface of the live canonical path object, which must expose no strategy policy; not tripwire precedent.
#[test]
fn the_canonical_path_object_carries_no_strategy_policy() {
    // Identity only: chain, the hop signature, and the owner's id. Solver
    // choice, dispatch priority, submission posture, and admission rules are
    // derived per strategy, so a field here would hand one arm's policy to
    // every other arm that trades the same route.
    let path_module =
        workspace_root().join("crates/foundation/degenbot-substrate/src/session_registry/path.rs");
    let text = std::fs::read_to_string(&path_module).expect("read the path module");
    let struct_body =
        block_body(&text, "pub struct PathObject {").expect("the canonical path object");
    assert_eq!(
        field_names(&struct_body),
        vec!["chain_id", "identity", "path_id"],
        "the canonical path object declares identity fields only"
    );

    // The same rule for the WHOLE read surface, which is every `impl` block in
    // the module: a named subset would leave an accessor nobody listed free to
    // hand out one arm's policy, and the subset a gate names is exactly the
    // coverage it is credited with. The scan reaches all of them, and the
    // count assertion below fails rather than passing vacuously if the
    // extractor ever stops finding blocks.
    let policy_tokens = [
        "solver",
        "dispatch",
        "priority",
        "submission",
        "submit",
        "bid",
        "budget",
        "relay",
        "nonce",
        "retry",
        "admission",
    ];
    let blocks = impl_blocks(&text);
    let declared = text
        .lines()
        .filter(|line| line.trim_start().starts_with("impl "))
        .count();
    assert_eq!(
        blocks.len(),
        declared,
        "every `impl` in the path module must be scanned, or this gate is not the coverage it claims"
    );
    assert!(
        !blocks.is_empty(),
        "the path module has impl blocks; a scan that found none proves nothing"
    );
    let mut offenders = Vec::new();
    for (header, accessor) in &blocks {
        for (line_number, line) in accessor.lines().enumerate() {
            let trimmed = line.trim();
            if !trimmed.starts_with("pub") {
                continue;
            }
            for token in policy_tokens {
                if trimmed.contains(token) {
                    offenders.push(format!("{header} +{line_number}: {trimmed}"));
                }
            }
        }
    }
    assert!(
        offenders.is_empty(),
        "the canonical path surface must not expose strategy policy: {offenders:?}"
    );
}

/// The position seam has exactly ONE observer implementation, and it lives in
/// the lending integration.
///
/// A second implementation is a second answer for one identity from two
/// sources, which is the drift the session registry exists to remove — the
/// same reasoning as the single path-identity owner. The census is a
/// DECLARATION check over the shipped sources; a test double under a `tests`
/// path is not a second reader, and a session actually reaching this observer is
/// behavioral and is proved where a consumer installs it.
/// live-invariant gate (ADR-087 D2): watches the one live `impl PositionObserver` in the Aave integration; not tripwire precedent.
#[test]
fn one_position_observer_implementation_is_declared_once() {
    let crates_root = workspace_root().join("crates");
    let mut impls: Vec<String> = Vec::new();
    for_each_rust_source(&crates_root, &mut |path, text| {
        let clean = path.display().to_string().replace('\\', "/");
        if clean.contains("/tests/") || clean.ends_with("/tests.rs") {
            return;
        }
        for (line_number, line) in text.lines().enumerate() {
            if line.trim().starts_with("impl PositionObserver for ") {
                impls.push(format!("{clean}:{}", line_number + 1));
            }
        }
    });
    assert_eq!(
        impls.len(),
        1,
        "the position observer must be implemented exactly once; found {impls:?}"
    );
    assert!(
        impls[0].contains("integrations/degenbot-aave/src/positions.rs"),
        "the observer belongs to the lending integration that owns the domain; found {}",
        impls[0]
    );
}

/// Neither the seam's own module nor the session's position surface holds a
/// collection.
///
/// A position is a perishable READ, so a map here would be a cache the session
/// never asked for: it would hide freshness from a strategy about to act on a
/// position, and a failed read would have a remembered value to fall back on —
/// the two failures the seam exists to prevent. (The pool/token kinds
/// legitimately keep maps in `session_registry.rs` itself; only the position
/// modules must be collection-free.)
/// live-invariant gate (ADR-087 D2): watches the live position seam, which must stay collection-free; not tripwire precedent.
#[test]
fn the_session_registers_no_position_store_of_its_own() {
    let modules = [
        workspace_root().join("crates/foundation/degenbot-core/src/session_positions.rs"),
        workspace_root()
            .join("crates/foundation/degenbot-substrate/src/session_registry/position.rs"),
    ];
    let mut offenders = Vec::new();
    for module in &modules {
        let read_error = format!("read {}", module.display());
        let text = std::fs::read_to_string(module).expect(&read_error);
        for (line_number, line) in text.lines().enumerate() {
            let trimmed = line.trim();
            if trimmed.starts_with("//") {
                continue;
            }
            for collection in ["DashMap<", "HashMap<", "BTreeMap<", "HashSet<", "BTreeSet<"] {
                if trimmed.contains(collection) {
                    offenders.push(format!("{}:{line_number}: {collection}", module.display()));
                }
            }
        }
    }
    assert!(
        offenders.is_empty(),
        "the position seam must stay collection-free: {offenders:?}"
    );
}

/// The seam adds NO dependency edge between a lending integration and the
/// engine, in either direction.
///
/// Both edges are wrong for a different reason: an integration that depends on
/// the engine inverts the layering, and an engine that depends on an integration
/// makes the core own a domain it does not have. The seam therefore sits in the
/// layer both already share, and this gate is what keeps a future "just add the
/// dep" from quietly restoring either edge.
/// live-invariant gate (ADR-087 D2): watches the live `Cargo.toml` edges between the position seam, the engine, and the lending integration; not tripwire precedent.
#[test]
fn the_position_seam_adds_no_lending_edge_to_the_engine_or_the_core() {
    let mut offenders = Vec::new();
    for (crate_dir, forbidden) in [
        ("foundation/degenbot-core", "degenbot-aave"),
        ("engine/degenbot-bot", "degenbot-aave"),
        ("engine/degenbot-strategy", "degenbot-aave"),
    ] {
        let manifest = workspace_root()
            .join("crates")
            .join(crate_dir)
            .join("Cargo.toml");
        let read_error = format!("read {}", manifest.display());
        let text = std::fs::read_to_string(&manifest).expect(&read_error);
        if text.contains(forbidden) {
            offenders.push(format!("{crate_dir} -> {forbidden}"));
        }
    }
    // And the other direction: the lending integration may not reach the engine
    // or the strategy plane.
    let aave_manifest = workspace_root().join("crates/integrations/degenbot-aave/Cargo.toml");
    let aave_read_error = format!("read {}", aave_manifest.display());
    let aave_text = std::fs::read_to_string(&aave_manifest).expect(&aave_read_error);
    for forbidden in ["degenbot-bot", "degenbot-strategy"] {
        if aave_text.contains(forbidden) {
            offenders.push(format!("degenbot-aave -> {forbidden}"));
        }
    }
    assert!(
        offenders.is_empty(),
        "the position seam must not add a dependency edge to a lending integration: {offenders:?}"
    );
}

/// The layer the seam sits in is one BOTH sides already depend on — the property
/// that lets the integration implement the observer and the session hold a
/// handle to it with no new edge at all.
///
/// If either manifest stops naming `degenbot-core`, the seam is unreachable from
/// that side and the "no new edge" claim above is no longer what holds it up.
#[test]
fn the_position_seam_sits_in_the_layer_both_sides_depend_on() {
    for crate_dir in [
        "integrations/degenbot-aave",
        "engine/degenbot-bot",
        "foundation/degenbot-core",
    ] {
        let manifest = workspace_root()
            .join("crates")
            .join(crate_dir)
            .join("Cargo.toml");
        let read_error = format!("read {}", manifest.display());
        let text = std::fs::read_to_string(&manifest).expect(&read_error);
        if crate_dir != "foundation/degenbot-core" {
            assert!(
                text.contains("degenbot-core"),
                "{crate_dir} must already depend on degenbot-core, or the position seam needs a new edge"
            );
        }
    }
    let seam = workspace_root().join("crates/foundation/degenbot-core/src/session_positions.rs");
    assert!(
        seam.exists(),
        "the position seam must be declared in degenbot-core, the layer both sides share"
    );
}
/// A core-crate PUBLIC item may not define its own contract by pointing at a
/// Python-side symbol, and this gate polices the narrowest decidable form of
/// that: a doc comment attached to a `pub` item in which a Python-qualified
/// symbol is the semantic AGENT of a definitional verb ("the 1-based wire code
/// the Python `PoolProbe` enum uses"), so the core value's meaning is whatever
/// the Python side happens to say.
///
/// The existing pyo3-free gate polices the IMPORT, which is why a reverted
/// `PoolFamily::probe_wire_code` carrying the doc "The 1-based wire code the
/// Python `PoolProbe` enum uses" passed it: nothing wrote `use pyo3`.
///
/// Why this is not a ban on the word "Python": the core docs are full of
/// legitimate mentions, and they use Python as a PARITY TARGET ("mirrors the
/// Python oracle"), never as the DEFINITION. A word ban would report ~331
/// pre-existing sites. The discriminator here is the GRAMMATICAL ROLE of the
/// Python phrase, and it is deliberately the decidable subset of the real
/// rule, not the whole of it:
///
///   - the item is `pub` (a private helper's comment is nobody's contract);
///   - the Python phrase is `Python`/`Python's` + a backticked symbol;
///   - the symbol is not a TEST artifact — a Python test suite is a witness
///     that a value agrees, never the definition of one, and this exemption is
///     load-bearing rather than cosmetic: `degenbot-aave/src/analysis.rs` reads
///     "tolerance the Python `test_core.py` suite uses", which is
///     grammatically indistinguishable from the rejected probe and entirely
///     legitimate;
///   - the next word is a definitional verb, i.e. the Python symbol is the one
///     doing the defining.
///
/// KNOWN LIMIT, stated rather than papered over: this catches the definitional
/// shape only. A core comment that defines a value by a Python symbol without
/// one of these verbs ("mirrors the Python `X` numbering", "as in the Python
/// `X`") still passes, as does a contract-source comment on a non-`pub` item.
/// The full rule is a judgment about which entity holds a definition, and no
/// purely lexical gate can decide it without failing the same-shaped
/// legitimate comments above — the alternative measured here was a call-graph
/// rule (no public core API used only by the binding shell), which fails on 48
/// pre-existing legitimate APIs. Treat this as a real subset of coverage, not
/// the whole class.
/// In the RUST CORE, a map keyed by one of the session's four canonical
/// identity types lives in the session registry and NOWHERE ELSE.
///
/// SCOPE, stated because the name used to hide it: this gate is Rust-only. It
/// walks `for_each_rust_source` over `rust/crates`, so it says nothing about
/// the Python side, where address-keyed dedup state actually still lives in
/// this repo. The Python surface is policed by review plus the removal of the
/// maps that were authority; the maps that remain there are memos and caches
/// that cannot mint identity (ADR-064 accounts for all five).
///
/// Identity types are the one key the registry owns outright: a second map
/// keyed by `PoolIdentity`, `TokenIdentity`, `PathIdentity`, or
/// `PositionIdentity` is a second answer to "is this the same object?" — a
/// second id space — which is the exact failure the registry exists to remove,
/// and it is invisible to a type system because the two maps have the same key
/// type. All FOUR are listed, not the two this gate shipped with: a list that
/// omits a kind is not a weaker rule, it is a hole, and the path and position
/// kinds were unproved until a probe outside the registry showed the gate
/// passing a second path store.
///
/// The rule is deliberately scoped to the registry's OWN identity types rather
/// than to address-keyed maps generally. An address-keyed map is not
/// automatically a shadow identity: the core holds 48 pre-existing ones that
/// are caches, ledgers, and indices with a different lifetime (executor
/// encoders, the grammar ledger, the connector index, pool-ingress tick maps,
/// the sim anchor). A gate that flagged all of them would be reporting the
/// codebase rather than this rule. A map keyed by the registry's identity
/// types, by contrast, is unambiguously a claim about session object identity,
/// and there are none outside the registry today.
/// live-invariant gate (ADR-087 D2): watches the live rust core for maps keyed by a session identity type outside the session registry; not tripwire precedent.
#[test]
fn no_second_map_in_the_rust_core_is_keyed_by_a_session_identity_type() {
    let identity_keys = [
        "PoolIdentity",
        "TokenIdentity",
        "PathIdentity",
        "PositionIdentity",
    ];
    let collections = [
        "DashMap<",
        "HashMap<",
        "BTreeMap<",
        "HashSet<",
        "BTreeSet<",
        "RwLock<HashMap<",
        "Mutex<HashMap<",
    ];
    let registry_module = "degenbot-substrate/src/session_registry";

    let mut violations = Vec::new();
    let crates_root = workspace_root().join("crates");
    for_each_rust_source(&crates_root, &mut |path, text| {
        let clean = path.display().to_string().replace('\\', "/");
        if clean.contains("/tests/") || clean.contains("/benches/") {
            return;
        }
        for (line_number, line) in text.lines().enumerate() {
            let trimmed = line.trim();
            if trimmed.starts_with("//") {
                continue;
            }
            let Some(collection) = collections.iter().find(|c| trimmed.contains(**c)) else {
                continue;
            };
            // The KEY type is the first generic argument, not any type in the
            // line: `HashMap<u64, (V3PoolIdentity, V3PoolState)>` is keyed by a
            // pool ID whose VALUE mentions an identity, and matching the whole
            // line flags that unrelated type.
            let after = &trimmed[trimmed
                .find(collection)
                .map_or(0, |i| i + collection.len() - 1)..];
            let Some(key_type) = after
                .trim_start()
                .trim_start_matches('<')
                .split(',')
                .next()
                .map(|k| k.trim().trim_start_matches('&').trim_start_matches('*'))
            else {
                continue;
            };
            // The FINAL path segment names the type, so a fully-qualified key
            // (`HashMap<crate::substrate::session_registry::PathIdentity, u8>`)
            // is caught too. Comparing the whole key type missed exactly that
            // spelling, which is the spelling an out-of-registry caller reaches
            // for when the registry is not in scope unqualified — so the gate
            // would still have passed the probe written to prove it.
            let named = key_type.rsplit("::").next().unwrap_or(key_type);
            if !identity_keys
                .iter()
                .any(|k| named == *k || key_type.starts_with(&format!("{k}::")))
            {
                continue;
            }
            // The registry's own tables are the sanctioned home.
            if clean.contains(registry_module) {
                continue;
            }
            violations.push(format!("{clean}:{}: {trimmed}", line_number + 1));
        }
    });
    assert!(
        violations.is_empty(),
        "only the session registry may key a map by a session identity type: {violations:?}"
    );
}

/// live-invariant gate (ADR-087 D2): watches the doc comments on live core `pub` items, which must not define a contract through a Python symbol; not tripwire precedent.
#[test]
fn core_public_docs_do_not_define_contracts_through_python_symbols() {
    const DEFINITIONAL_VERBS: [&str; 14] = [
        "uses",
        "define",
        "defines",
        "means",
        "determines",
        "enumerates",
        "numbers",
        "indexes",
        "expects",
        "requires",
        "produces",
        "assigns",
        "encodes",
        "corresponds",
    ];
    // A Python test file witnesses that a core value agrees; it never defines
    // one. See the note on `analysis.rs` above.
    const TEST_ARTIFACT_MARKERS: [&str; 6] = ["test_", "_test", "conftest", ".py", "spec", "test"];

    let mut violations = Vec::new();
    for role in ["foundation", "engine", "integrations", "facade"] {
        let dir = workspace_root().join("crates").join(role);
        for_each_rust_source(&dir, &mut |path, text| {
            let clean = path.display().to_string().replace('\\', "/");
            if clean.contains("/tests/") || clean.contains("/benches/") {
                return;
            }
            let lines: Vec<&str> = text.lines().collect();
            for (index, line) in lines.iter().enumerate() {
                let trimmed = line.trim();
                if !(trimmed.starts_with("///") || trimmed.starts_with("//!")) {
                    continue;
                }
                // Only a `pub` item publishes a contract. Skip past the
                // remaining doc lines, attributes, and blanks to reach it.
                let mut next = index + 1;
                while let Some(candidate) = lines.get(next) {
                    let t = candidate.trim();
                    let continues = t.is_empty()
                        || t.starts_with("#[")
                        || t.starts_with("//")
                        || t.starts_with("#!");
                    if !continues {
                        break;
                    }
                    next += 1;
                }
                let Some(item) = lines.get(next) else {
                    continue;
                };
                if !item.trim_start().starts_with("pub ") {
                    continue;
                }
                for (symbol, noun, after_verb) in python_phrases(trimmed) {
                    if TEST_ARTIFACT_MARKERS
                        .iter()
                        .any(|marker| symbol.contains(marker) || noun.contains(marker))
                    {
                        continue;
                    }
                    if DEFINITIONAL_VERBS.contains(&after_verb.as_str()) {
                        violations.push(format!(
                            "{clean}:{}: the Python `{symbol}` is the agent of `{after_verb}`",
                            index + 1
                        ));
                    }
                }
            }
        });
    }
    assert!(
        violations.is_empty(),
        "a core public item must not define its contract through a Python-side symbol: {violations:?}"
    );
}

/// Whether `byte` can be part of a Rust identifier.
fn is_ident_byte(byte: u8) -> bool {
    byte.is_ascii_alphanumeric() || byte == b'_'
}

/// `text` with every comment body, string literal, and char literal blanked to
/// spaces, byte-for-byte, so brace/paren/comma shapes can be counted without
/// tripping on a `)` inside a comment or a `,` inside a string. Byte length and
/// line structure are preserved, so an index or a line number taken from the
/// result still names the ORIGINAL text.
fn mask_strings_and_comments(text: &str) -> String {
    let bytes = text.as_bytes().to_vec();
    let mut out = bytes.clone();
    let mut i = 0;
    while i < bytes.len() {
        if bytes[i] == b'/' && bytes.get(i + 1) == Some(&b'/') {
            while i < bytes.len() && bytes[i] != b'\n' {
                out[i] = b' ';
                i += 1;
            }
            continue;
        }
        if bytes[i] == b'/' && bytes.get(i + 1) == Some(&b'*') {
            let mut depth = 1_u32;
            out[i] = b' ';
            out[i + 1] = b' ';
            i += 2;
            while i < bytes.len() && depth > 0 {
                if bytes[i] == b'/' && bytes.get(i + 1) == Some(&b'*') {
                    depth += 1;
                    out[i] = b' ';
                    out[i + 1] = b' ';
                    i += 2;
                    continue;
                }
                if bytes[i] == b'*' && bytes.get(i + 1) == Some(&b'/') {
                    depth -= 1;
                    out[i] = b' ';
                    out[i + 1] = b' ';
                    i += 2;
                    continue;
                }
                if bytes[i] != b'\n' {
                    out[i] = b' ';
                }
                i += 1;
            }
            continue;
        }
        // A raw string \`r"..."\` / \`r#"..."#\` (also under a \`b\` prefix).
        if let Some(next) = mask_raw_string(&bytes, &mut out, i) {
            i = next;
            continue;
        }
        if bytes[i] == b'"' {
            out[i] = b' ';
            i += 1;
            while i < bytes.len() && bytes[i] != b'"' {
                if bytes[i] == b'\\' {
                    out[i] = b' ';
                    i += 1;
                    if i < bytes.len() {
                        if bytes[i] != b'\n' {
                            out[i] = b' ';
                        }
                        i += 1;
                    }
                    continue;
                }
                if bytes[i] != b'\n' {
                    out[i] = b' ';
                }
                i += 1;
            }
            if i < bytes.len() {
                out[i] = b' ';
                i += 1;
            }
            continue;
        }
        if bytes[i] == b'\'' {
            if bytes.get(i + 1) == Some(&b'\\') {
                out[i] = b' ';
                i += 1;
                while i < bytes.len() && bytes[i] != b'\'' {
                    if bytes[i] != b'\n' {
                        out[i] = b' ';
                    }
                    i += 1;
                }
                if i < bytes.len() {
                    out[i] = b' ';
                    i += 1;
                }
                continue;
            }
            if bytes.get(i + 1) != Some(&b'\'') && bytes.get(i + 2) == Some(&b'\'') {
                out[i] = b' ';
                out[i + 1] = b' ';
                out[i + 2] = b' ';
                i += 3;
                continue;
            }
        }
        i += 1;
    }
    // Every masked byte is an ASCII space and multibyte sequences are blanked
    // whole, so the result is valid UTF-8 whenever the input was.
    String::from_utf8(out).expect("masked source stays utf8")
}

/// Blank a raw string opening at \`start\` (a \`r"\` or \`r#".."#\` opener, optionally
/// after a \`b\` prefix) and return the index just past it; \`None\` when no raw
/// string starts there, so the caller keeps scanning.
fn mask_raw_string(bytes: &[u8], out: &mut [u8], start: usize) -> Option<usize> {
    if bytes[start] != b'r' {
        return None;
    }
    let prefixed =
        start > 0 && bytes[start - 1] == b'b' && (start == 1 || !is_ident_byte(bytes[start - 2]));
    if start != 0 && is_ident_byte(bytes[start - 1]) && !prefixed {
        return None;
    }
    let mut j = start + 1;
    let mut hashes = 0_usize;
    while bytes.get(j) == Some(&b'#') {
        hashes += 1;
        j += 1;
    }
    if bytes.get(j) != Some(&b'"') {
        return None;
    }
    let mut i = start;
    while i <= j {
        out[i] = b' ';
        i += 1;
    }
    i = j + 1;
    while i < bytes.len() {
        if bytes[i] == b'"' {
            let mut closing = 0_usize;
            while closing < hashes && bytes.get(i + 1 + closing) == Some(&b'#') {
                closing += 1;
            }
            if closing == hashes {
                for _ in 0..=hashes {
                    if i < bytes.len() {
                        out[i] = b' ';
                        i += 1;
                    }
                }
                return Some(i);
            }
        }
        if bytes[i] != b'\n' {
            out[i] = b' ';
        }
        i += 1;
    }
    Some(i)
}

/// The 1-based, half-open `[start, end)` line ranges of every item carrying a
/// `#[cfg(test)]` attribute. Test bodies are excluded by ATTRIBUTE rather than
/// by path: an inline `#[cfg(test)] mod tests { .. }` in a shipped `src/` file
/// is a test all the same, and a scan that cannot see the attribute reports its
/// fixtures as production code.
fn cfg_test_regions(text: &str) -> Vec<(usize, usize)> {
    let lines: Vec<&str> = text.lines().collect();
    let mut regions = Vec::new();
    let mut index = 0;
    while index < lines.len() {
        if !lines[index].trim().starts_with("#[cfg(test)]") {
            index += 1;
            continue;
        }
        let start = index + 1;
        let mut cursor = index + 1;
        while cursor < lines.len() {
            let trimmed = lines[cursor].trim();
            if trimmed.is_empty() || trimmed.starts_with("#[") || trimmed.starts_with("//") {
                cursor += 1;
                continue;
            }
            break;
        }
        let mut depth = 0_i64;
        let mut opened = false;
        while cursor < lines.len() {
            let code = lines[cursor].split("//").next().unwrap_or_default();
            for ch in code.chars() {
                match ch {
                    '{' => {
                        depth += 1;
                        opened = true;
                    }
                    '}' => depth -= 1,
                    _ => {}
                }
            }
            if opened && depth <= 0 {
                break;
            }
            if !opened && code.contains(';') {
                break;
            }
            cursor += 1;
        }
        regions.push((start, cursor + 2));
        index = cursor + 1;
    }
    regions
}

/// The `(open, close)` byte indices of every `timeout(` call's parentheses in
/// `masked` (already comment/string-blanked, so no string can forge a paren).
/// `open` is the index of the `(` itself.
fn timeout_call_spans(masked: &str) -> Vec<(usize, usize)> {
    let bytes = masked.as_bytes();
    let needle = b"timeout";
    let mut spans = Vec::new();
    let mut i = 0;
    while i + needle.len() <= bytes.len() {
        if &bytes[i..i + needle.len()] != needle {
            i += 1;
            continue;
        }
        let before_ok = i == 0 || !is_ident_byte(bytes[i - 1]);
        let mut j = i + needle.len();
        while j < bytes.len() && bytes[j].is_ascii_whitespace() {
            j += 1;
        }
        if before_ok && j < bytes.len() && bytes[j] == b'(' {
            if let Some(close) = matching_paren(bytes, j) {
                spans.push((j, close));
                i = close + 1;
                continue;
            }
        }
        i += needle.len();
    }
    spans
}

/// The index of the `)` matching the `(` at `open`, by depth.
fn matching_paren(bytes: &[u8], open: usize) -> Option<usize> {
    let mut depth = 0_i64;
    let mut i = open;
    while i < bytes.len() {
        match bytes[i] {
            b'(' => depth += 1,
            b')' => {
                depth -= 1;
                if depth == 0 {
                    return Some(i);
                }
            }
            _ => {}
        }
        i += 1;
    }
    None
}

/// Split `inner` at its TOP-LEVEL commas, so a comma nested in a call or a
/// closure stays with its argument. `inner` is masked, so no string or comment
/// comma is split on.
fn split_top_level(inner: &str) -> Vec<String> {
    let bytes = inner.as_bytes();
    let mut parts = Vec::new();
    let mut depth = 0_i64;
    let mut last = 0;
    for (i, &byte) in bytes.iter().enumerate() {
        match byte {
            b'(' | b'[' | b'{' => depth += 1,
            b')' | b']' | b'}' => depth -= 1,
            b',' if depth == 0 => {
                parts.push(inner[last..i].to_owned());
                last = i + 1;
            }
            _ => {}
        }
    }
    parts.push(inner[last..].to_owned());
    parts
}

/// A production `timeout(..)` may not wrap a data-carrying send or a
/// non-resumable write.
///
/// The cancelling-async-rust material's select-loops case study (RFD 400) is
/// the canonical failure: `timeout(Duration, tx.send(value))` reads as a
/// deadline on a send, but it is a deadline on a FUTURE, and when the timeout
/// fires the future is dropped mid-await — the value moved into `send` is lost
/// and the caller cannot tell a cancelled delivery from a delivered one. The
/// same shape over `AsyncWriteExt::write_all` is worse: bytes already accepted
/// by the peer vanish from the caller's view while the error says only "timed
/// out", so a retry can silently duplicate a partial frame.
///
/// A deadline belongs on the OPERATION boundary — a resumable write that keeps
/// its own progress, a send whose cancellation the caller observes — never on
/// the future that carries the value. The decidable subset this gate polices is
/// the lexical shape: a `timeout(` call whose SECOND argument (everything after
/// the first top-level comma) mentions `.send(` or `.write_all(`.
///
/// KNOWN LIMIT, stated rather than papered over: this is a TEXT approximation.
/// A send hidden behind a helper (`timeout(d, deliver(value))` where `deliver`
/// owns the channel) is not caught, and a `.send(` in the FIRST argument is
/// missed by construction; neither shape exists in the tree today. It is a
/// live-invariant gate over the direct form, not a proof of absence for the whole
/// class.
///
/// live-invariant gate (ADR-087 D2): watches live production `timeout(..)` calls whose second argument carries a data-carrying send or a non-resumable write; not tripwire precedent.
#[test]
fn no_timeout_wrapped_value_sends_or_write_all() {
    // The one production site that legitimately matches, named file+line with
    // its reason, rather than loosening the pattern.
    // Anchored on the enclosing call's source text, NOT a line number: doc
    // comments (like the # Cancel safety sections) shift lines without changing
    // the code, and a line-anchored entry silently goes stale - exactly the
    // drift that broke the first full-workspace run of this gate.
    const ALLOWED: [(&str, &str, &str); 1] = [(
        "shells/degenbot-cli-core/src/operator.rs",
        "timeout(remaining, stream.write_all(line.as_bytes()))",
        "exchange_within spends one shared deadline across connect/write/flush/read on a request line; the request is a single logical message, so a timeout abandons no partial frame the caller could resume, and the error it raises is the exchange's terminal failure",
    )];

    let crates_root = workspace_root().join("crates");
    let mut violations: Vec<String> = Vec::new();
    for_each_rust_source(&crates_root, &mut |path, text| {
        // The allowlist anchors on source text, so the actual (unmasked)
        // lines are needed alongside the masked scan text.
        let source_lines: Vec<&str> = text.lines().collect();
        let clean = path.display().to_string().replace('\\', "/");
        // Production source only: a test, bench, or example may legitimately
        // drive a cancelled send to prove cancellation behavior.
        if clean.contains("/tests/") || clean.contains("/benches/") || clean.contains("/examples/")
        {
            return;
        }
        let masked = mask_strings_and_comments(text);
        let test_regions = cfg_test_regions(text);
        for (open, close) in timeout_call_spans(&masked) {
            let line = masked[..open].matches('\n').count() + 1;
            if test_regions
                .iter()
                .any(|(start, end)| line >= *start && line < *end)
            {
                continue;
            }
            let args = split_top_level(&masked[open + 1..close]);
            if args.len() < 2 {
                continue;
            }
            let tail = args[1..].join(",");
            let pattern = if tail.contains(".send(") {
                "a data-carrying send"
            } else if tail.contains(".write_all(") {
                "a non-resumable write_all"
            } else {
                continue;
            };
            if ALLOWED.iter().any(|(file, anchor, _)| {
                clean.ends_with(file)
                    && source_lines
                        .get(line.saturating_sub(1))
                        .is_some_and(|src| src.contains(anchor))
            }) {
                continue;
            }
            violations.push(format!("{clean}:{line}: timeout(..) wraps {pattern}"));
        }
    });
    assert!(
        violations.is_empty(),
        "a timeout may not wrap a data-carrying send or a non-resumable write (RFD 400 select-loops case study; see the note on this gate): {violations:?}"
    );
}

/// Config-holder accessor spellings a static initializer may read.
///
/// `holder::config(` / `holder::config_arc(` match every DIRECT path
/// (`::degenbot_config::holder::config(`, `degenbot_config::holder::config_arc(`,
/// or a `use degenbot_config::holder;` alias). `stance::config(` is the
/// degenbot-substrate delegate that forwards to `holder::config()` — the ONE
/// transitive accessor deliberately followed (documented in the census).
const CONFIG_HOLDER_READ_TOKENS: [&str; 3] =
    ["holder::config(", "holder::config_arc(", "stance::config("];

/// Process-once guard type names. A `static` declared with one of these is a
/// candidate; only the ones whose initialization path reads the holder are hits.
const PROCESS_ONCE_GUARD_TYPES: [&str; 4] = ["OnceLock", "LazyLock", "OnceCell", "Once"];

/// One candidate `static` item: its name, its 1-based declaration line, and the
/// concatenated text of every initializer reachable by name in its file — the
/// declaration's own `= <init>;` plus the argument of any
/// `<name>.get_or_init(..)` / `.set(..)` / `.lazy(..)` call.
struct StaticCandidate {
    name: String,
    line: usize,
    init: String,
}

/// The first index at or after `from` where `needle` appears at top-level
/// nesting (outside any `()`/`[]`/`{}`). `masked` must already be
/// string/comment-blanked (see [`mask_strings_and_comments`]) so no literal can
/// forge a delimiter.
fn top_level_byte(masked: &str, from: usize, needle: u8) -> Option<usize> {
    let bytes = masked.as_bytes();
    let mut depth = 0_i64;
    let mut i = from;
    while i < bytes.len() {
        match bytes[i] {
            b'(' | b'[' | b'{' => depth += 1,
            b')' | b']' | b'}' => depth -= 1,
            byte if byte == needle && depth == 0 => return Some(i),
            _ => {}
        }
        i += 1;
    }
    None
}

/// Advance `j` past ASCII whitespace.
fn skip_ws(bytes: &[u8], mut j: usize) -> usize {
    while j < bytes.len() && bytes[j].is_ascii_whitespace() {
        j += 1;
    }
    j
}

/// Every `static NAME: <once-guard-type> = <init>;` candidate in `masked`, with
/// the name-associated initializer text gathered as described on
/// [`StaticCandidate`].
fn process_once_static_candidates(masked: &str) -> Vec<StaticCandidate> {
    let bytes = masked.as_bytes();
    let needle = b"static";
    let mut candidates = Vec::new();
    let mut i = 0;
    while i + needle.len() <= bytes.len() {
        if &bytes[i..i + needle.len()] != needle {
            i += 1;
            continue;
        }
        // `&'static` is a lifetime reference, not a static item, and the
        // keyword must not be the tail of a longer identifier.
        if i > 0 && (is_ident_byte(bytes[i - 1]) || bytes[i - 1] == b'\'') {
            i += needle.len();
            continue;
        }
        let mut j = skip_ws(bytes, i + needle.len());
        // `static mut NAME` — skip the mutability keyword.
        if masked[j..].starts_with("mut")
            && !bytes.get(j + 3).is_some_and(|byte| is_ident_byte(*byte))
        {
            j = skip_ws(bytes, j + 3);
        }
        let name_start = j;
        while j < bytes.len() && is_ident_byte(bytes[j]) {
            j += 1;
        }
        if name_start == j {
            i += needle.len();
            continue;
        }
        let name = masked[name_start..j].to_owned();
        j = skip_ws(bytes, j);
        if bytes.get(j) != Some(&b':') {
            i += needle.len();
            continue;
        }
        let colon = j;
        let Some(eq) = top_level_byte(masked, colon + 1, b'=') else {
            i += needle.len();
            continue;
        };
        let type_text = &masked[colon + 1..eq];
        if !PROCESS_ONCE_GUARD_TYPES
            .iter()
            .any(|guard| type_text.contains(guard))
        {
            i += needle.len();
            continue;
        }

        let mut init = String::new();
        let decl_end = top_level_byte(masked, eq + 1, b';').unwrap_or(bytes.len());
        init.push_str(&masked[eq + 1..decl_end]);
        for call in ["get_or_init(", "set(", "lazy("] {
            let mut k = 0;
            while let Some(rel) = masked[k..].find(&name) {
                let at = k + rel;
                k = at + name.len();
                // `name` must be a whole identifier, not a prefix/suffix of a
                // longer one, and the method call may be split across lines
                // (`NAME\n    .get_or_init(..)`), so whitespace around the
                // `.` is allowed.
                if at > 0 && is_ident_byte(bytes[at - 1]) {
                    continue;
                }
                let after = at + name.len();
                if bytes.get(after).is_some_and(|byte| is_ident_byte(*byte)) {
                    continue;
                }
                let dot = skip_ws(bytes, after);
                if bytes.get(dot) != Some(&b'.') {
                    continue;
                }
                let call_start = skip_ws(bytes, dot + 1);
                if !masked[call_start..].starts_with(call) {
                    continue;
                }
                let open = call_start + call.len() - 1;
                if let Some(close) = matching_paren(bytes, open) {
                    init.push('\n');
                    init.push_str(&masked[open + 1..close]);
                    k = close + 1;
                }
            }
        }

        let line = masked[..i].matches('\n').count() + 1;
        candidates.push(StaticCandidate { name, line, init });
        i += needle.len();
    }
    candidates
}

/// Ratchet for the config-holder test seam: every process-once
/// static whose initialization path reads the config holder must be classified
/// in `tests/config_derived_statics_census.txt`.
///
/// The call-site audit made the seam safe but lives only in a result
/// doc — a SNAPSHOT, not a ratchet. A `OnceLock`/`LazyLock` initialized from
/// the holder freezes a snapshot; a `reinstall_for_tests` leaves it
/// stale-able. This gate makes the audit durable: a NEW config-derived
/// process-once static fails until it is classified (per-read | republishable |
/// process-lifetime) with a justification.
///
/// KNOWN LIMIT, stated rather than papered over: this is a lexical DIRECT-SCAN.
/// It follows the direct holder accessors plus the one `stance::config()`
/// delegate hop, and the name-associated `get_or_init`/`set`/`lazy` argument,
/// but it does NOT follow a helper fn (e.g. `runtime::RUNTIME` ->
/// `build_runtime()` -> `ambient_io_worker_count()`) nor the leak-on-publish
/// `RwLock` slots. The census records those blind spots by name. It is a
/// live-invariant gate over the direct form, not a proof of absence for the whole
/// class.
///
/// live-invariant gate (ADR-087 D2): watches every live config-derived process-once static against `tests/config_derived_statics_census.txt`; not tripwire precedent.
#[test]
fn config_derived_statics_are_classified() {
    use std::collections::BTreeMap;

    let census_path =
        Path::new(env!("CARGO_MANIFEST_DIR")).join("tests/config_derived_statics_census.txt");
    let census_text = std::fs::read_to_string(&census_path)
        .expect("read tests/config_derived_statics_census.txt");
    let mut census: BTreeMap<String, String> = BTreeMap::new();
    for (index, raw) in census_text.lines().enumerate() {
        let line = raw.trim();
        if line.is_empty() || line.starts_with('#') {
            continue;
        }
        let mut fields = line.split_whitespace();
        let key = fields.next().unwrap_or_default().to_owned();
        let class = fields.next().unwrap_or_default();
        assert!(
            key.contains(':'),
            "census {}:{}: key {key:?} must be `<repo-relative-path>:<STATIC_NAME>`",
            census_path.display(),
            index + 1
        );
        assert!(
            matches!(class, "per-read" | "republishable" | "process-lifetime"),
            "census {}:{}: class {class:?} must be one of per-read | republishable | process-lifetime",
            census_path.display(),
            index + 1
        );
        census.insert(key, class.to_owned());
    }

    let root = repo_root();
    let crates_root = workspace_root().join("crates");
    let mut hits: BTreeMap<String, usize> = BTreeMap::new();
    for_each_rust_source(&crates_root, &mut |path, text| {
        let clean = path.display().to_string().replace('\\', "/");
        // Production source only: a test, bench, or example may legitimately
        // hold a test-scoped once-static.
        if clean.contains("/tests/") || clean.contains("/benches/") || clean.contains("/examples/")
        {
            return;
        }
        let rel = path
            .strip_prefix(&root)
            .unwrap_or(path)
            .display()
            .to_string()
            .replace('\\', "/");
        let masked = mask_strings_and_comments(text);
        let test_regions = cfg_test_regions(text);
        for candidate in process_once_static_candidates(&masked) {
            if test_regions
                .iter()
                .any(|(start, end)| candidate.line >= *start && candidate.line < *end)
            {
                continue;
            }
            if CONFIG_HOLDER_READ_TOKENS
                .iter()
                .any(|token| candidate.init.contains(token))
            {
                hits.insert(format!("{rel}:{}", candidate.name), candidate.line);
            }
        }
    });

    let unclassified: Vec<String> = hits
        .keys()
        .filter(|key| !census.contains_key(*key))
        .cloned()
        .collect();
    assert!(
        unclassified.is_empty(),
        "config-derived process-once static(s) not classified in {}:\n  {}\n\
         A process-once static initialized from the config holder freezes a \
         snapshot, so a `reinstall_for_tests` leaves it stale-able. Classify it \
         (per-read | republishable | process-lifetime) with a one-line \
         justification, or stop deriving it from the holder.",
        census_path.display(),
        unclassified.join("\n  ")
    );

    let stale: Vec<String> = census
        .keys()
        .filter(|key| !hits.contains_key(*key))
        .cloned()
        .collect();
    assert!(
        stale.is_empty(),
        "stale config-derived-static census entr(ies) in {} (no matching hit; \
         shrink the census in the same change):\n  {}",
        census_path.display(),
        stale.join("\n  ")
    );
}

/// ADR-070: the writer fence. `degenbot-db`'s write substrate (the `writer`
/// feature: the `write/` module, `open_for_writes`, `open_in_memory_for_writes`)
/// is enabled ONLY by the updater shells (plus `degenbot-fixture-tools`, the
/// offline updater shell of ADR-070 D2's addendum); every other crate opens the
/// DB read-only. A production `src` source in any other crate that names a
/// write-capable constructor is a fence breach — the source-level gate the
/// cargo feature alone cannot enforce, because workspace feature unification
/// re-enables `writer` through a shared updater dependency.
/// live-invariant gate (ADR-087 D2): watches the production `src` of every live crate for write-capable DB constructors outside the updater shells; not tripwire precedent.
#[test]
fn only_the_updater_shells_open_the_db_for_writes() {
    const WRITER_OWNERS: [&str; 6] = [
        "degenbot-db",
        "degenbot-aave",
        "degenbot-pool-updater",
        "degenbot-cli-core",
        "degenbot_rs",
        // ADR-070 D2 addendum: the NON-PUBLISHABLE offline updater/fixture
        // shell. The two capture generators now live under this package's
        // `src/bin/`, and a `src/bin/` target is production
        // `src` — so the fence now scans programs that run the REAL
        // `the pool coordinator` / `run_aave_update` chunk loops and therefore need
        // a writer. Their write opens are TEMPORARY HARNESS DBs only:
        // `FixtureDb::open_for_writes` seeds the throwaway DB each recorded
        // chunk applies to and `LedgerDb::open_for_writes` opens the replay DB
        // the SQL goldens are dumped from, both under a `TempDir`. The fixtures
        // themselves are written by plain `fs::write` (or not at all under
        // `--check`), so no operator DB is reachable from here. This exempts
        // THIS package by name: a `src/bin/` program here that opened a durable
        // DB would be a new production write path and needs its own D2 decision
        // (it would have to change this line, not inherit it).
        "degenbot-fixture-tools",
    ];
    let forbidden = ["open_for_writes", "open_in_memory_for_writes"];
    let mut violations = Vec::new();
    for (name, manifest_path) in workspace_packages() {
        if !name.starts_with("degenbot") || WRITER_OWNERS.contains(&name.as_str()) {
            continue;
        }
        let Some(crate_dir) = Path::new(&manifest_path).parent() else {
            continue;
        };
        let src = crate_dir.join("src");
        if !src.exists() {
            continue;
        }
        for_each_rust_source(&src, &mut |path, text| {
            let clean = path.display().to_string().replace('\\', "/");
            // Test modules (a `tests.rs` file or a `src/**/tests/` directory)
            // may exercise the writer; the fence is on production sources.
            if clean.ends_with("/tests.rs") || clean.contains("/tests/") {
                return;
            }
            let test_regions = cfg_test_regions(text);
            for (index, line) in text.lines().enumerate() {
                let line_number = index + 1;
                if test_regions
                    .iter()
                    .any(|(start, end)| line_number >= *start && line_number < *end)
                {
                    continue;
                }
                for symbol in forbidden {
                    if line.contains(symbol) {
                        violations.push(format!("{}:{line_number}: {symbol}", path.display()));
                    }
                }
            }
        });
    }
    assert!(
        violations.is_empty(),
        "ADR-070 writer fence breach: a non-updater crate's production source \
         references a write-capable constructor: {violations:?}"
    );
}

/// ADR-070 binding #2b: schema init accepts only (path, capability, flags) — no
/// data-bearing parameter. `ensure_schema_at_open` and `heal_database` are the
/// two entry points that build/repair the schema; the DDL is the embedded
/// constant and the heal reads the file its `MaintenanceGuard` holds, so
/// neither may grow a bytes/rows/schema-content argument. A TEXT gate on the
/// parameter types.
/// live-invariant gate (ADR-087 D2): watches the signatures of the live `ensure_schema_at_open` and `heal_database`; not tripwire precedent.
#[test]
fn schema_init_functions_accept_only_path_and_flags() {
    let db_src = workspace_root().join("crates/foundation/degenbot-db/src");
    let cases = [
        ("migrate.rs", "ensure_schema_at_open"),
        ("heal.rs", "heal_database"),
    ];
    let allowed = ["&Path", "&MaintenanceGuard", "bool", "F"];
    let mut violations = Vec::new();
    for (file, function) in cases {
        let path = db_src.join(file);
        let text = std::fs::read_to_string(&path).expect("read schema-init source");
        for ty in param_types_of(&text, function) {
            if !allowed.contains(&ty.as_str()) {
                violations.push(format!("{file}: {function} parameter type {ty:?}"));
            }
        }
    }
    assert!(
        violations.is_empty(),
        "ADR-070 binding #2b breach: schema init grew a data-bearing parameter: {violations:?}"
    );
}

/// The declared parameter types of `fn <name>` in `text` (masked, so a
/// parenthesized default or a comment cannot confuse the scan).
fn param_types_of(text: &str, function: &str) -> Vec<String> {
    let masked = mask_strings_and_comments(text);
    let bytes = masked.as_bytes();
    let needle = format!("fn {function}");
    let start = masked.find(&needle).expect("function present");
    let open = start + masked[start..].find('(').expect("parameter list");
    let close = matching_paren(bytes, open).expect("matching paren");
    let inner = &masked[open + 1..close];
    split_top_level(inner)
        .into_iter()
        .filter(|param| !param.trim().is_empty())
        .map(|param| {
            param
                .split_once(':')
                .expect("parameter has a type")
                .1
                .trim()
                .to_owned()
        })
        .collect()
}

/// ADR-084 D1: the capability catalog is authoritative and mechanically
/// pinned. `docs/capabilities.md` must name every publishable crate at least
/// once, every home path must resolve against the module tree, every umbrella
/// alias must land on a catalogged crate, and the console rows must carry the
/// consumer (v) task.
///
/// live-invariant gate (ADR-087 D2): watches the live capability catalog
/// against the crates and door items it names; not tripwire precedent.
#[test]
fn capability_catalog_covers_every_public_crate() {
    let catalog_path = repo_root().join("docs/capabilities.md");
    let catalog = std::fs::read_to_string(&catalog_path).expect("read docs/capabilities.md");

    // Parse catalog table rows (skip header and separator lines).
    let rows: Vec<Vec<String>> = catalog
        .lines()
        .filter(|line| line.trim_start().starts_with("| **"))
        .map(catalog_cells)
        .collect();
    assert!(
        rows.len() >= 30,
        "capability catalog lost rows: {}",
        rows.len()
    );

    // Publishable workspace members (publish != []).
    let (publishable, manifest_of) = publishable_members();
    assert!(!publishable.is_empty(), "cargo metadata found no members");

    // Homes named by the catalog.
    let mut catalogged = std::collections::BTreeSet::<String>::default();
    for row in &rows {
        assert!(row.len() >= 6, "catalog row malformed: {row:?}");
        for token in backtick_spans(&row[1]) {
            if !token.starts_with("degenbot") {
                continue;
            }
            let mut parts = token.split("::");
            let crate_name = parts.next().expect("crate token");
            let package_name = crate_name.replace('_', "-");
            assert!(
                publishable.contains(&package_name),
                "catalog home {crate_name:?} is not a publishable workspace member"
            );
            let modules: Vec<&str> = parts.collect();
            if !modules.is_empty() {
                let src = Path::new(manifest_of.get(&package_name).expect("manifest"))
                    .parent()
                    .expect("manifest parent")
                    .join("src");
                resolve_module_path(&src, &modules, &token);
            }
            catalogged.insert(package_name);
        }
    }

    // Every door item the catalog names resolves to real code (ADR-084 D1's
    // "every entry resolves to real code (gate-checked)").
    assert_catalog_door_items_resolve(&rows, &manifest_of);

    // Every publishable crate appears at least once.
    let uncovered: Vec<&String> = publishable.difference(&catalogged).collect();
    assert!(
        uncovered.is_empty(),
        "publishable crates missing from docs/capabilities.md: {uncovered:?} \
         (add a catalog row or make the crate unpublishable)"
    );

    // Every umbrella alias lands on a catalogged crate, and the catalog's
    // stated alias count matches the facade (the umbrella row is the map).
    let facade_lib =
        std::fs::read_to_string(workspace_root().join("crates/facade/degenbot/src/lib.rs"))
            .expect("read facade lib.rs");
    assert_umbrella_aliases_catalogged(&facade_lib, &catalogged);

    // The console rows carry consumer (v).
    for row in &rows {
        let console_row = backtick_spans(&row[1])
            .iter()
            .any(|t| t.starts_with("degenbot_cli"));
        if console_row {
            assert!(
                row[4].contains("(v)"),
                "console catalog row lost consumer (v): {row:?}"
            );
        }
    }
}

/// Split a markdown table row into cells (leading empty cell dropped).
fn catalog_cells(line: &str) -> Vec<String> {
    line.split('|')
        .map(str::trim)
        .map(str::to_owned)
        .skip(1)
        .collect()
}

/// Backtick-delimited spans in `s` (the odd-indexed segments of a split on
/// the backtick character).
fn backtick_spans(s: &str) -> Vec<String> {
    s.split('`')
        .enumerate()
        .filter(|(index, _)| index % 2 == 1)
        .map(|(_, span)| span.to_owned())
        .collect()
}

/// Whether a backticked span names a Rust item path (`WorkerRole`,
/// `sim::registry::PoolEntry`) rather than describing the door
/// (`pub(crate)`, `config show --resolved`, `pools_deep_path_allowlist.txt`).
fn is_item_path(token: &str) -> bool {
    token.split("::").all(|segment| {
        let mut chars = segment.chars();
        chars
            .next()
            .is_some_and(|first| first.is_ascii_alphabetic() || first == '_')
            && chars.all(|c| c.is_ascii_alphanumeric() || c == '_')
    })
}

/// Every segment of `modules` must be a declared `pub mod` or a real file
/// under `src` — the catalog may not name a path that does not compile.
fn resolve_module_path(src: &Path, modules: &[&str], token: &str) {
    let mut dir = src.to_path_buf();
    for segment in modules {
        let file = dir.join(format!("{segment}.rs"));
        let nested = dir.join(segment).join("mod.rs");
        let declared = file.exists()
            || nested.exists()
            || mod_declared_in(&dir.join("lib.rs"), segment)
            || mod_declared_in(&dir.join("mod.rs"), segment);
        assert!(
            declared,
            "catalog home {token:?}: segment {segment:?} does not resolve under {}",
            src.display()
        );
        dir = dir.join(segment);
    }
}

/// Every door item the catalog names resolves to real code (ADR-084 D1's
/// "every entry resolves to real code (gate-checked)" — the homes are checked
/// by the caller; the door-items column is checked here). A door item is a
/// backticked identifier path of any case — a qualified path
/// (`degenbot_pools::sim::registration_refusal::SpecRefusal` resolves against
/// the crate it names, `sim::registry::PoolEntry` against the row's home) or a
/// bare item name (`WorkerRole`, `build_v2`) — and must be declared somewhere
/// in the crate it resolves against. A backticked span that is not an
/// identifier path (`pub(crate)`, `config show --resolved`) describes the door
/// rather than naming an item.
fn assert_catalog_door_items_resolve(
    rows: &[Vec<String>],
    manifest_of: &std::collections::BTreeMap<String, String>,
) {
    for row in rows {
        let home_crates: Vec<String> = backtick_spans(&row[1])
            .iter()
            .filter(|token| token.starts_with("degenbot"))
            .map(|token| {
                token
                    .split("::")
                    .next()
                    .expect("crate token")
                    .replace('_', "-")
            })
            .collect();
        for token in backtick_spans(&row[3]) {
            if !is_item_path(&token) {
                continue;
            }
            // The token's first segment decides the crate: when it names a
            // workspace crate (`degenbot_pools::sim::...::SpecRefusal`) the
            // item resolves against that crate; otherwise the token is
            // crate-relative (`sim::registry::PoolEntry`) or bare
            // (`WorkerRole`) and resolves against the row's home crate(s).
            let named_crate = token
                .split("::")
                .next()
                .expect("crate token")
                .replace('_', "-");
            let target_crates: Vec<String> = if manifest_of.contains_key(&named_crate) {
                vec![named_crate]
            } else {
                home_crates.clone()
            };
            let resolved = target_crates.iter().any(|package_name| {
                let Some(manifest) = manifest_of.get(package_name) else {
                    return false;
                };
                let src = Path::new(manifest)
                    .parent()
                    .expect("manifest parent")
                    .join("src");
                resolve_door_item(&src, token.as_str())
            });
            assert!(
                resolved,
                "catalog door item {token:?} does not resolve to a declared pub item \
                 in any of {target_crates:?} (row {:?})",
                row[0]
            );
        }
    }
}

/// A door item resolves when the crate it resolves against declares its item
/// segment — the last `::` segment, or the whole bare name: a visible
/// declaration (`pub fn`, `pub async fn`, `pub const fn`, `pub unsafe fn`,
/// `pub struct`, `pub enum`, `pub trait`, `pub type`, `pub const`, `pub mod`)
/// anywhere under the crate's `src/`, or a `pub use` re-export of the name.
fn resolve_door_item(src: &Path, token: &str) -> bool {
    let item = token.rsplit("::").next().expect("item segment");
    let declared = |text: &str| {
        text.lines().any(|line| {
            let line = line.trim_start();
            // A re-exported door item (`pub use ...::{Config}`) is as declared
            // as a local one — the catalog names the door, not the definition
            // site.
            if line.starts_with("pub use ") && line.contains(item) {
                return true;
            }
            [
                "pub fn ",
                "pub async fn ",
                "pub const fn ",
                "pub unsafe fn ",
                "pub struct ",
                "pub enum ",
                "pub trait ",
                "pub type ",
                "pub const ",
                "pub mod ",
            ]
            .iter()
            .any(|kw| {
                line.strip_prefix(kw).is_some_and(|rest| {
                    // A raw identifier keeps its `r#` prefix in source;
                    // strip it so the item name compares bare. The match is
                    // on the item name followed by a non-identifier char so
                    // `Pool` does not match `PoolEntry`.
                    let name = rest.strip_prefix("r#").unwrap_or(rest);
                    name.strip_prefix(item).is_some_and(|after| {
                        after
                            .chars()
                            .next()
                            .is_none_or(|c| !(c.is_alphanumeric() || c == '_'))
                    })
                })
            })
        })
    };
    let mut resolved = false;
    for_each_rust_source(src, &mut |_, text| {
        resolved = resolved || declared(text);
    });
    resolved
}

fn mod_declared_in(file: &Path, segment: &str) -> bool {
    match std::fs::read_to_string(file) {
        Ok(text) => text.lines().any(|line| {
            let line = line.trim();
            let Some(rest) = line.strip_prefix("pub mod ") else {
                return false;
            };
            let name = rest.trim_end_matches([';', '{']).trim();
            name == segment
        }),
        Err(_) => false,
    }
}

/// Publishable workspace members (`publish != []`) with their manifest paths.
fn publishable_members() -> (
    std::collections::BTreeSet<String>,
    std::collections::BTreeMap<String, String>,
) {
    let mut publishable = std::collections::BTreeSet::<String>::default();
    let mut manifest_of = std::collections::BTreeMap::<String, String>::default();
    let out = Command::new("cargo")
        .arg("metadata")
        .arg("--format-version")
        .arg("1")
        .arg("--manifest-path")
        .arg(manifest_flag())
        .arg("--no-deps")
        .output()
        .expect("cargo metadata spawn");
    assert!(out.status.success(), "cargo metadata failed");
    let v: serde_json::Value = serde_json::from_slice(&out.stdout).expect("cargo metadata json");
    for package in v["packages"].as_array().expect("packages array") {
        let name = package["name"].as_str().expect("name").to_owned();
        if package["publish"].as_array().is_some() {
            continue; // publish = [] -> unpublishable
        }
        publishable.insert(name.clone());
        manifest_of.insert(
            name,
            package["manifest_path"]
                .as_str()
                .expect("manifest")
                .to_owned(),
        );
    }
    (publishable, manifest_of)
}

/// Every umbrella alias lands on a catalogged crate, and the catalog's stated
/// alias count matches the facade (the umbrella row is the capability map).
fn assert_umbrella_aliases_catalogged(
    facade_lib: &str,
    catalogged: &std::collections::BTreeSet<String>,
) {
    let alias_count = facade_lib
        .lines()
        .filter(|line| line.trim().starts_with("pub use degenbot"))
        .count();
    assert_eq!(
        alias_count, 57,
        "the umbrella alias count moved; update the catalog row that states it"
    );
    for line in facade_lib.lines() {
        let line = line.trim();
        let Some(rest) = line.strip_prefix("pub use degenbot") else {
            continue;
        };
        let end = rest
            .find("::")
            .or_else(|| rest.find(" as "))
            .expect("alias target");
        let target = format!("degenbot{}", &rest[..end]).replace('_', "-");
        assert!(
            catalogged.contains(&target),
            "umbrella alias target {target:?} has no docs/capabilities.md row"
        );
    }
}

/// Strip the `cargo tree` glyphs from a line, then take `<name>` from
/// `<name> v<version>`. Unicode box-drawing glyphs (`│ ├── └ ─`), not ASCII,
/// prefix every non-root tree line.
fn tree_entry_name(line: &str) -> &str {
    let entry = line
        .trim_start_matches([' ', '│', '├', '└', '─', '|', '`', '+', '-', '\\'])
        .trim();
    entry.split(" v").next().unwrap_or(entry).trim()
}

/// One `dependency_charter.txt` rule, with its 1-based source line so a
/// refusal can name the line to repair.
struct CharterRule {
    line: usize,
    targets: Vec<String>,
    prefixes: Vec<String>,
    except: Vec<String>,
}

/// One expanded rule: the member crates it applies to and the forbidden
/// package-name prefixes it forbids.
type CharterGroup = (Vec<String>, Vec<String>);

/// Expansion outcome: the per-rule groups, or the named defect that refused
/// them.
type CharterExpansion = Result<Vec<CharterGroup>, String>;

/// Parse charter text into rules. A syntax defect fails with the line that
/// needs repair; only the committed file is parsed.
fn parse_charter(charter: &str) -> Vec<CharterRule> {
    let mut rules = Vec::new();
    for (index, raw) in charter.lines().enumerate() {
        let line = raw.trim();
        if line.is_empty() || line.starts_with('#') {
            continue;
        }
        let lineno = index + 1;
        let (head, except) = match line.split_once(';') {
            Some((head, clause)) => {
                let clause = clause.trim();
                assert!(
                    clause.starts_with("except"),
                    "dependency_charter.txt:{lineno}: `; except <crate>...` expected, found {clause:?}"
                );
                (
                    head,
                    clause
                        .strip_prefix("except")
                        .expect("asserted `except` keyword")
                        .split_whitespace()
                        .map(str::to_owned)
                        .collect::<Vec<_>>(),
                )
            }
            None => (line, Vec::new()),
        };
        let (targets, prefixes) = head.split_once(':').unwrap_or((head, ""));
        let targets: Vec<String> = targets.split_whitespace().map(str::to_owned).collect();
        let prefixes: Vec<String> = prefixes.split_whitespace().map(str::to_owned).collect();
        assert!(
            !targets.is_empty() && !prefixes.is_empty(),
            "dependency_charter.txt:{lineno}: a rule needs `<targets> : <prefixes>` with at least one of each"
        );
        rules.push(CharterRule {
            line: lineno,
            targets,
            prefixes,
            except,
        });
    }
    rules
}

/// Expand charter rules into per-rule (member crates, forbidden prefixes)
/// groups. Every exception and every target is refused by name when it is not
/// a publishable member: a stale target checks no tree, and a vacuous
/// exception withholds nothing. Exceptions are validated on every rule shape,
/// so an explicit-target rule cannot carry an unknown name unchecked.
fn expand_charter_rules(
    rules: &[CharterRule],
    members: &std::collections::BTreeSet<String>,
) -> CharterExpansion {
    let mut groups: Vec<CharterGroup> = Vec::new();
    for rule in rules {
        for name in &rule.except {
            ensure_publishable_member(rule, "except", name, members)?;
        }
        let crates = if rule.targets.len() == 1 && rule.targets[0] == "*" {
            members
                .iter()
                .filter(|member| !rule.except.contains(member))
                .cloned()
                .collect()
        } else {
            for target in &rule.targets {
                ensure_publishable_member(rule, "target", target, members)?;
            }
            rule.targets.clone()
        };
        groups.push((crates, rule.prefixes.clone()));
    }
    Ok(groups)
}

/// Refuse a charter name that is not a publishable workspace member.
fn ensure_publishable_member(
    rule: &CharterRule,
    kind: &str,
    name: &str,
    members: &std::collections::BTreeSet<String>,
) -> Result<(), String> {
    if members.contains(name) {
        return Ok(());
    }
    Err(format!(
        "dependency_charter.txt:{}: rule {kind} {name:?} is not a publishable workspace member; \
         a name outside that set withholds or checks nothing",
        rule.line
    ))
}

/// ADR-084 D3: the dependency charter is the published contract. Every rule
/// in `dependency_charter.txt` is asserted over `cargo tree` at single-package,
/// default-feature resolution: one batched spawn settles a clean rule, and a
/// dirty batch falls back to the per-crate trees, the only exact attribution.
///
/// live-invariant gate (ADR-087 D2): watches the resolved dependency tree of every live crate against `tests/dependency_charter.txt`; not tripwire precedent.
#[test]
fn dependency_charter_is_respected() {
    let charter_path = Path::new(env!("CARGO_MANIFEST_DIR")).join("tests/dependency_charter.txt");
    let charter = std::fs::read_to_string(&charter_path).expect("read dependency_charter.txt");

    // Publishable workspace members.
    let out = Command::new("cargo")
        .arg("metadata")
        .arg("--format-version")
        .arg("1")
        .arg("--manifest-path")
        .arg(manifest_flag())
        .arg("--no-deps")
        .output()
        .expect("cargo metadata spawn");
    assert!(out.status.success(), "cargo metadata failed");
    let v: serde_json::Value = serde_json::from_slice(&out.stdout).expect("cargo metadata json");
    let members: std::collections::BTreeSet<String> = v["packages"]
        .as_array()
        .expect("packages array")
        .iter()
        .filter(|package| package["publish"].as_array().is_none())
        .filter_map(|package| package["name"].as_str())
        .map(str::to_owned)
        .collect();
    assert!(!members.is_empty(), "no publishable members found");

    let rules = parse_charter(&charter);
    assert!(!rules.is_empty(), "dependency charter lost its rules");

    // Expand rules into per-rule (crates, forbidden prefixes) groups.
    let expansion = expand_charter_rules(&rules, &members);
    assert!(expansion.is_ok(), "{expansion:?}");
    let groups = expansion.expect("charter names only publishable members");
    let checks: usize = groups.iter().map(|(crates, _)| crates.len()).sum();
    assert!(checks >= 30, "charter coverage collapsed: {checks} checks");

    let mut violations: Vec<String> = Vec::new();
    for (rule_crates, prefixes) in &groups {
        // One batched spawn settles a clean rule: feature unification across the
        // selected members can only ADD edges (the claim `core_crates_are_pyo3_free_under_default_features`
        // runs on), so a batch with no forbidden name proves every member's tree
        // clean. A dirty batch — or a single-crate rule, whose batch would only
        // restate its own attribution tree — pays the per-crate attribution loop,
        // the only exact verdict at the charter's single-package resolution.
        let needs_attribution = rule_crates.len() <= 1
            || batched_cargo_tree(rule_crates).lines().any(|line| {
                let name = tree_entry_name(line);
                prefixes
                    .iter()
                    .any(|prefix| name.starts_with(prefix.as_str()))
            });
        if !needs_attribution {
            continue;
        }
        for crate_name in rule_crates {
            for line in cargo_tree_of(crate_name).lines().skip(1) {
                let name = tree_entry_name(line);
                if name.is_empty() {
                    continue;
                }
                for prefix in prefixes {
                    if name.starts_with(prefix.as_str()) {
                        violations.push(format!("{crate_name}: {name} (prefix {prefix})"));
                    }
                }
            }
        }
    }
    assert!(
        violations.is_empty(),
        "dependency charter violations (ADR-084 D3): {violations:#?}"
    );
}

/// Red fixture for charter name validation: an `except` naming a crate cargo
/// does not publish (the binding shell is `publish = false`) withholds
/// nothing, so it must be refused by name rather than silently expanded.
#[test]
fn charter_refuses_a_vacuous_exception() {
    let members: std::collections::BTreeSet<String> =
        ["degenbot-core".to_owned()].into_iter().collect();
    let rules = parse_charter("*: pyo3 zstd ; except degenbot-python\n");
    let defect =
        expand_charter_rules(&rules, &members).expect_err("a vacuous exception must be refused");
    assert!(defect.contains("dependency_charter.txt:1"), "{defect}");
    assert!(defect.contains("except \"degenbot-python\""), "{defect}");
    assert!(
        defect.contains("not a publishable workspace member"),
        "{defect}"
    );
}

/// Red fixture for the target side of the same validation: a rule naming no
/// publishable member checks no tree, so it must be refused by name.
#[test]
fn charter_refuses_an_unknown_target() {
    let members: std::collections::BTreeSet<String> =
        ["degenbot-core".to_owned()].into_iter().collect();
    let rules = parse_charter("degenbot-nope: pyo3\n");
    let defect =
        expand_charter_rules(&rules, &members).expect_err("an unknown target must be refused");
    assert!(defect.contains("target \"degenbot-nope\""), "{defect}");
    assert!(
        defect.contains("not a publishable workspace member"),
        "{defect}"
    );
}

/// An exception that names a publishable member subtracts exactly that member.
#[test]
fn charter_exception_subtracts_a_publishable_member() {
    let members: std::collections::BTreeSet<String> =
        ["degenbot-core".to_owned(), "degenbot-pools".to_owned()]
            .into_iter()
            .collect();
    let rules = parse_charter("*: pyo3 ; except degenbot-core\n");
    let groups = expand_charter_rules(&rules, &members).expect("publishable names");
    assert_eq!(groups[0].0, vec!["degenbot-pools".to_owned()]);
}

/// Red fixture for the grammar's exception on an explicit-target rule: the
/// target is publishable, so only the unknown exception can fail the rule.
#[test]
fn charter_refuses_an_unknown_exception_on_an_explicit_target() {
    let members: std::collections::BTreeSet<String> =
        ["degenbot-core".to_owned()].into_iter().collect();
    let rules = parse_charter("degenbot-core: pyo3 ; except degenbot-nope\n");
    let defect = expand_charter_rules(&rules, &members)
        .expect_err("an unknown exception must be refused on any target shape");
    assert!(defect.contains("dependency_charter.txt:1"), "{defect}");
    assert!(defect.contains("except \"degenbot-nope\""), "{defect}");
    assert!(
        defect.contains("not a publishable workspace member"),
        "{defect}"
    );
}

/// ADR-098 D1/D6: the foreign consumer seam is proven from outside this
/// workspace's built-in adapter. `examples/degenbot-execution-sample` implements
/// and drives an `ExecutionAdapter` over the neutral opportunity descriptors, so
/// neither its manifest nor its normal dependency tree may carry the built-in
/// command executor.
///
/// live-invariant gate (ADR-087 D2): watches the foreign sample's manifest edge
/// and its resolved tree; not tripwire precedent.
#[test]
fn foreign_execution_sample_carries_no_concrete_executor_edge() {
    const SAMPLE: &str = "degenbot-execution-sample";
    let manifest = workspace_root().join("examples/degenbot-execution-sample/Cargo.toml");
    let text = std::fs::read_to_string(&manifest).expect("read sample manifest");
    let declared: Vec<&str> = text
        .lines()
        .map(str::trim_start)
        .filter(|line| line.starts_with("degenbot-executor"))
        .collect();
    assert!(
        declared.is_empty(),
        "the foreign consumer sample must not declare the built-in executor (ADR-098 D1): {declared:#?}"
    );

    let tree = cargo_tree_of(SAMPLE);
    let offenders: Vec<&str> = tree
        .lines()
        .skip(1)
        .filter(|line| {
            let entry = line
                .trim_start_matches([' ', '│', '├', '└', '─', '|', '`', '+', '-', '\\'])
                .trim();
            !entry.is_empty()
                && entry.split(" v").next().unwrap_or(entry).trim() == "degenbot-executor"
        })
        .collect();
    assert!(
        offenders.is_empty(),
        "the foreign sample's dependency tree reached the built-in executor: {offenders:#?}"
    );
}

/// ADR-084 D4: capability layers, honestly named — edge direction is enforced
/// over the `role_edge_direction_census.txt` allowlist, which can only shrink.
#[test]
fn role_edge_direction_is_enforced() {
    let census_path =
        Path::new(env!("CARGO_MANIFEST_DIR")).join("tests/role_edge_direction_census.txt");
    let census =
        std::fs::read_to_string(&census_path).expect("read role_edge_direction_census.txt");
    let allowed: std::collections::BTreeSet<String> = census
        .lines()
        .map(str::trim)
        .filter(|line| !line.is_empty() && !line.starts_with('#'))
        .map(|line| {
            line.split(" :")
                .next()
                .expect("allowlist row")
                .trim()
                .to_owned()
        })
        .collect();

    let out = Command::new("cargo")
        .arg("metadata")
        .arg("--format-version")
        .arg("1")
        .arg("--manifest-path")
        .arg(manifest_flag())
        .arg("--no-deps")
        .output()
        .expect("cargo metadata spawn");
    assert!(out.status.success(), "cargo metadata failed");
    let v: serde_json::Value = serde_json::from_slice(&out.stdout).expect("cargo metadata json");

    // Role rank per member: foundation=0 < engine=1 < integrations=2.
    // shells/facade compose and stay unranked.
    let rank = |role: &str| match role {
        "foundation" => Some(0u8),
        "engine" => Some(1),
        "integrations" => Some(2),
        _ => None,
    };
    let mut role_of = std::collections::BTreeMap::<String, String>::default();
    let mut deps_of = std::collections::BTreeMap::<String, Vec<String>>::default();
    for package in v["packages"].as_array().expect("packages array") {
        let name = package["name"].as_str().expect("name").to_owned();
        let manifest = package["manifest_path"].as_str().expect("manifest");
        let crates_marker = format!("{}/crates/", workspace_root().display());
        if let Some(rest) = manifest.strip_prefix(&crates_marker) {
            role_of.insert(
                name.clone(),
                rest.split('/').next().expect("role").to_owned(),
            );
        }
        let deps: Vec<String> = package["dependencies"]
            .as_array()
            .expect("dependencies array")
            .iter()
            .filter(|d| d["kind"].as_str().is_none())
            .filter_map(|d| d["name"].as_str())
            .filter(|n| n.starts_with("degenbot"))
            .map(str::to_owned)
            .collect();
        deps_of.insert(name, deps);
    }
    assert!(role_of.len() >= 30, "role map collapsed: {}", role_of.len());

    let mut violations: Vec<String> = Vec::new();
    for (dependent, role) in &role_of {
        let Some(dependent_rank) = rank(role) else {
            continue;
        };
        for dep in &deps_of[dependent] {
            let Some(dep_role) = role_of.get(dep) else {
                continue;
            };
            let Some(dep_rank) = rank(dep_role) else {
                continue;
            };
            if dep_rank <= dependent_rank {
                continue;
            }
            let edge = format!("{dependent} -> {dep}");
            if !allowed.contains(&edge) {
                violations.push(format!(
                    "{edge} ({dependent}:{role} depends on {dep}:{dep_role})"
                ));
            }
        }
    }
    assert!(
        violations.is_empty(),
        "upward role edges outside the census (ADR-084 D4,          role_edge_direction_census.txt): {violations:#?}"
    );
}

/// One row of the authored door table: a capability door, the crate that owns
/// the tree behind it, and the scan that reads a bypass out of one source text.
///
/// A door is the curated surface a capability module presents (ADR-084 D2); a
/// path naming a module *beneath* it reaches past the door. Every row declares
/// what the checker needs and nothing else, so no per-door branch lives in the
/// checker.
struct DoorRule {
    /// The door this row guards, as its red message spells it.
    door: &'static str,
    /// The owning crate, repo-relative under `rust/`: its own sources name the
    /// tree's modules directly instead of crossing the door.
    owner: &'static str,
    /// The repair the red message names.
    repair: &'static str,
    /// The census under `tests/` that grandfathers the bypasses the tree still
    /// contains, or `None` when none survives.
    census: Option<&'static str>,
    /// The bypasses one source text names.
    scan: fn(&str) -> BTreeSet<String>,
}

/// The solve door: the curated `degenbot_pools::solve` surface (ADR-084).
const SOLVE_DOOR: DoorRule = DoorRule {
    door: "degenbot_pools::solve",
    owner: "crates/foundation/degenbot-pools",
    repair: "name the item at the `solve` door, never a module beneath it",
    census: None,
    scan: solve_door_paths,
};

/// The pools root door's four capability modules: `families`, `sim`, `solve`
/// and `state` (ADR-084).
const POOLS_DOOR: DoorRule = DoorRule {
    door: "degenbot_pools (families, sim, solve, state)",
    owner: "crates/foundation/degenbot-pools",
    repair: "name the capability module at the pools root, never a module beneath it",
    census: Some("pools_deep_path_allowlist.txt"),
    scan: pools_deep_paths,
};

/// The engine's two capability doors: `bot_core` and `arb_engine`.
const ENGINE_DOOR: DoorRule = DoorRule {
    door: "degenbot_bot::bot_core and degenbot_bot::arb_engine",
    owner: "crates/engine/degenbot-bot",
    repair: "name an item at the `bot_core` / `arb_engine` door, never an \
              implementation module beneath it",
    census: None,
    scan: engine_door_paths,
};

/// The authored door table: one row per capability door whose consumer paths
/// this target judges. A new door is a row here; the checker does not change.
const DOOR_TABLE: [&DoorRule; 3] = [&SOLVE_DOOR, &POOLS_DOOR, &ENGINE_DOOR];

/// The workspace source surface a consumer reference may live in: `rust/crates`
/// and `rust/examples`. Test and example targets are separate crates that
/// cannot see `pub(crate)`, which is how a lab ends up naming an implementation
/// module; a row's own crate is excluded by the row. The `rust/tools` lab
/// packages are outside this surface, so their diagnostic I/O stays out of the
/// door rows.
const CONSUMER_ROOTS: [&str; 2] = ["crates", "examples"];

/// ADR-084 D2: a capability home is a door, not a tree. Every row of
/// [`DOOR_TABLE`] is judged the same way — the bypasses the consumer surface
/// names outside the owning crate, reconciled in BOTH directions against the
/// row's census: an unlisted bypass is a new one, and a row with no remaining
/// reference is stale and leaves in the change that repoints its last use.
/// live-invariant gate (ADR-087 D2): watches every live `.rs` reference to a `degenbot_pools` module beneath a capability door, to a solve-tree module, and to a `degenbot_bot` module beneath a capability door; not tripwire precedent.
#[test]
fn consumer_paths_cross_only_the_door() {
    for rule in DOOR_TABLE {
        check_consumer_paths(rule);
    }
}

fn check_consumer_paths(rule: &DoorRule) {
    let referenced = consumer_references(rule);
    let census = rule.census.map_or_default(census_rows);
    let verdict = door_verdict(&referenced, &census);
    assert!(
        verdict.unlisted.is_empty(),
        "`{}` door bypass(es) (ADR-084 D2: {}): {:#?}",
        rule.door,
        rule.repair,
        verdict.unlisted
    );
    assert!(
        verdict.stale.is_empty(),
        "stale row(s) in the `{}` door's census (no remaining reference; the \
         census only shrinks — drop the row in the change that repoints its \
         last use): {:#?}",
        rule.door,
        verdict.stale
    );
}

/// Every bypass of `rule`'s door the consumer surface names.
fn consumer_references(rule: &DoorRule) -> BTreeSet<String> {
    let owner = workspace_root().join(rule.owner);
    let mut referenced = BTreeSet::new();
    for root in CONSUMER_ROOTS {
        for_each_rust_source(&workspace_root().join(root), &mut |path, text| {
            // The owning crate names its own modules directly.
            if path.starts_with(&owner) {
                return;
            }
            // This file's own text is the rule, not a consumer reference: the
            // doc comments name the modules each row rejects and the door rows
            // pin canonical type paths, so counting it would let the file
            // satisfy its own census rows.
            if path.file_name().and_then(|name| name.to_str()) == Some("architecture_gates.rs") {
                return;
            }
            referenced.extend((rule.scan)(text));
        });
    }
    referenced
}

/// The rows of one census file under `tests/`, comments and blank lines
/// dropped. An empty census is refused: a door with nothing grandfathered
/// carries no census at all, and an empty file would otherwise reconcile clean
/// because it examined nothing.
fn census_rows(name: &str) -> BTreeSet<String> {
    let path = Path::new(env!("CARGO_MANIFEST_DIR"))
        .join("tests")
        .join(name);
    let text = std::fs::read_to_string(&path)
        .map_err(|error| format!("{}: {error}", path.display()))
        .expect("the door census is readable");
    let rows: BTreeSet<String> = text
        .lines()
        .map(str::trim)
        .filter(|line| !line.is_empty() && !line.starts_with('#'))
        .map(str::to_owned)
        .collect();
    assert!(
        !rows.is_empty(),
        "{} has no rows; a door with nothing grandfathered carries no census",
        path.display()
    );
    rows
}

/// The two directions of one door's census reconciliation.
struct DoorVerdict {
    /// References with no census row: new bypasses.
    unlisted: Vec<String>,
    /// Census rows with no reference: the rows the change must drop.
    stale: Vec<String>,
}

fn door_verdict(referenced: &BTreeSet<String>, census: &BTreeSet<String>) -> DoorVerdict {
    DoorVerdict {
        unlisted: referenced.difference(census).cloned().collect(),
        stale: census.difference(referenced).cloned().collect(),
    }
}

/// The stale direction, on a synthetic census: a row whose last reference is
/// gone is a finding, not a row that quietly satisfies itself forever.
#[test]
fn a_stale_door_census_row_is_a_finding() {
    let referenced: BTreeSet<String> = ["degenbot_pools::families::solidly".to_owned()].into();
    let census: BTreeSet<String> = [
        "degenbot_pools::families::solidly".to_owned(),
        "degenbot_pools::solve::runtime".to_owned(),
    ]
    .into();
    let verdict = door_verdict(&referenced, &census);
    assert_eq!(
        verdict.stale,
        vec!["degenbot_pools::solve::runtime".to_owned()]
    );
    assert_eq!(verdict.unlisted, [] as [std::string::String; 0]);
}

/// The other direction: a bypass with no census row is a finding, so a new deep
/// path cannot ride an existing row's key.
#[test]
fn an_unlisted_door_bypass_is_a_finding() {
    let referenced: BTreeSet<String> = [
        "degenbot_pools::families::solidly".to_owned(),
        "degenbot_pools::resolve::solidly".to_owned(),
    ]
    .into();
    let census: BTreeSet<String> = ["degenbot_pools::families::solidly".to_owned()].into();
    let verdict = door_verdict(&referenced, &census);
    assert_eq!(
        verdict.unlisted,
        vec!["degenbot_pools::resolve::solidly".to_owned()]
    );
    assert_eq!(verdict.stale, [] as [std::string::String; 0]);
}

/// The positive control: an exactly reconciled door reports neither direction,
/// so an empty finding list is a verdict on a real population.
#[test]
fn a_reconciled_door_census_is_clean() {
    let rows: BTreeSet<String> = [
        "degenbot_pools::families::solidly".to_owned(),
        "degenbot_pools::sim::registry".to_owned(),
    ]
    .into();
    let verdict = door_verdict(&rows, &rows);
    assert!(verdict.unlisted.is_empty(), "{:#?}", verdict.unlisted);
    assert!(verdict.stale.is_empty(), "{:#?}", verdict.stale);
}

/// The focused `just` aliases select this target by test name, and libtest
/// reports a filter that selects nothing as a green run of zero tests. A
/// renamed test would therefore leave its alias diagnosing nothing at all, so
/// every filter the justfile passes to this target must reach a test here, and
/// an `--exact` filter must name one exactly.
///
/// live-invariant gate (ADR-087 D2): watches the justfile's filters into this target against the tests it defines; not tripwire precedent.
#[test]
fn the_focused_aliases_filter_live_tests() {
    const TARGET: &str = "--test architecture_gates";
    let justfile = std::fs::read_to_string(repo_root().join("justfile")).expect("read justfile");
    let names = this_targets_test_names();
    let mut checked = 0;
    for invocation in justfile.lines() {
        let Some((_, after_target)) = invocation.split_once(TARGET) else {
            continue;
        };
        assert!(
            after_target.contains(" -- "),
            "a {TARGET} invocation names no test filter: {invocation}"
        );
        let Some((_, selection)) = after_target.split_once(" -- ") else {
            continue;
        };
        let mut words = selection.split_whitespace();
        let filter = words.next().unwrap_or_default();
        assert!(
            !filter.is_empty(),
            "a {TARGET} invocation names an empty test filter: {invocation}"
        );
        let exact = words.any(|word| word == "--exact");
        let matched = names.iter().any(|name| {
            if exact {
                *name == filter
            } else {
                name.contains(filter)
            }
        });
        assert!(
            matched,
            "the justfile filters {TARGET} by {filter:?} ({exact}), which no test \
             in this target matches; the alias would report a green run of zero tests"
        );
        checked += 1;
    }
    assert!(
        checked >= 10,
        "the focused aliases select this target {checked} time(s); the ten `check-*` \
         aliases are the diagnostic surface and must keep naming live tests"
    );
}

/// Every `#[test]` function name this target defines, read from the file's own
/// text so the alias guard reads the same list the test binary runs.
fn this_targets_test_names() -> Vec<&'static str> {
    const SOURCE: &str = include_str!("architecture_gates.rs");
    const ATTRIBUTE: &str = "#[test]";
    let mut names = Vec::new();
    let mut lines = SOURCE.lines();
    while let Some(line) = lines.next() {
        if line.trim() != ATTRIBUTE {
            continue;
        }
        let declaration = lines.next().unwrap_or_default();
        assert!(
            !declaration.is_empty(),
            "{ATTRIBUTE} is the last line of the file; a test function must follow it"
        );
        let parsed = declaration
            .trim()
            .strip_prefix("fn ")
            .and_then(|rest| rest.split_once('('));
        assert!(
            parsed.is_some(),
            "{ATTRIBUTE} is not followed by a test function: {declaration}"
        );
        let Some((name, _)) = parsed else {
            continue;
        };
        names.push(name);
    }
    names
}

/// ADR-084: the `degenbot-pools` root surface is pinned by
/// `pools_root_surface_census.txt` (review-required diff). A module added,
/// removed, or re-homed at the pools root must review the snapshot in the
/// same change; the root `pub` name count is asserted so untracked surface
/// growth fails loudly.
#[test]
fn pools_root_surface_is_pinned() {
    // The count is per NAME, not per statement: a declaration counts once, and
    // a `pub use` counts one per re-exported name, so a name added to an
    // existing `pub use a::b::{X, Y}` block moves the pin exactly as a new
    // `pub fn` does. ONE const: the pin and the total it is compared against
    // both derive from it, so a snapshot bump is one edit.
    const POOLS_ROOT_PUB_ITEMS: usize = 1133;
    let census = std::fs::read_to_string(
        Path::new(env!("CARGO_MANIFEST_DIR")).join("tests/pools_root_surface_census.txt"),
    )
    .expect("read pools_root_surface_census.txt");

    // Pinned modules -> target capability rows.
    let mut pinned = std::collections::BTreeMap::<String, String>::default();
    for line in census.lines() {
        let line = line.trim();
        if line.is_empty() || line.starts_with('#') {
            continue;
        }
        let (module, target) = line
            .split_once(' ')
            .expect("census row format: `<module> <target>`");
        pinned.insert(module.to_owned(), target.to_owned());
    }
    assert_eq!(
        pinned.len(),
        4,
        "the pools root surface moved off 4 capability modules; review the root-surface snapshot"
    );

    // Live root modules.
    let lib = std::fs::read_to_string(
        workspace_root().join("crates/foundation/degenbot-pools/src/lib.rs"),
    )
    .expect("read pools lib.rs");
    let mut live = std::collections::BTreeSet::<String>::default();
    for line in lib.lines() {
        if let Some(module) = line.trim().strip_prefix("pub mod ") {
            live.insert(module.trim_end_matches(';').trim().to_owned());
        }
    }
    assert_eq!(
        live.len(),
        pinned.len(),
        "pools root `pub mod` count changed (live {live:?} vs pinned); review \
         tests/pools_root_surface_census.txt"
    );
    for module in &live {
        assert!(
            pinned.contains_key(module),
            "pools root module {module:?} is not in the root-surface snapshot; review the census"
        );
    }

    let counts = pub_name_counts(&workspace_root().join("crates/foundation/degenbot-pools/src"));
    let item_count: usize = counts.values().sum();
    assert_eq!(
        item_count, POOLS_ROOT_PUB_ITEMS,
        "pools root `pub` name count moved from the pinned snapshot ({POOLS_ROOT_PUB_ITEMS}) \
         to {item_count}; review tests/pools_root_surface_census.txt before growing the \
         surface. Names per top-level module: {counts:#?}"
    );
}

/// Count `pub` names in every `.rs` file under `dir` (the plan's appendix
/// census, at NAME granularity), keyed by the first path segment below `dir`
/// so a red run names the module that moved instead of only the total.
///
/// A declaration (`pub fn`/`struct`/`enum`/`trait`/`mod`/`const`/`type`)
/// counts one. A `pub use` counts one per re-exported name — the door's whole
/// job is naming, so the census has to move when a name joins an existing
/// `pub use a::b::{X, Y}` block, which a per-statement count cannot see. A
/// tree list is counted from its brace group (recursively, so a nested `{…}`
/// group contributes its own names); a single-path `pub use a::b::Single;`
/// and a glob `pub use a::b::*;` count one.
fn pub_name_counts(dir: &Path) -> std::collections::BTreeMap<String, usize> {
    let mut counts = std::collections::BTreeMap::new();
    for_each_rust_source(dir, &mut |path, text| {
        let module = path
            .strip_prefix(dir)
            .ok()
            .and_then(|relative| relative.components().next())
            .map_or_else(String::new, |segment| {
                segment.as_os_str().to_string_lossy().into_owned()
            });
        let mut total = 0;
        let lines: Vec<&str> = text.lines().collect();
        let mut index = 0;
        while index < lines.len() {
            let line = lines[index].trim_start();
            index += 1;
            if !line.starts_with("pub ") {
                continue;
            }
            let rest = &line[4..];
            if rest.starts_with("use ") {
                // A use tree may span lines; read to its terminator so a
                // multi-line block is counted once, from its whole text.
                let mut statement = line.to_owned();
                while !statement.contains(';') && index < lines.len() {
                    statement.push(' ');
                    statement.push_str(lines[index].trim());
                    index += 1;
                }
                total += reexported_name_count(&statement);
            } else if [
                "fn ", "struct ", "enum ", "trait ", "mod ", "const ", "type ",
            ]
            .iter()
            .any(|kw| rest.starts_with(kw))
            {
                total += 1;
            }
        }
        *counts.entry(module).or_insert(0) += total;
    });
    counts
}

/// Re-exported names in one `pub use` statement (`statement` runs from the
/// `pub` keyword to the terminator, possibly across lines).
fn reexported_name_count(statement: &str) -> usize {
    let body = statement
        .split_once(';')
        .map_or(statement, |(head, _)| head)
        .trim();
    let Some((_, tree)) = body.split_once('{') else {
        return 1;
    };
    count_use_list_names(tree.trim_end().trim_end_matches('}'))
}

/// Names in one `pub use` brace list's inner text (the outer braces removed).
fn count_use_list_names(list: &str) -> usize {
    let mut entries: Vec<&str> = Vec::new();
    let mut depth = 0usize;
    let mut start = 0usize;
    for (index, ch) in list.char_indices() {
        match ch {
            '{' => depth += 1,
            '}' => depth = depth.saturating_sub(1),
            ',' if depth == 0 => {
                entries.push(&list[start..index]);
                start = index + ch.len_utf8();
            }
            _ => {}
        }
    }
    entries.push(&list[start..]);
    entries
        .into_iter()
        .map(str::trim)
        .filter(|entry| !entry.is_empty())
        .map(|entry| {
            if entry.contains('{') {
                reexported_name_count(entry)
            } else {
                1
            }
        })
        .sum()
}

/// Every structural `<root>::<bot_core|arb_engine>::<module>::` reference in
/// `text`, as `<root>::<door>::<module>` keys.
///
/// The roots are the crate name and the umbrella's two alias chains
/// (`degenbot::bot::<door>`, `degenbot::<door>`); the `degenbot::` row skips an
/// alias `bot::` tail so the alias form is counted once per spelling.
fn engine_door_paths(text: &str) -> BTreeSet<String> {
    const DOORS: [&str; 2] = ["bot_core", "arb_engine"];
    let mut found = BTreeSet::new();
    for root in ["degenbot_bot::", "degenbot::bot::", "degenbot::"] {
        for (start, _) in text.match_indices(root) {
            let mut cursor = start + root.len();
            if root == "degenbot::" && text[cursor..].starts_with("bot::") {
                cursor += "bot::".len();
            }
            let rest = &text[cursor..];
            let door_len = module_segment_len(rest);
            if door_len == 0 || !rest[door_len..].starts_with("::") {
                continue;
            }
            let door = &rest[..door_len];
            if !DOORS.contains(&door) {
                continue;
            }
            let after = &rest[door_len + 2..];
            let module_len = module_segment_len(after);
            if module_len == 0 || !after[module_len..].starts_with("::") {
                continue;
            }
            found.insert(format!("{root}{door}::{}", &after[..module_len]));
        }
    }
    found
}

/// Every `degenbot_pools::solve::<module>` reference in `text`.
///
/// Two spellings reach the solve tree: the fully-qualified path and a bare
/// import — a file carrying a `use degenbot_pools::solve` line may write
/// `solve::<module>`, and the grouped `use degenbot_pools::solve::{self};`
/// spelling is that same import, so the test is the `use` path PREFIX rather
/// than one semicolon-terminated spelling of it. A named segment must be one of
/// the physical modules beneath the door; anything else is a door item at the
/// root door (`degenbot_pools::solve::solve_path`), which the door itself
/// closes over. The module list is a constant rather than a directory read so
/// the scan stays a pure text function; a module added beneath the door joins
/// it in the change that creates it.
fn solve_door_paths(text: &str) -> BTreeSet<String> {
    const SOLVE_SUBMODULES: [&str; 10] = [
        "basket",
        "concentrated_liquidity",
        "fixtures",
        "gate",
        "mixed",
        "mobius_int",
        "mobius_int_anchor",
        "mobius_shifted_piece",
        "profit_envelope",
        "runtime",
    ];
    let bare_import = text.contains("use degenbot_pools::solve");
    let mut found = BTreeSet::new();
    for (offset, _) in text.match_indices("solve::") {
        // The path segment before `solve::` decides the form: a
        // `degenbot_pools::` prefix is fully qualified, and a start-of-path
        // segment is a bare import only a file that imports the door spells.
        let prefix_start = text[..offset]
            .rfind(|c: char| !c.is_alphanumeric() && c != '_' && c != ':')
            .map_or(0, |index| index + 1);
        let qualified_form = &text[prefix_start..offset] == "degenbot_pools::";
        let bare_form = prefix_start == offset && bare_import;
        if !qualified_form && !bare_form {
            continue;
        }
        let Some(module) = text[offset..]
            .trim_start_matches("solve::")
            .split(|c: char| !c.is_alphanumeric() && c != '_')
            .find(|segment| !segment.is_empty())
        else {
            continue;
        };
        if SOLVE_SUBMODULES.contains(&module) {
            found.insert(format!("degenbot_pools::solve::{module}"));
        }
    }
    found
}

/// The grouped spelling of the bare import is the same door import: a file that
/// writes `use degenbot_pools::solve::{self};` and then names
/// `solve::runtime::…` reaches the solve tree's runtime module, so the scan
/// must report it exactly as it reports the `use degenbot_pools::solve;` form.
#[test]
fn a_grouped_solve_door_import_is_a_bare_import() {
    let source = "use degenbot_pools::solve::{self};\n\
                  fn probe() { solve::runtime::probe(); }\n";
    let expected: BTreeSet<String> = ["degenbot_pools::solve::runtime".to_owned()].into();
    assert_eq!(solve_door_paths(source), expected);
}

/// The control: a `solve::runtime` path in a file that never imports the door
/// belongs to whatever local module `solve` names there, so the scan reports
/// nothing. Without this the grouped-import probe could pass on a scan that
/// flags every bare `solve::` path.
#[test]
fn a_solve_path_without_the_door_import_is_not_a_reference() {
    let source = "fn probe() { solve::runtime::probe(); }\n";
    assert!(
        solve_door_paths(source).is_empty(),
        "a bare `solve::` path outside a door-importing file is not a solve-tree reference"
    );
}

/// Every structural `degenbot_pools::<capability>::<module>::` reference in
/// `text`, as `degenbot_pools::<capability>::<module>` keys.
///
/// Two lowercase module segments after the crate root are the signature of a
/// path into an implementation module: a door item is a single segment
/// (`degenbot_pools::TickInfo`) or the capability module itself
/// (`degenbot_pools::state`), neither of which a two-segment-plus-`::` form
/// describes.
///
/// The segment alphabet includes digits: a scan that stops at `[a-z_]` cannot
/// see `state::v3_state`, `state::v4_state`, or `state::v2_state` — the
/// crate's most-named implementation modules — and would report a tree that
/// looks cleaner than it is.
fn pools_deep_paths(text: &str) -> BTreeSet<String> {
    const CRATE_ROOT: &str = "degenbot_pools::";
    let mut found = BTreeSet::new();
    for (start, _) in text.match_indices(CRATE_ROOT) {
        let mut cursor = start + CRATE_ROOT.len();
        let mut segments: Vec<&str> = Vec::new();
        for _ in 0..2 {
            let rest = &text[cursor..];
            let len = module_segment_len(rest);
            if len == 0 || !rest[len..].starts_with("::") {
                break;
            }
            segments.push(&rest[..len]);
            cursor += len + 2;
        }
        if segments.len() == 2 {
            found.insert(format!("degenbot_pools::{}::{}", segments[0], segments[1]));
        }
    }
    found
}

/// Length of the leading Rust module segment in `text`: a lowercase or `_`
/// first byte, then lowercase, digits, or `_`. Returns 0 when `text` does not
/// start with a module segment.
fn module_segment_len(text: &str) -> usize {
    let mut len = 0;
    for byte in text.bytes() {
        let readable = if len == 0 {
            byte.is_ascii_lowercase() || byte == b'_'
        } else {
            byte.is_ascii_lowercase() || byte.is_ascii_digit() || byte == b'_'
        };
        if !readable {
            break;
        }
        len += 1;
    }
    len
}

/// The `key = value` string in a section body, comments stripped.
fn section_value<'a>(body: &'a [String], key: &str) -> Option<&'a str> {
    let prefix = format!("{key} =");
    body.iter().find_map(|line| {
        let trimmed = line.trim();
        trimmed
            .strip_prefix(prefix.as_str())
            .map(|value| value.split('#').next().unwrap_or_default().trim())
    })
}

/// The `[profile.*]` bodies the ADR-088 gates reconcile.
struct ProfileSections {
    /// `[profile.release]`
    release: Vec<String>,
    /// `[profile.release-tests]`
    release_tests: Vec<String>,
    /// Every `[profile.release.package.<name>]`, name unquoted.
    packages: Vec<(String, Vec<String>)>,
}

fn profile_sections() -> ProfileSections {
    let manifest = std::fs::read_to_string(manifest_flag()).expect("read workspace Cargo.toml");
    let mut sections = ProfileSections {
        release: Vec::new(),
        release_tests: Vec::new(),
        packages: Vec::new(),
    };
    let mut current: Option<(String, Vec<String>)> = None;
    for line in manifest.lines() {
        let trimmed = line.trim();
        if trimmed.starts_with('[') && trimmed.ends_with(']') {
            if let Some((header, body)) = current.take() {
                record_section(&mut sections, &header, body);
            }
            current = Some((trimmed[1..trimmed.len() - 1].to_owned(), Vec::new()));
        } else if let Some((_, body)) = current.as_mut() {
            body.push(line.to_owned());
        }
    }
    if let Some((header, body)) = current.take() {
        record_section(&mut sections, &header, body);
    }
    sections
}

fn record_section(sections: &mut ProfileSections, header: &str, body: Vec<String>) {
    match header {
        "profile.release" => sections.release = body,
        "profile.release-tests" => sections.release_tests = body,
        other => {
            if let Some(name) = other.strip_prefix("profile.release.package.") {
                sections
                    .packages
                    .push((name.trim_matches('"').to_owned(), body));
            }
        }
    }
}

/// ADR-088: the release-profile shape — member default 16, one binding pin.
///
/// Asserts the manifest shape, not a member enumeration: `[profile.release]`
/// carries `lto = "thin"`, `strip = true`, `codegen-units = 16`, keeps
/// `panic` on unwind and `debug-assertions`/`overflow-checks` off, and the
/// explicit `[profile.release.package.*]` set is `{degenbot_rs}` at
/// `codegen-units = 1`. New members and crate splits inherit the root
/// default without touching this gate; a second shipped artifact joins the
/// override set deliberately, under review.
#[test]
fn profile_release_policy_is_respected() {
    let sections = profile_sections();
    let release = &sections.release;

    assert!(
        !release.is_empty(),
        "rust/Cargo.toml has no [profile.release] section"
    );

    for key in ["lto", "strip", "codegen-units"] {
        assert!(
            section_value(release, key).is_some(),
            "[profile.release] is missing `{key}` — the ADR-088 shape pins it"
        );
    }
    assert_eq!(
        section_value(release, "lto"),
        Some("\"thin\""),
        "[profile.release] lto must stay \"thin\" (per-package lto does not exist; ADR-088)"
    );
    assert_eq!(
        section_value(release, "strip"),
        Some("true"),
        "[profile.release] strip must stay true (ADR-088)"
    );
    assert_eq!(
        section_value(release, "codegen-units"),
        Some("16"),
        "[profile.release] codegen-units must be 16 — every member lib inherits it; \
         strict codegen belongs to the shipped-artifact pin (ADR-088)"
    );
    assert!(
        matches!(section_value(release, "panic"), None | Some("\"unwind\"")),
        "[profile.release] panic must stay unwind (or be omitted): the PyO3 binding \
         relies on unwinding to turn Rust panics into Python exceptions (ADR-088)"
    );
    for key in ["debug-assertions", "overflow-checks"] {
        assert!(
            matches!(section_value(release, key), None | Some("false")),
            "[profile.release] {key} must stay false (or be omitted): the shipped profile \
             must not silently enable it (ADR-088)"
        );
    }

    let unexpected: Vec<&String> = sections
        .packages
        .iter()
        .map(|(name, _)| name)
        .filter(|name| name.as_str() != "degenbot_rs")
        .collect();
    assert!(
        unexpected.is_empty(),
        "unexpected [profile.release.package.*] overrides {unexpected:?} — the only \
         per-package pin is the shipped cdylib degenbot_rs (ADR-088)"
    );
    for (name, body) in &sections.packages {
        assert_eq!(
            section_value(body, "codegen-units"),
            Some("1"),
            "[profile.release.package.{name}] must pin codegen-units = 1 (ADR-088)"
        );
    }
}

/// ADR-088: the test-only profile the shipped-profile leg runs under.
///
/// `[profile.release-tests]` inherits `release` and overrides exactly the two
/// packaging keys, `lto` and `strip`. Both halves are pinned here: a semantic
/// key appearing in this section would make the leg a different program than the
/// one it guards, and either packaging key coming back would re-acquire the
/// multi-minute link the profile exists to drop.
#[test]
fn profile_release_tests_policy_is_respected() {
    let body = profile_sections().release_tests;

    assert!(
        !body.is_empty(),
        "rust/Cargo.toml has no [profile.release-tests] section — the shipped-profile \
         test leg runs under it (ADR-088)"
    );
    assert_eq!(
        section_value(&body, "inherits"),
        Some("\"release\""),
        "[profile.release-tests] must inherit release: it is a test run of the shipped \
         semantics, not a fourth profile (ADR-088)"
    );
    for (key, want) in [("lto", "false"), ("strip", "false")] {
        assert_eq!(
            section_value(&body, key),
            Some(want),
            "[profile.release-tests] {key} must stay {want}: the profile buys link time \
             back from the packaging shape, nothing else (ADR-088)"
        );
    }
    for key in [
        "opt-level",
        "debug-assertions",
        "overflow-checks",
        "panic",
        "codegen-units",
        "debug",
        "incremental",
    ] {
        assert!(
            section_value(&body, key).is_none(),
            "[profile.release-tests] must not override `{key}`: a test leg that changes \
             code semantics is not the shipped profile (ADR-088)"
        );
    }
}
