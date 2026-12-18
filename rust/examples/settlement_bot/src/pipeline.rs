//! The example's registration pipeline — an ADAPTER over Registration
//! admission, plus its offline enumeration arm.
//!
//! The stage order a candidate takes to the engine's registry (memoization →
//! construction → eligibility → Verify lifecycle → registration) is the core's
//! ONE implementation
//! ([`RegistrationAdmission`](degenbot::bot::crawl::RegistrationAdmission)); this
//! module contributes the two things an adapter owns — where candidates come
//! from (the batched graph enumeration) and this driver's observation policy
//! (the pre-registration gate and the progress cadence). It declares no
//! admission rule of its own: the typed outcome vocabulary, the `PipelineReport`
//! fold, the negative memos, the build flights, the verify claim table and its
//! bounded retry are all the core's.
//!
//! The pre-registration gate is the CORE's too. This module builds a
//! `PathCompositionView` from the graph's own hop facts — the family the node
//! carries, its duplicate-guard identity, its oriented token pair — and asks
//! `CrawlPathPolicy` for the verdict; it states no hop bound, token rule,
//! duplicate guard, or liquidity floor of its own.
//!
//! Two arms:
//! - **offline-dry** ([`run_offline`]): enumeration + direction resolution +
//!   the graph-side policy + candidate counts only — no RPC, no build, no
//!   registration, so nothing is admitted at all. This is the CI acceptance
//!   path.
//! - **live** (`crate::live::run_live`, gated on `SMOKE_RPC_URL`): the same
//!   enumeration, then each candidate through the admission. The receipt the
//!   admission answers is folded here through `PipelineReport::absorb` — the
//!   same fold the crawl adapter's receipts fold through.

#![expect(
    clippy::result_large_err,
    reason = "the bounded admission outcome IS the vocabulary the fold consumes; boxing it would only move the allocation to every call site"
)]

use degenbot::pathfinding::{
    resolve_directions as core_resolve_directions, DirectionHop, DirectionToken, PoolKind,
};

use crate::discovery::{BatchedPathFinder, BuiltGraph, DiscoveryParams};
use degenbot::bot::bot_core::{
    OutcomeLabel, PipelineReport, RegistrationOutcome, RegistrationUnitOutcome,
};
use degenbot::bot::crawl::{
    CrawlPathPolicy, DiscoveredHop, HopComposition, LiquidityReading, PathCompositionView,
    PathPolicyVerdict, PolicyRefusal, PoolIdentityTag,
};
use degenbot::pools::RegisteredPoolFamily;

/// Why a path never reached the policy: the chain cannot close (the driver's
/// loud direction refusal) or a hop carries no identity the graph can compose
/// (the admission's own bounded skip).
pub enum PolicyGateError {
    /// The direction resolver's rendering.
    Direction(String),
    /// A hop the graph cannot describe.
    Hop(RegistrationUnitOutcome),
}

/// Map one enumerated path onto graph nodes, refusing a pool the graph does not
/// hold (or holds under another family) with the admission's own bounded label.
///
/// # Errors
///
/// The bounded `UnknownPoolType` skip outcome.
pub fn node_indices(
    built: &BuiltGraph,
    path: &[(u64, PoolKind)],
) -> Result<Vec<usize>, RegistrationUnitOutcome> {
    let mut pool_indices: Vec<usize> = Vec::with_capacity(path.len());
    for (graph_id, kind) in path {
        let Some(idx) = built.by_graph_id.get(graph_id).copied() else {
            return Err(unknown_pool());
        };
        if built.nodes[idx].kind != *kind {
            return Err(unknown_pool());
        }
        pool_indices.push(idx);
    }
    Ok(pool_indices)
}

fn unknown_pool() -> RegistrationUnitOutcome {
    RegistrationUnitOutcome::Skip {
        label: OutcomeLabel::Vocabulary(RegistrationOutcome::UnknownPoolType),
        counts_as_skip: true,
        detail: None,
    }
}

/// The V4 protocol's PRIVATE native-currency spelling (ADR-097 D3): the
/// graph rows carry the wire view; it is translated to the conceptual native
/// token at this protocol call site and never crosses the resolver raw.
const V4_NATIVE_SENTINEL: &str = "0x0000000000000000000000000000000000000000";

