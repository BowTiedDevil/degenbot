//! The production chain-observation adapter a read door injects.
//!
//! The adapter itself is chain-generic and lives in `degenbot-rpc`
//! ([`degenbot_rpc::observation`]): one head pair and one exact-height hash read
//! serve every read family, and the RPC crate is the only place those facts
//! exist. This module re-exports it under the name the Aave doors inject, so an
//! Aave consumer keeps one import path while the implementation stays where both
//! families reach it — and its behavior tests live here, beside the scripted
//! chain Aave already drives.
//!
//! No database door is involved: the caller builds the adapter first and only
//! then enters a read session, so no RPC can run inside a `SQLite` transaction.

pub use degenbot_rpc::observation::AlloyObservationProvider;

#[cfg(test)]
#[expect(clippy::unwrap_used)]
// reason: a scripted-RPC test refuses by panicking — an answer, a read, or a
// seeded cursor the fixture did not produce is a harness defect that must stop
// the test, never shrink its assertions.
mod tests {
    use std::future::Future;
    use std::path::{Path, PathBuf};

    use degenbot_db::fixture::FixtureDb;
    use degenbot_db::read_session::{
        CursorPeek, FinalityEvidence, Observation, ObservationError, Observe, ReadError,
        ReadSession,
    };
    use degenbot_db::sync::fence::ProjectionWriterGuard;
    use degenbot_db::sync::identity::ProjectionId;
    use degenbot_db::sync::lifecycle::{CursorOrigin, Lifecycle, Mode};
    use degenbot_db::sync::registry::{RunRegistry, RunStart, StatusUpdate};
    use rusqlite::Connection;
    use tempfile::TempDir;

    use alloy::primitives::B256;
    use degenbot_db::read_session::ObservationProvider;

    use super::*;
    use crate::updater::test_chain::{ScriptedChain, TagAnswer};

    /// The market the seeded database commits for.
    const MARKET: i64 = 7;
    /// The head the scripted chain reports.
    const HEAD: i64 = 200;
    /// The finalized watermark the scripted chain reports.
    const WATERMARK: u64 = 180;
    /// The height the seeded market's committed cursor reaches.
    const COMMITTED: u64 = 150;
    /// A committed height the scripted chain serves no header for.
    const UNSERVED: u64 = COMMITTED + 500;
    /// The fixed observation instant injected into fixtures and the adapter.
    const OBSERVED_AT_MS: i64 = 1_700_000_000_000;

    fn block_on<F: Future>(future: F) -> F::Output {
        degenbot_core::runtime::get_runtime().block_on(future)
    }

    fn head() -> u64 {
        u64::try_from(HEAD).unwrap()
    }

    /// The scripted chain's canonical hash at `height`: its identity inside the
    /// header window, and never the head's.
    fn canonical(height: u64) -> B256 {
        B256::from(alloy::primitives::U256::from(height))
    }

    /// A chain serving the head pair and one coherent header window, so the
    /// exact-height read resolves inside it.
    fn chain() -> ScriptedChain {
        ScriptedChain::new()
            .head(head(), WATERMARK)
            .headers_over(0, head())
    }

    /// The production adapter over the scripted endpoint.
    fn adapter(chain: &ScriptedChain) -> AlloyObservationProvider {
        AlloyObservationProvider::new(block_on(chain.provider()))
    }

    /// Every block-by-number request the seam issued, by the identifier it named:
    /// the wire's own record of which position was read.
    fn positions(chain: &ScriptedChain) -> Vec<String> {
        chain
            .issued()
            .into_iter()
            .filter(|issued| issued.method == "eth_getBlockByNumber")
            .map(|issued| issued.params.get(0).cloned().unwrap_or_default())
            .map(|position| position.as_str().unwrap_or_default().to_string())
            .collect()
    }

    /// The numeric positions the seam read.
    fn numeric_positions(chain: &ScriptedChain) -> Vec<String> {
        positions(chain)
            .into_iter()
            .filter(|position| position.starts_with("0x"))
            .collect()
    }

