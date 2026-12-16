//! Documentation-reference contract for the coordinator-only pool surface.
//!
//! Retired pool-forward modules, retired-EVM placeholders, and nonexistent
//! recipes or binary targets must not remain cited as current executable
//! evidence in live documentation or consumer-facing guidance.

use std::collections::BTreeSet;
use std::ffi::OsStr;
use std::fs;
use std::path::{Path, PathBuf};

const RETIRED_PATHS: &[&str] = &[
    "cassette_replay_run.rs",
    "chunk_atomicity_contract.rs",
    "common/forward.rs",
    "evm_oracle_capture_replay.rs",
    "forward_backfill_driver.rs",
    "inherited_map_pass.rs",
    "no_duplicate_writer_contract.rs",
    "pool_follow.rs",
    "pool_sync.rs",
    "provider_lifecycle_contract.rs",
    "sql_golden_replay.rs",
    "verification_gate_probes.rs",
    "generate_evm_oracle_captures",
    "test_ffi_pool_update_cancel.py",
    "src/backfill.rs",
];

const RETIRED_PLACEHOLDERS: &[&str] = &[
    "the retired forward follower",
    "the pool coordinator request",
    "the cold-start refusal",
    "the coordinator run",
    "the retired EVM oracle generator",
    "the retired EVM oracle gate",
    "check-evm-captures",
    "write-evm-captures",
    "two offline capture generators",
    "four SQL-ledger programs",
    "four SQL-ledger binaries",
    "ten programs",
    "FOUR replay",
    "today's eight programs",
    "eight binaries",
    "both generators print through the same function",
    "the two gates cannot drift apart",
    "two generators above",
    "the two capture recipes",
    "pool / Aave / `--verify` / `aave-run`",
    "pool-updater chunk-loop + liquidity-map verify pyfunctions",
    "liquidity-map verify pyfunctions",
    "cooperative cancel never reaches this map",
    "run RETURNS its report with",
    "db_advance_pool_cursor",
    "db_apply_v2_pool_chunk",
    "db_apply_v3_pool_chunk",
    "db_apply_v4_pool_chunk",
    "pool_updater_configs",
    "PoolChunkWriter",
    "V2PoolRowInput",
    "V3PoolRowInput",
    "V4PoolRowInput",
];

const OBSOLETE_MARKER_CLAIMS: &[&str] = &[
    "Every chunk commits the marker",
    "every exchange marker and origin",
];

const RECIPE_VALIDATION_FILES: &[&str] = &[
    "docs/architecture/chunk-atomicity.md",
    "docs/updater-durability-acceptance.md",
    "docs/cli/pool.md",
    "docs/capabilities.md",
    "docs/rust-cli.md",
    "docs/adr/ADR-070-updaters-are-the-sole-db-writers.md",
    "rust/crates/facade/degenbot/src/lib.rs",
    "rust/crates/facade/degenbot/Cargo.toml",
    "rust/crates/shells/degenbot-cli-core/src/pool.rs",
    "rust/tools/fixture-tools/src/lib.rs",
    "rust/tools/fixture-tools/Cargo.toml",
];

fn repo_root() -> Option<PathBuf> {
    Path::new(env!("CARGO_MANIFEST_DIR"))
        .ancestors()
        .nth(4)
        .map(Path::to_path_buf)
}

fn markdown_files(dir: &Path, out: &mut Vec<PathBuf>) {
    if let Ok(entries) = fs::read_dir(dir) {
        for path in entries.flatten().map(|entry| entry.path()) {
            if path.is_dir() {
                markdown_files(&path, out);
            } else if path.extension().is_some_and(|ext| ext == "md") {
                out.push(path);
            }
        }
    }
}

fn rust_files(dir: &Path, out: &mut Vec<PathBuf>) {
    if let Ok(entries) = fs::read_dir(dir) {
        for path in entries.flatten().map(|entry| entry.path()) {
            if path.is_dir() {
                rust_files(&path, out);
            } else if path.extension().is_some_and(|ext| ext == "rs") {
                out.push(path);
            }
        }
    }
}

