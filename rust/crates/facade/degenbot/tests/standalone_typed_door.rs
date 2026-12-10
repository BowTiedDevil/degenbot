//! The standalone typed door (ADR-005): an external consumer of
//! `cargo add degenbot` names and matches the typed values the public entry
//! points return.
//!
//! These are compile-level assertions with a behavioural edge — the naming is
//! the subject, so a missing `pub use` is a build failure here rather than a
//! discovery in a downstream crate.

use degenbot::bot::arb_engine::{hooked_leg_facts, HookedLeg, HookedLegFacts};
use degenbot::bot_core::{Bot, JournalDiscardError};
use degenbot::BotState;

/// A trait bound proving the refusal is a real error at the door.
fn assert_error<E: std::error::Error>() {}

/// The reorg-journal discard verbs return a typed refusal, and a standalone
/// consumer writes BOTH match arms: the door names the error and both variants.
#[test]
fn the_journal_discard_error_is_nameable_and_matchable() {
    // Compile-level: the signature a standalone consumer writes against.
    let _: fn(&Bot, u64, u64) -> Result<(), JournalDiscardError> = Bot::v2_discard_before_block;
    let _: fn(&Bot, u64, u64) -> Result<(), JournalDiscardError> = Bot::v3_discard_before_block;

    assert_error::<JournalDiscardError>();

    let refused = JournalDiscardError::NoJournalState { pool_id: 7 };
    let classified = match refused {
        JournalDiscardError::NoJournalState { pool_id } => format!("no journal for {pool_id}"),
        JournalDiscardError::Journal(error) => format!("{error:?}"),
    };
    assert_eq!(classified, "no journal for 7");
}

/// The hooked-leg scan's public return type is nameable at the door, and the
/// function is callable with the door's own `BotState`.
#[test]
fn the_hooked_leg_facts_type_is_nameable_at_the_door() {
    let facts: HookedLegFacts = hooked_leg_facts(&BotState::new(), &[], &[]);
    assert!(facts.is_empty());
    assert_eq!(facts.len(), 0);
    assert_eq!(facts.priced(), &[] as &[(usize, HookedLeg)]);
    assert_eq!(facts.unpriced(), &[] as &[usize]);
}