    /// One committed Aave market at `height` with its registry mirror: an
    /// `Observe` session over exactly this state is the only public mint for a
    /// `CursorPeek`, so the finalized read is tested against the cursor a read
    /// door really peeks.
    fn committed_market(height: u64) -> (TempDir, PathBuf, FixtureDb) {
        let dir = TempDir::new().unwrap();
        let path = dir.path().join("degenbot.db");
        degenbot_db::ops::create_new_database(&path).unwrap();
        let scope = ProjectionId::aave_market(&path, MARKET).unwrap();
        let fence = ProjectionWriterGuard::acquire(&path, std::slice::from_ref(&scope)).unwrap();
        let mut conn = Connection::open(&path).unwrap();
        let cursor_height = i64::try_from(height).unwrap();
        let cursor_hash = format!("{:#x}", canonical(height));
        conn.execute(
            "INSERT INTO aave_v3_markets (id, chain_id, name, active, last_update_block, \
             last_update_block_hash, cursor_origin) VALUES (?1, 1, 'market', 1, ?2, ?3, ?4)",
            rusqlite::params![
                MARKET,
                cursor_height,
                &cursor_hash,
                CursorOrigin::Forward.as_str()
            ],
        )
        .unwrap();
        let registry = RunRegistry::new(&path).unwrap();
        let run = registry
            .start(
                &mut conn,
                &fence,
                RunStart {
                    mode: Mode::Continuous,
                    target_spec: None,
                    family: None,
                    pending_action_resolved: false,
                    now_ms: OBSERVED_AT_MS,
                },
            )
            .unwrap();
        registry
            .record_status(
                &mut conn,
                &run,
                StatusUpdate {
                    lifecycle: Some(Lifecycle::Following),
                    cursor: Some(cursor_height),
                    cursor_hash: Some(cursor_hash),
                    cursor_origin: Some(CursorOrigin::Forward),
                    observed_head: Some(HEAD),
                    ..StatusUpdate::default()
                },
                OBSERVED_AT_MS,
            )
            .unwrap();
        drop(fence);
        let db = FixtureDb::open(&path).unwrap().0;
        (dir, path, db)
    }

    /// The `Observe` door's coherent peek, named so the door takes a function
    /// rather than a one-call closure.
    fn peek_in(session: &ReadSession<'_, Observe>) -> Result<CursorPeek, ReadError> {
        session.cursor_peek()
    }

    /// The coherent peek over the seeded market, minted through the provider's
    /// own observation.
    fn peek_of(db: &FixtureDb, path: &Path, provider: &AlloyObservationProvider) -> CursorPeek {
        let observation = block_on(Observation::acquire(provider)).unwrap();
        let scope = ProjectionId::aave_market(path, MARKET).unwrap();
        db.observe(&scope, observation, peek_in).unwrap()
    }

    #[test]
    fn observation_reports_the_head_pair_and_the_wall_clock_it_was_taken_at() {
        let chain = chain();
        let provider =
            AlloyObservationProvider::with_clock(block_on(chain.provider()), OBSERVED_AT_MS);
        let facts = block_on(provider.observe()).unwrap();

        assert_eq!(facts.chain_head, HEAD);
        assert_eq!(facts.finalized, Some(WATERMARK));
        assert_eq!(
            facts.observed_at_ms, OBSERVED_AT_MS,
            "the observation is stamped with its injected acquisition instant"
        );
        let mut tags = positions(&chain);
        tags.sort();
        assert_eq!(
            tags,
            ["finalized", "latest"],
            "the head pair is the RPC core's own latest/finalized read"
        );
    }