/// The direction resolver's conceptual spelling of one node token: the V4
/// zero currency under the V4 family is the conceptual native token; every
/// other spelling is its own ERC-20.
fn node_direction_token(kind: PoolKind, spelling: &str) -> DirectionToken<'_> {
    if matches!(kind, PoolKind::V4) && spelling == V4_NATIVE_SENTINEL {
        DirectionToken::Native
    } else {
        DirectionToken::Erc20(spelling)
    }
}

/// Resolve the per-hop directions from the graph's own token facts and orient
/// the hop views — the enumeration's direction step.
///
/// # Errors
///
/// The direction resolver's rendering when the chain cannot close.
pub fn resolve_path(
    built: &BuiltGraph,
    pool_indices: &[usize],
    input_token_lower: &str,
    weth_lower: &str,
) -> Result<Vec<bool>, String> {
    let direction_hops: Vec<DirectionHop<'_>> = pool_indices
        .iter()
        .map(|idx| {
            let node = &built.nodes[*idx];
            DirectionHop {
                token0: node_direction_token(node.kind, &node.token0),
                token1: node_direction_token(node.kind, &node.token1),
                identity: &node.identity,
            }
        })
        .collect();
    let input = if input_token_lower == V4_NATIVE_SENTINEL {
        DirectionToken::Native
    } else {
        DirectionToken::Erc20(input_token_lower)
    };
    Ok(core_resolve_directions(&direction_hops, &input, weth_lower)
        .map_err(|error| error.to_string())?
        .zero_for_one)
}

/// The registered family a graph node's kind names; `None` for a kind this
/// driver's graph does not carry (the bounded `UnknownPoolType` skip).
const fn family_of(kind: PoolKind) -> Option<RegisteredPoolFamily> {
    match kind {
        PoolKind::V2 => Some(RegisteredPoolFamily::V2),
        PoolKind::V3 => Some(RegisteredPoolFamily::V3),
        PoolKind::V4 => Some(RegisteredPoolFamily::V4),
        _ => None,
    }
}

/// Build the composition view one enumerated path presents to the core's
/// policy: each hop's family, its duplicate-guard identity, its oriented token
/// pair, and no liquidity reading (this driver names no floor proxy).
///
/// # Errors
///
/// The bounded `UnknownPoolType` skip when a hop carries no identity for its
/// family — the same answer the admission gives a hashless V4 hop, so this gate
/// never invents one.
pub fn composition_view(
    built: &BuiltGraph,
    pool_indices: &[usize],
    zfos: &[bool],
) -> Result<PathCompositionView, RegistrationUnitOutcome> {
    let mut hops = Vec::with_capacity(pool_indices.len());
    for (&idx, &zero_for_one) in pool_indices.iter().zip(zfos) {
        let node = &built.nodes[idx];
        let family = family_of(node.kind).ok_or_else(unknown_pool)?;
        let identity = if family == RegisteredPoolFamily::V4 {
            PoolIdentityTag::V4(
                node.pool_hash
                    .as_deref()
                    .and_then(|hash| hash.parse::<alloy::primitives::B256>().ok())
                    .map(|hash| hash.0)
                    .ok_or_else(unknown_pool)?,
            )
        } else {
            PoolIdentityTag::Address(parse_address(node.address.as_deref())?)
        };
        let token0 = parse_address(Some(node.token0.as_str()))?;
        let token1 = parse_address(Some(node.token1.as_str()))?;
        let (token_in, token_out) = if zero_for_one {
            (token0, token1)
        } else {
            (token1, token0)
        };
        hops.push(HopComposition {
            pool_id: node.raw_id,
            family,
            identity,
            zero_for_one,
            token_in,
            token_out,
            liquidity: LiquidityReading::Missing,
        });
    }
    Ok(PathCompositionView { hops })
}

/// The core policy's verdict for one enumerated path.
///
/// # Errors
///
/// [`PolicyGateError`]: the chain cannot close, or a hop carries no identity.
pub fn policy_verdict(
    built: &BuiltGraph,
    pool_indices: &[usize],
    policy: &CrawlPathPolicy,
    input_token_lower: &str,
    weth_lower: &str,
) -> Result<PathPolicyVerdict, PolicyGateError> {
    let zfos = resolve_path(built, pool_indices, input_token_lower, weth_lower)
        .map_err(PolicyGateError::Direction)?;
    let view = composition_view(built, pool_indices, &zfos).map_err(PolicyGateError::Hop)?;
    Ok(policy.evaluate(&view))
}

