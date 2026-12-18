//! The pool-key census: one door per orchestration verb.
//!
//! A verb that mutates or reads a pool has exactly one public door across the
//! state owner and the `PoolLookup` facade, so the two bodies cannot drift and
//! a second door cannot be added beside the first. This census pins the present
//! invariant at the source level.
//!
//! The gate is a pure function over source text so its failure mode is
//! testable: sources that hold no door must report the gap, and a verb defined
//! in both files must report the duplicate.

const ORCHESTRATION: &str = include_str!("../concentrated_liquidity_orchestration.rs");
const POOL_LOOKUP: &str = include_str!("../pool_lookup.rs");

/// The `PoolLookup` doorway that owns each verb.
///
/// The table encodes the target: no effect may exist twice on the state owner,
/// and every verb must leave a single door behind.
const DOORS: &[&str] = &[
    "coverage",
    "snapshot_seed",
    "mark_registration_live",
    "begin_registration_quarantine",
    "backfill",
    "pump",
    "take_seed",
    "pin_post_drain",
    "take_post_drain",
    "apply_liquidity_update",
    "buffer_backfill_liquidity_update",
];

fn public_door_definitions(src: &str, verb: &str) -> usize {
    let needle = ["pub fn ", verb, "("].concat();
    src.lines()
        .filter(|line| line.trim_start().starts_with(&needle))
        .count()
}

/// Gaps across the two sources: a verb with no door, or a verb with more than
/// one public door.
fn census(state_owner: &str, lookup: &str) -> Vec<String> {
    let mut violations = Vec::new();
    for door in DOORS {
        let count =
            public_door_definitions(state_owner, door) + public_door_definitions(lookup, door);
        match count {
            0 => violations.push(format!("{door} has no door on the state owner")),
            1 => {}
            n => violations.push(format!("{door} has {n} public doors, expected exactly one")),
        }
    }
    violations
}

#[test]
fn the_pool_key_census_is_clean() {
    assert_eq!(census(ORCHESTRATION, POOL_LOOKUP), Vec::<String>::new());
}

#[test]
fn the_census_reports_a_missing_door() {
    let gap = census("", "");
    assert!(
        gap.iter()
            .any(|v| v == "apply_liquidity_update has no door on the state owner"),
        "the census must report a missing door: {gap:?}"
    );
    let door_only = "    pub fn apply_liquidity_update(&mut self) {}\n";
    let met = census(door_only, "");
    assert!(
        !met.iter().any(|v| v.contains("apply_liquidity_update")),
        "a present door satisfies its entry: {met:?}"
    );
    assert_eq!(
        gap.len(),
        DOORS.len(),
        "empty sources must report every door missing"
    );
    let duplicate = census(
        "pub fn apply_liquidity_update(&mut self) {}\n",
        "pub fn apply_liquidity_update(&mut self) {}\n",
    );
    assert!(
        duplicate
            .iter()
            .any(|v| v == "apply_liquidity_update has 2 public doors, expected exactly one"),
        "a verb defined in both files is a duplicate door: {duplicate:?}"
    );
}