fn scanned_files(root: &Path) -> Vec<PathBuf> {
    let mut files = Vec::new();
    markdown_files(&root.join("docs"), &mut files);
    rust_files(&root.join("rust/tools/fixture-tools/src"), &mut files);
    for relative in [
        "rust/crates/facade/degenbot/src/lib.rs",
        "rust/crates/facade/degenbot/Cargo.toml",
        "rust/crates/shells/degenbot-cli-core/src/pool.rs",
        "rust/crates/shells/degenbot-python/src/pool/mod.rs",
        "rust/crates/shells/degenbot-python/src/db/mod.rs",
        "src/degenbot/db/__init__.py",
        "src/degenbot/updater/__init__.py",
        "src/degenbot/_ffi/pool.pyi",
        "src/degenbot/_ffi/db.pyi",
        "rust/tools/fixture-tools/Cargo.toml",
    ] {
        files.push(root.join(relative));
    }
    files
}

fn code_segments(text: &str) -> Vec<&str> {
    let mut segments = Vec::new();
    let mut in_fence = false;
    for line in text.lines() {
        let trimmed = line.trim_start();
        if trimmed.starts_with("```") || trimmed.starts_with("~~~") {
            in_fence = !in_fence;
            continue;
        }
        if in_fence {
            segments.push(line);
            continue;
        }
        let mut rest = line;
        while let Some(start) = rest.find('`') {
            let after = &rest[start + 1..];
            let Some(end) = after.find('`') else {
                break;
            };
            segments.push(&after[..end]);
            rest = &after[end + 1..];
        }
    }
    segments
}

fn documented_recipes(segment: &str) -> Vec<String> {
    let mut tokens = Vec::new();
    let mut rest = segment;
    while let Some(index) = rest.find("just ") {
        let after = rest[index + 5..].trim_start();
        let token: String = after
            .chars()
            .take_while(|c| c.is_ascii_alphanumeric() || *c == '_' || *c == '-')
            .collect();
        if !token.is_empty() && !token.starts_with('-') {
            tokens.push(token);
        }
        rest = if after.is_empty() { "" } else { &after[1..] };
    }
    tokens
}

fn just_recipes(justfile: &str) -> BTreeSet<String> {
    let mut recipes = BTreeSet::new();
    for line in justfile.lines() {
        if line.is_empty() || line.starts_with(char::is_whitespace) || line.starts_with('#') {
            continue;
        }
        let Some((lhs, _)) = line.split_once(':') else {
            continue;
        };
        if [
            "set ", "alias ", "import ", "mod ", "export ", "[", "-", "%",
        ]
        .iter()
        .any(|prefix| lhs.starts_with(prefix))
        {
            continue;
        }
        if lhs.contains('$') || lhs.contains('(') {
            continue;
        }
        if let Some(name) = lhs.split_whitespace().next() {
            recipes.insert(name.to_string());
        }
    }
    recipes
}

fn collect_cargo_bins(dir: &Path, bins: &mut BTreeSet<String>) {
    if !dir.is_dir() {
        return;
    }
    if dir
        .file_name()
        .is_some_and(|name| name == OsStr::new("target") || name == OsStr::new(".git"))
    {
        return;
    }
    let manifest = dir.join("Cargo.toml");
    if let Ok(text) = fs::read_to_string(&manifest) {
        let mut in_bin = false;
        for line in text.lines() {
            let trimmed = line.trim();
            if trimmed.starts_with('[') {
                in_bin = trimmed == "[[bin]]";
                continue;
            }
            if !in_bin {
                continue;
            }
            let Some(rest) = trimmed.strip_prefix("name") else {
                continue;
            };
            let Some(rest) = rest.trim_start().strip_prefix('=') else {
                continue;
            };
            if let Some(name) = rest
                .trim()
                .strip_prefix('"')
                .and_then(|r| r.split('"').next())
            {
                bins.insert(name.to_string());
            }
        }
        let bin_dir = dir.join("src/bin");
        if let Ok(entries) = fs::read_dir(&bin_dir) {
            for path in entries.flatten().map(|entry| entry.path()) {
                if path.is_dir() && path.join("main.rs").is_file() {
                    if let Some(name) = path.file_name().and_then(OsStr::to_str) {
                        bins.insert(name.to_string());
                    }
                } else if path.extension().is_some_and(|ext| ext == "rs") {
                    if let Some(name) = path.file_stem().and_then(OsStr::to_str) {
                        bins.insert(name.to_string());
                    }
                }
            }
        }
    }
    if let Ok(entries) = fs::read_dir(dir) {
        for path in entries.flatten().map(|entry| entry.path()) {
            if path.is_dir() {
                collect_cargo_bins(&path, bins);
            }
        }
    }
}

