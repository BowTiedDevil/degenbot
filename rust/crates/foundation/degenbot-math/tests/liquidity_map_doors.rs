//! The liquidity map's structural gate: one map, one apply path, one set of
//! writers.
//!
//! The gate is a source scan over the live workspace reconciled BOTH ways
//! against a committed census: a live hit the census does not name fails (a
//! second map type, apply path, or map writer appeared), and a census row with
//! no live hit fails (a retirement landed and the census must shrink). The
//! census is therefore the record of doors still to be retired, and it can only
//! shrink.
//!
//! Every shape is scanned by name, so a new door cannot hide: a map type is a
//! `pub struct LiquidityMap {` definition, an apply path is a tick-range
//! mutation kernel definition or call, and a map write is a direct assignment to
//! a tick row's liquidity fields.

#![expect(clippy::expect_used)]

use std::path::{Path, PathBuf};

/// Files declaring a liquidity-map type, relative to `rust/`.
///
/// The module's map is the only mutating one; the two others are read-side
/// projections (a persistence snapshot and the on-chain verifier's sample).
const CENSUS_MAP_TYPES: &[&str] = &[
    "crates/foundation/degenbot-db/src/snapshot.rs",
    "crates/foundation/degenbot-math/src/concentrated_liquidity/liquidity_map.rs",
    "crates/foundation/degenbot-rpc/src/liquidity_verifier.rs",
];

/// Files defining a tick-range mutation kernel.
///
/// `degenbot-math` owns the one arithmetic kernel; the module's apply door is
/// its only caller, for both feeders.
const CENSUS_KERNELS: &[&str] =
    &["crates/foundation/degenbot-math/src/concentrated_liquidity/liquidity_mapping.rs"];

/// Files calling a tick-range mutation kernel.
const CENSUS_KERNEL_CALLS: &[&str] =
    &["crates/foundation/degenbot-math/src/concentrated_liquidity/liquidity_map.rs"];

/// Files writing a tick row's liquidity fields directly.
const CENSUS_TICK_WRITES: &[&str] = &[];

fn workspace_root() -> PathBuf {
    Path::new(env!("CARGO_MANIFEST_DIR"))
        .ancestors()
        .nth(3)
        .expect("the crate directory has a rust/ ancestor")
        .to_path_buf()
}

fn is_test_only(path: &str) -> bool {
    path.contains("/tests/") || path.ends_with("_tests.rs") || path.ends_with("/tests.rs")
}

fn rust_sources(dir: &Path, root: &Path, out: &mut Vec<(String, String)>) {
    let mut entries: Vec<_> = std::fs::read_dir(dir)
        .expect("a readable source directory")
        .map(|entry| entry.expect("a readable directory entry").path())
        .collect();
    entries.sort();
    for entry in entries {
        if entry.is_dir() {
            rust_sources(&entry, root, out);
            continue;
        }
        if entry.extension().is_none_or(|ext| ext != "rs") {
            continue;
        }
        let relative = entry
            .strip_prefix(root)
            .expect("a source inside the workspace root")
            .to_string_lossy()
            .into_owned();
        if is_test_only(&relative) {
            continue;
        }
        let source = std::fs::read_to_string(&entry).expect("a readable rust source");
        out.push((relative, source));
    }
}

fn production_source(source: &str) -> &str {
    match source.find("\n#[cfg(test)]") {
        Some(index) => &source[..index],
        None => source,
    }
}

fn code_lines(source: &str) -> impl Iterator<Item = &str> {
    source.lines().filter(|line| {
        let trimmed = line.trim_start();
        !trimmed.starts_with("//") && !trimmed.starts_with('*')
    })
}

#[derive(Debug, Default, PartialEq, Eq)]
struct Findings {
    map_types: Vec<String>,
    kernels: Vec<String>,
    kernel_calls: Vec<String>,
    tick_writes: Vec<String>,
}

fn push_unique(list: &mut Vec<String>, path: &str) {
    if !list.iter().any(|seen| seen == path) {
        list.push(path.to_string());
    }
}

