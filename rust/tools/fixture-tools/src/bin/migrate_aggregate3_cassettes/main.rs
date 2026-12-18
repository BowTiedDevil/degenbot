//! Migrate committed cassettes recorded through the pre-canonical `aggregate3`
//! envelope (`0x134dd343`) to the canonical one (`0x82ad56cb`).
//!
//! The recordings under `tests/fixtures/cassettes` were taken while this crate's
//! encoder emitted a signature no Multicall3 deployment answers, so each batch
//! entry holds either the node's refusal plus the per-sub-call answers the
//! fallback recorded, or a synthesized batch answer from a fixture generator.
//! [`degenbot_rpc::cassette_migration`] rewrites both honestly; this binary is
//! the corpus driver around it.
//!
//! Run from the repository root:
//!
//! ```text
//! cargo run --locked --manifest-path rust/Cargo.toml -p degenbot-fixture-tools \
//!     --bin migrate_aggregate3_cassettes -- [--check] [--root <dir>]
//! ```
//!
//! `--check` writes nothing and exits non-zero while any MIGRATABLE legacy entry
//! remains (the CI-able half). A migration run rewrites each cassette through the
//! canonical writer, re-verifies the written artifact against the drift gate, and
//! proves the second pass is a no-op.
//!
//! ## Refusals
//!
//! A legacy entry whose recorded answer is a refusal and whose sub-call answers
//! are only partly recorded cannot be canonicalized from evidence. Those
//! cassettes are listed in `DOCUMENTED_REFUSALS` with the reason; an undocumented
//! refusal exits 2 so it cannot pass as success. Such an entry leaves the corpus
//! only through `record_refused_aggregate3`, which answers the canonical request
//! against a node pinned at the envelope's own block — a wire capture, not a
//! derivation.
//!
//! ## Retirement (ADR-087)
//!
//! Once no committed cassette carries a legacy envelope, this binary has no work
//! and retires. Its tripwire does NOT retire with it: the in-crate corpus test
//! `cassette_migration::tests::no_committed_cassette_carries_a_legacy_aggregate3_envelope`
//! keeps `migrate_legacy_aggregate3` alive and fails loudly if an envelope is
//! ever recorded again, which is the class this migration exists for.

// A corpus driver: its report IS stdout (file, old digest, new digest per entry).
#![expect(clippy::print_stdout, clippy::print_stderr)]

use std::path::{Path, PathBuf};
use std::process::ExitCode;

use degenbot_rpc::cassette::{read_artifact, verify_cassette_bytes, write_artifact, Cassette};
use degenbot_rpc::cassette_migration::{migrate_legacy_aggregate3, Aggregate3MigrationError};

/// Cassettes whose legacy envelopes cannot be canonicalized from recorded
/// evidence, with the reason stated in the sign-off and the corpus note.
///
/// Empty since the last refusal-shaped cassette was re-recorded from the
/// archive node by `record_refused_aggregate3`. It stays as the seam a future
/// refusal must pass through: a refusal that is not listed here exits 2.
const DOCUMENTED_REFUSALS: [&str; 0] = [];

fn main() -> ExitCode {
    match run() {
        Ok(code) => code,
        Err(message) => {
            eprintln!("migrate_aggregate3_cassettes: {message}");
            ExitCode::FAILURE
        }
    }
}

#[expect(
    clippy::too_many_lines,
    reason = "the migration CLI keeps its argument parse and walk in one entry function"
)]
fn run() -> Result<ExitCode, String> {
    let mut check = false;
    let mut root = PathBuf::from("tests/fixtures/cassettes");
    let mut argv = std::env::args().skip(1);
    while let Some(arg) = argv.next() {
        match arg.as_str() {
            "--check" => check = true,
            "--root" => {
                root = PathBuf::from(
                    argv.next()
                        .ok_or_else(|| "--root needs a directory".to_string())?,
                );
            }
            other => return Err(format!("unknown argument {other}")),
        }
    }
    if !root.is_dir() {
        return Err(format!(
            "cassette root {} is not a directory",
            root.display()
        ));
    }

    let mut files = Vec::new();
    collect(&root, &mut files)?;
    files.sort();

    let mut rewritten = 0usize;
    let mut refused = 0usize;
    let mut undocumented = 0usize;
    for path in files {
        let name = path
            .file_name()
            .map_or_default(|name| name.to_string_lossy().into_owned());
        let bytes = read_artifact(&path)
            .map_err(|error| format!("{}: unreadable: {error}", path.display()))?;
        verify_cassette_bytes(&bytes).map_err(|error| {
            format!(
                "{}: fails the drift gate BEFORE migration ({error})",
                path.display()
            )
        })?;
        let mut cassette = Cassette::from_json_bytes(&bytes)
            .map_err(|error| format!("{}: not a v1 cassette: {error}", path.display()))?;

        match migrate_legacy_aggregate3(&mut cassette) {
            Ok(report) if report.is_empty() => {}
            Ok(report) => {
                rewritten += 1;
                for entry in &report.entries {
                    println!("{}: {} -> {}", path.display(), entry.old_key, entry.new_key);
                    println!(
                        "{}:   digest {} -> {} ({} sub-calls)",
                        path.display(),
                        entry.old_digest,
                        entry.new_digest,
                        entry.sub_calls
                    );
                }
                if !check {
                    let canonical = cassette.canonical_bytes().map_err(|error| {
                        format!("{}: re-serialization: {error}", path.display())
                    })?;
                    write_artifact(&path, &canonical)
                        .map_err(|error| format!("{}: write: {error}", path.display()))?;
                    let written = read_artifact(&path)
                        .map_err(|error| format!("{}: re-read: {error}", path.display()))?;
                    verify_cassette_bytes(&written).map_err(|error| {
                        format!(
                            "{}: fails the drift gate AFTER migration ({error})",
                            path.display()
                        )
                    })?;
                    let mut again = Cassette::from_json_bytes(&written)
                        .map_err(|error| format!("{}: re-parse: {error}", path.display()))?;
                    let second = migrate_legacy_aggregate3(&mut again)
                        .map_err(|error| format!("{}: second pass: {error}", path.display()))?;
                    if !second.is_empty() {
                        return Err(format!("{}: second pass was not a no-op", path.display()));
                    }
                    println!("{}: rewritten, re-verified, idempotent", path.display());
                }
            }
            Err(error @ Aggregate3MigrationError::MissingSubCallAnswer { .. }) => {
                refused += 1;
                println!("{}: REFUSED: {error}", path.display());
                if !DOCUMENTED_REFUSALS.contains(&name.as_str()) {
                    undocumented += 1;
                }
            }
            Err(error) => return Err(format!("{}: {error}", path.display())),
        }
    }

    if !check {
        println!(
            "migrated {rewritten} cassettes; {refused} documented refusal(s), {undocumented} undocumented"
        );
    }
    if undocumented > 0 {
        return Ok(ExitCode::from(2));
    }
    if check && rewritten > 0 {
        return Ok(ExitCode::FAILURE);
    }
    Ok(ExitCode::SUCCESS)
}

fn collect(dir: &Path, files: &mut Vec<PathBuf>) -> Result<(), String> {
    let entries = std::fs::read_dir(dir).map_err(|error| format!("{}: {error}", dir.display()))?;
    for entry in entries {
        let path = entry
            .map_err(|error| format!("{}: {error}", dir.display()))?
            .path();
        if path.is_dir() {
            collect(&path, files)?;
        } else if path.extension().is_some_and(|ext| ext == "zst") {
            files.push(path);
        }
    }
    Ok(())
}