fn justfile_bin_references(justfile: &str) -> Vec<String> {
    let mut names = Vec::new();
    let mut rest = justfile;
    while let Some(index) = rest.find("--bin") {
        let after = &rest[index + 5..];
        if !after.starts_with(['=', ' ', '\t', '\n']) {
            rest = after;
            continue;
        }
        let after = after.trim_start_matches(['=', ' ', '\t', '\n']);
        let name: String = after
            .chars()
            .take_while(|c| c.is_ascii_alphanumeric() || *c == '_' || *c == '-')
            .collect();
        if !name.is_empty() {
            names.push(name);
        }
        rest = if after.is_empty() { "" } else { &after[1..] };
    }
    names
}

fn expect_root() -> PathBuf {
    let root = repo_root();
    assert!(
        root.is_some(),
        "the pool-updater crate lives four levels below the repository root"
    );
    root.unwrap_or_default()
}

#[test]
fn docs_and_consumer_guidance_cite_no_retired_pool_forward_evidence() {
    let root = expect_root();
    let files = scanned_files(&root);
    assert!(
        !files.is_empty(),
        "the documentation scan must inspect real files"
    );
    let mut unreadable = Vec::new();
    for file in files {
        let Ok(text) = fs::read_to_string(&file) else {
            unreadable.push(file.display().to_string());
            continue;
        };
        for retired in RETIRED_PATHS {
            assert!(
                !text.contains(retired),
                "{} still cites retired path {retired}",
                file.display()
            );
        }
        for placeholder in RETIRED_PLACEHOLDERS.iter().chain(OBSOLETE_MARKER_CLAIMS) {
            assert!(
                !text.contains(placeholder),
                "{} still carries retired text {placeholder:?}",
                file.display()
            );
        }
    }
    assert!(
        unreadable.is_empty(),
        "unreadable documentation: {unreadable:?}"
    );
}

#[test]
fn documented_just_recipes_and_bin_targets_exist() {
    let root = expect_root();
    let justfile = fs::read_to_string(root.join("justfile")).unwrap_or_default();
    assert!(!justfile.is_empty(), "justfile must be readable");
    let recipes = just_recipes(&justfile);
    for required in [
        "test",
        "lint-rust-check",
        "check-aave-captures",
        "fmt-check",
    ] {
        assert!(
            recipes.contains(required),
            "justfile recipe parser missed {required}"
        );
    }

    let mut read_failures = Vec::new();
    for relative in RECIPE_VALIDATION_FILES {
        let path = root.join(relative);
        let Ok(text) = fs::read_to_string(&path) else {
            read_failures.push(relative.to_string());
            continue;
        };
        for segment in code_segments(&text) {
            for recipe in documented_recipes(segment) {
                assert!(
                    recipes.contains(&recipe),
                    "{relative} documents nonexistent recipe `just {recipe}`"
                );
            }
        }
    }
    assert!(
        read_failures.is_empty(),
        "unable to read recipe-guidance files: {read_failures:?}"
    );

    let mut bins = BTreeSet::new();
    collect_cargo_bins(&root.join("rust"), &mut bins);
    for required in [
        "generate_aave_adversarial_captures",
        "record_updater_cassette",
        "encode_three_hop",
    ] {
        assert!(
            bins.contains(required),
            "Cargo target discovery missed {required}"
        );
    }
    assert!(
        !bins.contains("generate_evm_oracle_captures"),
        "the retired EVM oracle generator must not remain a Cargo target"
    );
    for target in justfile_bin_references(&justfile) {
        assert!(
            bins.contains(&target),
            "justfile references nonexistent --bin target {target}"
        );
    }
}