fn scan(sources: &[(String, String)]) -> Findings {
    let mut findings = Findings::default();
    for (path, source) in sources {
        for line in code_lines(production_source(source)) {
            if line.contains("pub struct LiquidityMap {") {
                push_unique(&mut findings.map_types, path);
            }
            let defines_kernel = line.contains("pub fn apply_liquidity_mapping_update(")
                || line.contains("pub fn apply_liquidity_to_tick_range")
                || line.contains("pub fn update_tick_liquidity");
            if defines_kernel {
                push_unique(&mut findings.kernels, path);
            } else if line.contains("apply_liquidity_mapping_update(")
                || line.contains("apply_liquidity_to_tick_range(")
                || line.contains("update_tick_liquidity(")
            {
                push_unique(&mut findings.kernel_calls, path);
            }
            if line.contains(".liquidity_gross = ") || line.contains(".liquidity_net = ") {
                push_unique(&mut findings.tick_writes, path);
            }
        }
    }
    for list in [
        &mut findings.map_types,
        &mut findings.kernels,
        &mut findings.kernel_calls,
        &mut findings.tick_writes,
    ] {
        list.sort();
    }
    findings
}

fn reconcile(name: &str, live: &[String], census: &[&str]) {
    let live: Vec<&str> = live.iter().map(String::as_str).collect();
    let appeared: Vec<&&str> = live.iter().filter(|path| !census.contains(path)).collect();
    let vanished: Vec<&&str> = census.iter().filter(|path| !live.contains(path)).collect();
    assert!(
        appeared.is_empty(),
        "{name}: a door the census does not name appeared: {appeared:?} (live {live:?}, census {census:?})"
    );
    assert!(
        vanished.is_empty(),
        "{name}: a census door no longer exists: {vanished:?} — shrink the census"
    );
}

#[test]
fn the_live_tree_reconciles_with_the_census() {
    let root = workspace_root();
    let mut sources = Vec::new();
    rust_sources(&root.join("crates"), &root, &mut sources);
    assert!(
        sources.len() > 100,
        "the scan must cover the workspace, found {} sources",
        sources.len()
    );
    let findings = scan(&sources);
    reconcile("map types", &findings.map_types, CENSUS_MAP_TYPES);
    reconcile("apply kernels", &findings.kernels, CENSUS_KERNELS);
    reconcile("apply calls", &findings.kernel_calls, CENSUS_KERNEL_CALLS);
    reconcile("map writes", &findings.tick_writes, CENSUS_TICK_WRITES);
}

#[test]
fn a_second_map_type_and_apply_path_fail_the_gate() {
    let clean = vec![
        (
            "crates/foundation/degenbot-math/src/concentrated_liquidity/liquidity_map.rs"
                .to_string(),
            "pub struct LiquidityMap {\n    tick_data: u32,\n}\n".to_string(),
        ),
        (
            "crates/foundation/degenbot-math/src/concentrated_liquidity/liquidity_mapping.rs"
                .to_string(),
            "pub fn apply_liquidity_mapping_update() {}\n".to_string(),
        ),
    ];
    let clean_findings = scan(&clean);
    reconcile(
        "map types",
        &clean_findings.map_types,
        &[clean[0].0.as_str()],
    );
    reconcile(
        "apply kernels",
        &clean_findings.kernels,
        &[clean[1].0.as_str()],
    );

    let mut dirty = clean;
    dirty.push((
        "crates/somewhere/src/second_map.rs".to_string(),
        "pub struct LiquidityMap {\n    ticks: u64,\n}\n\npub fn apply_liquidity_to_tick_range() {\n    row.liquidity_gross = 7;\n}\n\nfn caller() {\n    apply_liquidity_mapping_update();\n}\n".to_string(),
    ));
    let dirty_findings = scan(&dirty);
    assert!(
        dirty_findings
            .map_types
            .iter()
            .any(|path| path == "crates/somewhere/src/second_map.rs"),
        "the scan must report a second map type: {dirty_findings:?}"
    );
    assert!(
        dirty_findings
            .kernels
            .iter()
            .any(|path| path == "crates/somewhere/src/second_map.rs"),
        "the scan must report a second apply path: {dirty_findings:?}"
    );
    assert!(
        dirty_findings
            .tick_writes
            .iter()
            .any(|path| path == "crates/somewhere/src/second_map.rs"),
        "the scan must report a map write outside the doors: {dirty_findings:?}"
    );
    assert!(
        dirty_findings
            .kernel_calls
            .iter()
            .any(|path| path == "crates/somewhere/src/second_map.rs"),
        "the scan must report a new caller of a mutation kernel: {dirty_findings:?}"
    );
}