/// The refusal's report rendering — this driver's own observation vocabulary,
/// never a rule.
#[must_use]
pub fn refusal_detail(refusal: &PolicyRefusal) -> String {
    match refusal {
        PolicyRefusal::HopCountInsufficient { hops, min } => {
            format!("path has {hops} hops, below the minimum of {min}")
        }
        PolicyRefusal::HopCountExceeded { hops, max } => {
            format!("path has {hops} hops, exceeding the maximum of {max}")
        }
        PolicyRefusal::TokenDenylisted { token, .. } => format!("token {token} is not allowed"),
        PolicyRefusal::DuplicatePool { pool } => match pool {
            PoolIdentityTag::Address(address) => format!("path repeats pool {address}"),
            PoolIdentityTag::V4(pool_id) => {
                format!("path repeats pool v4:0x{}", alloy::hex::encode(pool_id))
            }
        },
        PolicyRefusal::InsufficientLiquidity {
            pool_id,
            liquidity,
            min,
        } => format!("pool {pool_id} liquidity {liquidity} below the minimum of {min}"),
        PolicyRefusal::LiquidityUnmeasured { pool_id } => {
            format!("pool {pool_id} has no liquidity reading")
        }
        PolicyRefusal::Oracle { detail } => detail.clone(),
    }
}

/// The admission's candidate hops for one resolved path — the family identity
/// the admission builds from (the graph's addresses and V4 pool ids).
///
/// # Errors
///
/// The bounded `UnknownPoolType` skip outcome when a node carries no identity
/// for its family.
pub fn admitted_hops(
    built: &BuiltGraph,
    pool_indices: &[usize],
) -> Result<Vec<DiscoveredHop>, RegistrationUnitOutcome> {
    let mut hops = Vec::with_capacity(pool_indices.len());
    for idx in pool_indices {
        let node = &built.nodes[*idx];
        let hop = match node.kind {
            PoolKind::V2 => DiscoveredHop::V2 {
                address: parse_address(node.address.as_deref())?,
            },
            PoolKind::V3 => DiscoveredHop::V3 {
                address: parse_address(node.address.as_deref())?,
            },
            PoolKind::V4 => DiscoveredHop::V4 {
                pool_manager: parse_address(node.manager.as_deref())?,
                pool_hash: node
                    .pool_hash
                    .as_deref()
                    .and_then(|hash| hash.parse::<alloy::primitives::B256>().ok())
                    .map(|hash| hash.0),
            },
            _ => return Err(unknown_pool()),
        };
        hops.push(hop);
    }
    Ok(hops)
}

fn parse_address(
    text: Option<&str>,
) -> Result<alloy::primitives::Address, RegistrationUnitOutcome> {
    text.and_then(|text| text.parse().ok())
        .ok_or_else(unknown_pool)
}

/// The offline-dry arm: walk the batched enumeration, resolve directions, apply
/// the graph-side policy, and count candidates. No RPC, no build, no
/// registration — nothing is admitted.
///
/// This is the CI acceptance path (parity: outcomes comparable to the Python
/// driver's build/skip counters with the build/verify/register turns removed).
pub async fn run_offline(
    built: &BuiltGraph,
    params: &DiscoveryParams,
    policy: &CrawlPathPolicy,
    input_token_lower: &str,
    weth_lower: &str,
) -> PipelineReport {
    let mut report = PipelineReport::default();
    let mut finder = BatchedPathFinder::new(&built.graph, params);
    while let Some(batch) = finder.next_batch() {
        for path in &batch {
            match node_indices(built, path) {
                Ok(pool_indices) => {
                    match policy_verdict(
                        built,
                        &pool_indices,
                        policy,
                        input_token_lower,
                        weth_lower,
                    ) {
                        Ok(PathPolicyVerdict::Admit) => report.candidates += 1,
                        Ok(PathPolicyVerdict::Deny { refusal }) => {
                            report.policy_rejected += 1;
                            report.absorb(&RegistrationUnitOutcome::Reject {
                                detail: Some(refusal_detail(&refusal)),
                            });
                        }
                        Err(PolicyGateError::Direction(message)) => {
                            report.direction_errors += 1;
                            *report
                                .skip_reasons
                                .entry(format!("direction-fatal:{message}"))
                                .or_insert(0) += 1;
                        }
                        Err(PolicyGateError::Hop(outcome)) => report.absorb(&outcome),
                    }
                }
                Err(outcome) => report.absorb(&outcome),
            }
        }
        tokio::task::yield_now().await;
    }
    report
}