#[test]
fn pool_docs_state_per_pool_progress_truth_not_legacy_marker_commit() {
    let root = expect_root();
    let mut read_failures = Vec::new();
    for relative in ["docs/cli/pool.md", "docs/architecture/chunk-atomicity.md"] {
        let path = root.join(relative);
        let Ok(text) = fs::read_to_string(&path) else {
            read_failures.push(relative.to_string());
            continue;
        };
        for obsolete in OBSOLETE_MARKER_CLAIMS {
            assert!(
                !text.contains(obsolete),
                "{relative} still asserts obsolete universal marker commit: {obsolete:?}"
            );
        }
        for current in ["pool_sync_cursors", "exchange_discovery_state"] {
            assert!(
                text.contains(current),
                "{relative} must name the current progress/discovery relation {current}"
            );
        }
    }
    assert!(
        read_failures.is_empty(),
        "missing pool docs: {read_failures:?}"
    );
}

fn signature_block<'a>(text: &'a str, name: &str) -> Option<&'a str> {
    let start = text.find(name)?;
    let rest = &text[start..];
    let end = rest.find("-> Result<").unwrap_or(rest.len());
    Some(&rest[..end])
}

fn assert_contains_all(haystack: &str, tokens: &[&str], context: &str) {
    for token in tokens {
        assert!(haystack.contains(token), "{context} must name {token:?}");
    }
}

fn assert_absent_all(haystack: &str, tokens: &[&str], context: &str) {
    for token in tokens {
        assert!(
            !haystack.contains(token),
            "{context} must not contain {token:?}"
        );
    }
}

fn facade_guidance(lib: &str) -> Option<&str> {
    let marker = "/// The standalone-Rust pool updater.";
    let start = lib.find(marker)?;
    let rest = &lib[start..];
    let end = rest.find("pub use degenbot_pool_updater as pool_updater;")?;
    Some(&rest[..end])
}

fn assert_sync_signature(source: &str) {
    let sync_sig = signature_block(source, "pub fn run_exchange_sync");
    assert!(sync_sig.is_some(), "run_exchange_sync signature must exist");
    let Some(sync_sig) = sync_sig else {
        return;
    };
    assert_contains_all(
        sync_sig,
        &[
            "PoolUpdaterDb",
            "AlloyProvider",
            "ExchangeSpec",
            "ceiling",
            "cancel",
            "V4SnapshotReadPlan",
        ],
        "run_exchange_sync signature",
    );
    assert_absent_all(
        sync_sig,
        &["RunContext", "PoolSyncCoordinator"],
        "run_exchange_sync",
    );
}

fn assert_forever_signature(source: &str) {
    let forever_sig = signature_block(source, "pub fn run_exchange_forever");
    assert!(
        forever_sig.is_some(),
        "run_exchange_forever signature must exist"
    );
    let Some(forever_sig) = forever_sig else {
        return;
    };
    assert_contains_all(
        forever_sig,
        &[
            "PoolUpdaterDb",
            "AlloyProvider",
            "ExchangeSpec",
            "cancel",
            "V4SnapshotReadPlan",
            "poll_interval",
            "Duration",
        ],
        "run_exchange_forever signature",
    );
    assert_absent_all(forever_sig, &["ceiling"], "run_exchange_forever signature");
    assert_absent_all(
        forever_sig,
        &["RunContext", "PoolSyncCoordinator"],
        "run_exchange_forever",
    );
}

