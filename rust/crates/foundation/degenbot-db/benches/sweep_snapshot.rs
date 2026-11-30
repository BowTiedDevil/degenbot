//! Full-sweep path enumeration on the mainnet snapshot graph (chain 1).
//!
//! Production-shaped pure-Rust consumer path: open the snapshot SQLite DB, read
//! the chain's typed path graph and token catalog through ONE
//! `read_pool_chain` session (`PoolChainReadSession::path_graph` +
//! `PoolChainReadSession::token_catalog`), build a `PathGraph`, precompute
//! dead-end pruning + valid-depth tables, then time full `find_paths_iter`
//! sweeps with per-path `Vec<EdgeKey>` materialization — the shape the Rust
//! strategies consume (`degenbot_substrate::route_registry`). No fixture handle
//! and no per-call data door: the bench spends exactly the production reads.
//!
//! Requires the fixture generated from the populated database:
//!   `uv run python tests/pathfinding/fixtures/generate_mainnet_snapshot.py`
//! Override its location with `DEGENBOT_SNAPSHOT_DB`.

#![expect(clippy::panic)] // bench harness: criterion setup may fail loudly

use std::path::PathBuf;
use std::time::Duration;

use criterion::{criterion_group, criterion_main, Criterion};
use std::hint::black_box;

use alloy::primitives::{address, Address};
use degenbot_db::read_session::PoolChainScope;
use degenbot_db::{DegenbotDb, PathGraphData};
use degenbot_pathfinding::{PathGraph, PoolKind, SearchSpec};

/// The chain the snapshot fixture holds.
const CHAIN: i64 = 1;
/// The pool families the sweep's graph spans.
const KINDS: [PoolKind; 3] = [PoolKind::V2, PoolKind::V3, PoolKind::V4];
/// The candidate-token degree the production graph read applies.
const MIN_DEGREE: u32 = 2;

fn snapshot_db_path() -> PathBuf {
    // Read-only fixture: the plain opens never heal (opening never mutates).
    match std::env::var_os("DEGENBOT_SNAPSHOT_DB") {
        Some(override_path) => PathBuf::from(override_path),
        None => PathBuf::from(concat!(
            env!("CARGO_MANIFEST_DIR"),
            "/../../../../tests/pathfinding/fixtures/mainnet_snapshot.db"
        )),
    }
}

fn load_graph() -> (DegenbotDb, PoolChainScope, PathGraph, u64, u64) {
    let path = snapshot_db_path();
    let (db, _state) =
        DegenbotDb::open(&path).unwrap_or_else(|e| panic!("open {}: {e}", path.display()));
    let scope = PoolChainScope::chain(&path, CHAIN).unwrap_or_else(|e| panic!("chain scope: {e}"));
    let weth = address!("C02aaA39b223FE8D0A0e5C4F27eAD9083C756Cc2");
    let native = Address::ZERO;
    let (data, weth_id, native_id) = db
        .read_pool_chain(&scope, |session| {
            let graph = session.path_graph(&KINDS, MIN_DEGREE)?;
            let catalog = session.token_catalog()?;
            Ok((
                graph.data().clone(),
                catalog.token_id(&weth),
                catalog.token_id(&native),
            ))
        })
        .unwrap_or_else(|e| panic!("typed graph read: {e}"));
    let mut graph = PathGraph::from_edges(data.edges);
    graph.prune_dead_ends();
    (
        db,
        scope,
        graph,
        weth_id.unwrap_or_else(|| panic!("WETH id missing")),
        native_id.unwrap_or_else(|| panic!("native id missing")),
    )
}

fn sweep_paths(
    graph: &PathGraph,
    depths: Option<&[Option<Vec<PoolKind>>]>,
    nvd: Option<&[Vec<bool>]>,
    start: u64,
    end: u64,
    min_depth: usize,
    max_depth: Option<u32>,
) -> usize {
    let mut hops = 0usize;
    let filter = depths.map(<[Option<Vec<PoolKind>>]>::to_vec);
    let mut iter = graph.find_paths_iter(
        SearchSpec::new(start, end, min_depth, max_depth, true, filter),
        nvd,
    );
    while let Some(path) = iter.next_path() {
        hops += path.len();
    }
    hops
}

/// One production sweep-setup cycle: typed chain read → graph build → dead-end
/// prune. The route registry amortizes this once per sweep.
fn fetch_build_prune(db: &DegenbotDb, scope: &PoolChainScope) -> PathGraph {
    let data: PathGraphData = db
        .read_pool_chain(scope, |session| {
            Ok(session.path_graph(&KINDS, MIN_DEGREE)?.data().clone())
        })
        .unwrap_or_else(|e| panic!("typed graph read: {e}"));
    let mut graph = PathGraph::from_edges(data.edges);
    graph.prune_dead_ends();
    graph
}

fn bench_snapshot_sweeps(c: &mut Criterion) {
    let (db, scope, graph, weth, native) = load_graph();

    let depths_all: [Option<Vec<PoolKind>>; 2] = [None, None];
    let nvd_all = graph.compute_node_valid_depths(&depths_all);

    let depths_v3v4v3: [Option<Vec<PoolKind>>; 3] = [
        Some(vec![PoolKind::V3]),
        Some(vec![PoolKind::V4]),
        Some(vec![PoolKind::V3]),
    ];
    let nvd_v3v4v3 = graph.compute_node_valid_depths(&depths_v3v4v3);

    let mut g = c.benchmark_group("pathfinding_snapshot");
    g.measurement_time(Duration::from_secs(3));
    g.sample_size(15);

    g.bench_function("setup_fetch_build_prune", |b| {
        b.iter(|| black_box(fetch_build_prune(&db, &scope)));
    });

    g.bench_function("d2_all_kinds", |b| {
        b.iter(|| {
            black_box(sweep_paths(
                &graph,
                Some(&depths_all),
                Some(&nvd_all),
                weth,
                weth,
                2,
                Some(2),
            ));
        });
    });
    g.bench_function("d3_v3_v4_v3", |b| {
        b.iter(|| {
            black_box(sweep_paths(
                &graph,
                Some(&depths_v3v4v3),
                Some(&nvd_v3v4v3),
                weth,
                weth,
                3,
                Some(3),
            ));
        });
    });
    // `max_depth` alone is enough: the core floors the effective min depth at
    // the filter length, so a 3-deep all-`None` kind filter would equal an
    // absent filter — and would silence the 2-hop native cycles the bench name
    // advertises.
    g.bench_function("native_min2_emd3", |b| {
        b.iter(|| {
            black_box(sweep_paths(&graph, None, None, native, native, 2, Some(3)));
        });
    });

    g.finish();
}

criterion_group!(benches, bench_snapshot_sweeps);
criterion_main!(benches);