#[cfg(test)]
#[expect(
    clippy::unwrap_used,
    clippy::expect_used,
    reason = "tests assert on known-valid fixture contents"
)]
mod tests {
    use super::*;
    use crate::discovery::{build_graph, DiscoveryParams, V4_POOL_ID_OFFSET};
    use alloy::primitives::{address, Address};
    use degenbot::bot::crawl::HopBounds;
    use degenbot::db::discovery_read::DiscoveryPoolRow;
    use std::path::Path;

    /// The G2 discovery fixture (chain 8453: one V3 pool + one V4 pool).
    fn fixture_path() -> String {
        concat!(
            env!("CARGO_MANIFEST_DIR"),
            "/../../crates/foundation/degenbot-db/tests/fixtures/parity.db"
        )
        .to_string()
    }

    /// A private copy of the chain-8453 parity fixture for one test.
    ///
    /// The committed fixture is Alembic-head-stamped, so the first
    /// `DegenbotDb::open` heals it in place: the embedded DDL is written to a
    /// `.heal-tmp` sidecar, the file is atomically swapped, and a `.bak`
    /// backup is left behind. The two fixture tests run on parallel test
    /// threads; opening the shared repo file from both raced that heal
    /// (`SQLITE_IOERR` / "index ... already exists" / "database disk image is
    /// malformed") — the intermittent `open fixture db` failure. Each test heals
    /// its own copy instead, so the committed fixture bytes stay historical and
    /// no two opens share a file.
    struct FixtureCopy {
        path: std::path::PathBuf,
    }

    impl FixtureCopy {
        fn new() -> Self {
            use std::sync::atomic::{AtomicU64, Ordering};
            static NEXT: AtomicU64 = AtomicU64::new(0);
            let path = std::env::temp_dir().join(format!(
                "settlement-pipeline-fixture-{}-{}.db",
                std::process::id(),
                NEXT.fetch_add(1, Ordering::Relaxed)
            ));
            std::fs::copy(Path::new(&fixture_path()), &path).expect("copy parity fixture");
            Self { path }
        }

        fn path(&self) -> &Path {
            &self.path
        }
    }