fn assert_drive_assembled_signature(source: &str) {
    let drive_sig = signature_block(source, "pub fn drive_assembled");
    assert!(drive_sig.is_some(), "drive_assembled signature must exist");
    let Some(drive_sig) = drive_sig else {
        return;
    };
    assert_contains_all(
        drive_sig,
        &["PoolSyncCoordinator", "RunContext"],
        "drive_assembled signature",
    );
}

#[test]
fn facade_pool_updater_guidance_matches_public_call_shape() {
    let root = expect_root();
    let lib = fs::read_to_string(root.join("rust/crates/facade/degenbot/src/lib.rs"));
    assert!(lib.is_ok(), "facade lib.rs must be readable");
    let Ok(lib) = lib else {
        return;
    };
    let guidance = facade_guidance(&lib);
    assert!(
        guidance.is_some(),
        "facade pool_updater guidance block must exist in lib.rs"
    );
    let Some(guidance) = guidance else {
        return;
    };
    let lower_marker = "A consumer that explicitly assembles";
    let split = guidance.find(lower_marker).unwrap_or(guidance.len());
    let (high_level, lower_level) = guidance.split_at(split);
    assert_contains_all(
        high_level,
        &[
            "run_exchange_sync",
            "run_exchange_forever",
            "PoolUpdaterDb",
            "AlloyProvider",
            "ExchangeSpec",
            "ceiling",
            "cancel",
            "V4SnapshotReadPlan",
            "poll interval",
            "construct",
            "internally",
        ],
        "high-level facade guidance",
    );
    assert_absent_all(
        high_level,
        &["RunContext", "PoolSyncCoordinator", "with a", "against a"],
        "high-level facade guidance",
    );
    assert_contains_all(
        lower_level,
        &["drive_assembled", "PoolSyncCoordinator", "RunContext"],
        "lower-level facade guidance",
    );

    let source = fs::read_to_string(
        root.join("rust/crates/foundation/degenbot-pool-updater/src/coordinator_run.rs"),
    );
    assert!(source.is_ok(), "coordinator_run.rs must be readable");
    let Ok(source) = source else {
        return;
    };
    assert_sync_signature(&source);
    assert_forever_signature(&source);
    assert_drive_assembled_signature(&source);
}

#[test]
fn pyo3_pool_module_docs_describe_coordinator_and_verify_surface() {
    let root = expect_root();
    let source =
        fs::read_to_string(root.join("rust/crates/shells/degenbot-python/src/pool/mod.rs"));
    let stub = fs::read_to_string(root.join("src/degenbot/_ffi/pool.pyi"));
    assert!(source.is_ok(), "PyO3 pool module source must be readable");
    assert!(stub.is_ok(), "pool.pyi stub must be readable");
    let (Ok(source), Ok(stub)) = (source, stub) else {
        return;
    };
    for (label, text) in [("source", source.as_str()), ("stub", stub.as_str())] {
        for required in [
            "run_pool_update",
            "verify_liquidity_map",
            "one-shot",
            "continuous-follow",
        ] {
            assert!(
                text.contains(required),
                "{label} pool module docs must state {required:?}"
            );
        }
        for retired in [
            "liquidity-map verify pyfunctions",
            "No Python pool-run entry remains",
            "status: \"cancelled\"",
            "run RETURNS its report",
        ] {
            assert!(
                !text.contains(retired),
                "{label} pool module docs still advertise retired text {retired:?}"
            );
        }
    }
    assert_eq!(
        source.matches("#[pymodule_export]").count(),
        2,
        "the pool submodule must export run_pool_update and verify_liquidity_map"
    );
    assert!(source.contains("use super::run_pool_update;"));
    assert!(source.contains("use super::verify_liquidity_map;"));
    assert!(
        stub.contains("__all__ = [\"run_pool_update\", \"verify_liquidity_map\"]")
            || stub.contains("__all__ = [\"verify_liquidity_map\", \"run_pool_update\"]"),
        "the generated stub must export both pool functions"
    );
}