    #[test]
    fn finalized_facts_report_the_canonical_hash_at_exactly_the_peeked_height() {
        let (_dir, path, db) = committed_market(COMMITTED);
        let chain = chain();
        let provider = adapter(&chain);
        let peek = peek_of(&db, &path, &provider);
        assert_eq!(peek.height(), COMMITTED);

        let facts = block_on(provider.finalize(peek)).unwrap();

        assert_eq!(facts.cursor_height, COMMITTED);
        assert_eq!(facts.canonical_cursor_hash, Some(canonical(COMMITTED)));
        assert_ne!(
            facts.canonical_cursor_hash,
            Some(canonical(head())),
            "the read names the peeked height, never the observed head"
        );
        assert_eq!(facts.observation.chain_head, HEAD);
        assert_eq!(facts.observation.finalized, Some(WATERMARK));
        assert_eq!(
            numeric_positions(&chain),
            [format!("0x{COMMITTED:x}")],
            "the finalized read resolves one exact height"
        );
    }

    #[test]
    fn a_height_the_endpoint_serves_no_block_for_reports_no_canonical_hash() {
        let (_dir, path, db) = committed_market(UNSERVED);
        let chain = chain();
        let provider = adapter(&chain);
        let peek = peek_of(&db, &path, &provider);

        let facts = block_on(provider.finalize(peek)).unwrap();

        assert_eq!(facts.cursor_height, UNSERVED);
        assert_eq!(facts.canonical_cursor_hash, None);
        assert_eq!(
            block_on(FinalityEvidence::acquire(&provider, peek)).unwrap_err(),
            ObservationError::MissingCanonicalHash,
            "the missing hash is the read layer's refusal to make"
        );
    }

    #[test]
    fn a_null_finalized_tag_leaves_the_watermark_absent() {
        let chain = chain().finalized(TagAnswer::Null);
        let provider = adapter(&chain);

        let observation = block_on(Observation::acquire(&provider)).unwrap();

        assert_eq!(observation.chain_head(), HEAD);
        assert_eq!(
            observation.finalized(),
            None,
            "an endpoint that certifies no watermark reports none"
        );
    }

    #[test]
    fn a_missing_watermark_is_the_read_layer_s_own_refusal() {
        let (_dir, path, db) = committed_market(COMMITTED);
        let chain = chain().finalized(TagAnswer::Null);
        let provider = adapter(&chain);
        let peek = peek_of(&db, &path, &provider);

        let facts = block_on(provider.finalize(peek)).unwrap();

        assert_eq!(facts.observation.finalized, None);
        assert_eq!(
            facts.canonical_cursor_hash,
            Some(canonical(COMMITTED)),
            "the canonical hash is independent of the watermark"
        );
        assert_eq!(
            block_on(FinalityEvidence::acquire(&provider, peek)).unwrap_err(),
            ObservationError::MissingFinalized,
            "a proof without a watermark is the read layer's refusal to make"
        );
    }

    #[test]
    fn a_failed_finalized_read_is_a_provider_failure() {
        let chain = chain().finalized(TagAnswer::Failed);
        let provider = adapter(&chain);

        assert!(
            matches!(
                block_on(provider.observe()).unwrap_err(),
                ObservationError::Provider { .. }
            ),
            "a transport-class tag failure stays a provider failure"
        );
    }

    #[test]
    fn an_unsupported_finalized_tag_is_a_provider_failure() {
        let chain = chain().finalized(TagAnswer::Unsupported);
        let provider = adapter(&chain);

        assert!(
            matches!(
                block_on(provider.observe()).unwrap_err(),
                ObservationError::Provider { .. }
            ),
            "an endpoint that cannot answer the tag fails closed instead of falling back"
        );
    }

    #[test]
    fn neither_future_takes_the_database_connection() {
        let (_dir, path, db) = committed_market(COMMITTED);
        let chain = chain();
        let provider = adapter(&chain);
        let peek = peek_of(&db, &path, &provider);

        let held = db.lock();
        let facts = block_on(provider.observe()).unwrap();
        let finality = block_on(provider.finalize(peek)).unwrap();
        assert!(
            db.try_lock().is_none(),
            "the connection stays held across both futures"
        );
        drop(held);

        assert_eq!(facts.chain_head, HEAD);
        assert_eq!(finality.cursor_height, COMMITTED);
    }
}