    /// The fixture's candidate-pool rows through the production typed door:
    /// one unobserved chain session, which is what the example's own boot
    /// slice opens (it has no chain evidence to observe with).
    #[expect(
        clippy::redundant_closure_for_method_calls,
        reason = "the method path cannot satisfy the door's late-bound session lifetime, so the \
                  closure states the call instead"
    )]
    fn discovery_rows(
        path: &Path,
        chain_id: i64,
    ) -> Vec<degenbot::db::discovery_read::DiscoveryPoolRow> {
        let (db, _schema) = degenbot::db::DegenbotDb::open(path).expect("open fixture db");
        let scope = degenbot::db::read_session::PoolChainScope::chain(path, chain_id)
            .expect("chain discovery scope");
        db.read_pool_chain(&scope, |session| session.discovery_rows())
            .expect("fetch discovery rows")
    }

    impl Drop for FixtureCopy {
        fn drop(&mut self) {
            for suffix in ["", "-shm", "-wal", ".bak", ".bak-shm", ".bak-wal"] {
                let _ = std::fs::remove_file(format!("{}{suffix}", self.path.display()));
            }
        }
    }

    #[test]
    fn graph_build_reads_the_parity_fixture_with_v4_offset() {
        let fixture = FixtureCopy::new();
        let rows = discovery_rows(fixture.path(), 8453);
        assert_eq!(rows.len(), 2, "fixture has one V3 + one V4 pool");

        let built = build_graph(&rows, &[PoolKind::V2, PoolKind::V3, PoolKind::V4], None);
        assert_eq!(built.nodes.len(), 2);
        assert_eq!(built.token_id_by_lower.len(), 3);

        let v4 = built
            .nodes
            .iter()
            .find(|node| node.kind == PoolKind::V4)
            .expect("V4 node present");
        assert_eq!(v4.raw_id, 1);
        assert_eq!(v4.graph_id, 1 + V4_POOL_ID_OFFSET);
        assert!(v4.pool_hash.is_some());
        assert_eq!(v4.identity, v4.pool_hash.clone().unwrap());

        // Degree filter: only token 1 is incident to >= 2 edges, so the two
        // edges are filtered out and the graph is empty (exact parity with
        // `build_path_graph`'s degree=2 candidate-token intersection).
        assert!(built.candidate_tokens.contains(&1));
        assert_eq!(built.candidate_tokens.len(), 1);
        assert_eq!(built.graph.node_count(), 0);
    }

    #[tokio::test]
    async fn offline_pipeline_over_the_parity_fixture_is_empty_but_clean() {
        let fixture = FixtureCopy::new();
        let rows = discovery_rows(fixture.path(), 8453);
        let built = build_graph(&rows, &[PoolKind::V3, PoolKind::V4], None);
        let params = DiscoveryParams {
            start_tokens: vec![1],
            end_tokens: vec![1],
            min_depth: 2,
            max_depth: Some(3),
            pool_type_per_depth: None,
            batch_size: 1000,
        };
        let policy = CrawlPathPolicy {
            hop_bounds: HopBounds {
                min: 2,
                max: Some(3),
            },
            ..CrawlPathPolicy::default()
        };
        let report = run_offline(
            &built,
            &params,
            &policy,
            "0x236aa50979d5f3de3bd1eeb40e81137f22ab794b",
            "0xc02aaa39b223fe8d0a0e5c4f27ead9083c756cc2",
        )
        .await;
        // A single pool pair with no closing cycle: enumeration is empty and
        // no stage panics.
        assert_eq!(report.candidates, 0);
        assert_eq!(report.path_count, 0);
        assert_eq!(report.direction_errors, 0);
    }

    // ── the adapter's candidate mapping, pinned against the admission ──────

    const PIN_USDC: Address = address!("A0b86991c6218b36c1d19D4a2e9Eb0cE3606eB48");
    const PIN_WETH: Address = address!("C02aaA39b223FE8D0A0e5C4F27eAD9083C756Cc2");

    /// One V2 discovery row over `(USDC, WETH)`.
    fn pin_v2_row(id: i64, pool: Address) -> DiscoveryPoolRow {
        use degenbot::db::discovery_read::DiscoveryV2Row;
        use degenbot::db::rows::{Erc20TokenRow, ExchangeRow, LiquidityPoolRow};
        let token = |id: i64, address: Address| Erc20TokenRow {
            id,
            chain: 1,
            address,
            name: None,
            symbol: None,
            decimals: Some(18),
        };
        DiscoveryPoolRow::V2(DiscoveryV2Row {
            pool: LiquidityPoolRow {
                id,
                address: pool,
                chain: 1,
                kind: "uniswap_v2".to_owned(),
                token0_id: 1,
                token1_id: 2,
                exchange_id: 1,
            },
            exchange: ExchangeRow {
                id: 1,
                chain_id: 1,
                name: "uniswap_v2".to_owned(),
                active: true,
                factory: Address::ZERO,
                deployer: None,
            },
            token0: token(1, PIN_USDC),
            token1: token(2, PIN_WETH),
            fee_token0: 997,
            fee_token1: 997,
            fee_denominator: 1_000,
            stable: None,
        })
    }

    /// A two-pool graph over one token pair: both tokens sit on two edges, so the
    /// degree filter admits them and the graph carries a two-hop cycle.
    fn pin_graph() -> BuiltGraph {
        let rows = vec![
            pin_v2_row(1, Address::from([0x51u8; 20])),
            pin_v2_row(2, Address::from([0x52u8; 20])),
        ];
        build_graph(&rows, &[PoolKind::V2], None)
    }

    /// The candidate path over the fixture graph, in graph order.
    fn pin_path(built: &BuiltGraph) -> Vec<(u64, PoolKind)> {
        built
            .nodes
            .iter()
            .map(|node| (node.graph_id, node.kind))
            .collect()
    }

    /// The adapter's mapping answers the SAME bounded vocabulary the admission
    /// folds: a graph path maps to family identities, an unknown or family-
    /// mismatched pool is the `unknown-pool-type` skip, and the direction
    /// refusal stays the loud arm.
    #[test]
    fn the_adapter_maps_a_path_to_the_admissions_candidate_families() {
        let built = pin_graph();
        let path = pin_path(&built);
        assert_eq!(path.len(), 2, "the fixture graph has two V2 hops");
        let usdc = "0xa0b86991c6218b36c1d19d4a2e9eb0ce3606eb48";
        let weth = "0xc02aaa39b223fe8d0a0e5c4f27ead9083c756cc2";

        let indices = node_indices(&built, &path).expect("the path maps");
        assert_eq!(indices.len(), 2);
        let zfos = resolve_path(&built, &indices, usdc, weth).expect("the cycle closes");
        assert_eq!(zfos, vec![true, false], "USDC → WETH → USDC");
        let view = composition_view(&built, &indices, &zfos).expect("both hops compose");
        assert_eq!(view.hops.len(), 2);
        assert_eq!(view.hops[0].token_in, PIN_USDC);
        assert_eq!(view.hops[1].token_in, PIN_WETH);
        assert_eq!(
            view.hops[0].identity,
            PoolIdentityTag::Address(Address::from([0x51u8; 20]))
        );

        let hops = admitted_hops(&built, &indices).expect("both hops carry an identity");
        assert_eq!(hops.len(), 2);
        for hop in &hops {
            assert_eq!(hop.kind(), PoolKind::V2);
            assert!(hop.pre_build_identity().is_some());
        }

        // An unknown graph id and a family mismatch are the bounded skip.
        assert!(matches!(
            node_indices(&built, &[(9_999, PoolKind::V2)]),
            Err(RegistrationUnitOutcome::Skip {
                label: OutcomeLabel::Vocabulary(RegistrationOutcome::UnknownPoolType),
                counts_as_skip: true,
                ..
            })
        ));
        assert!(matches!(
            node_indices(&built, &[(path[0].0, PoolKind::V3)]),
            Err(RegistrationUnitOutcome::Skip {
                label: OutcomeLabel::Vocabulary(RegistrationOutcome::UnknownPoolType),
                counts_as_skip: true,
                ..
            })
        ));
    }

    /// The driver's gate is the CORE's policy over the view it composes: the
    /// same graph path admits under one hop window and refuses under another,
    /// naming the core's own rule — no example-side rule is consulted.
    #[test]
    fn the_gate_answers_the_cores_policy_over_the_composed_view() {
        let built = pin_graph();
        let path = pin_path(&built);
        let indices = node_indices(&built, &path).expect("the path maps");
        let usdc = "0xa0b86991c6218b36c1d19d4a2e9eb0ce3606eb48";
        let weth = "0xc02aaa39b223fe8d0a0e5c4f27ead9083c756cc2";

        let admits = CrawlPathPolicy {
            hop_bounds: HopBounds {
                min: 2,
                max: Some(2),
            },
            ..CrawlPathPolicy::default()
        };
        assert_eq!(
            policy_verdict(&built, &indices, &admits, usdc, weth).ok(),
            Some(PathPolicyVerdict::Admit)
        );

        let refuses = CrawlPathPolicy {
            hop_bounds: HopBounds {
                min: 1,
                max: Some(1),
            },
            ..CrawlPathPolicy::default()
        };
        assert!(matches!(
            policy_verdict(&built, &indices, &refuses, usdc, weth),
            Ok(PathPolicyVerdict::Deny {
                refusal: PolicyRefusal::HopCountExceeded { hops: 2, max: 1 }
            })
        ));
    }

    /// A V4 hop carries its `(PoolManager, pool_id)` identity; a hashless one is
    /// still representable, and the ADMISSION answers its bounded `v4-no-hash`
    /// skip (the adapter never invents one).
    #[test]
    fn a_v4_hop_carries_its_manager_and_pool_id() {
        let mut built = pin_graph();
        built.nodes[0].kind = PoolKind::V4;
        built.nodes[0].manager = Some("0x3333333333333333333333333333333333333333".to_owned());
        built.nodes[0].pool_hash = Some(format!("0x{}", "cd".repeat(32)));
        let hops = admitted_hops(&built, &[0]).expect("the V4 identity maps");
        assert_eq!(hops.len(), 1);
        assert_eq!(hops[0].kind(), PoolKind::V4);

        built.nodes[0].pool_hash = None;
        let hashless = admitted_hops(&built, &[0]).expect("a hashless V4 hop is representable");
        assert!(
            hashless[0].pre_build_identity().is_none(),
            "a hashless hop carries no memoizable identity"
        );
    }
}
