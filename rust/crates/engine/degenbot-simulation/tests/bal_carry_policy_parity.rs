// The parity table drives both owners through the probe fixture surface
// (`ChainStub`, `bal_bytes`), so it runs wherever that surface compiles - the
// same `probe-support` gate that owns it.
#![cfg(feature = "probe-support")]

//! The parent-linked carry-forward transition, pinned through BOTH snapshot
//! owners at once: the full-clone control
//! (`degenbot_simulation::sim::evm2::read_hub::ReadHubCache`) and the delta
//! chain (`degenbot_simulation::sim::evm2::delta_snapshot::DeltaSnapshotCache`).
//!
//! Both owners consume ONE transition (`sim::evm2::carry_forward`): idempotence,
//! the exact lineage classification, the carry, the write policy, and the
//! outcome. This suite is one table of transition cases driven through each
//! owner, with every policy-visible field — the outcome, the applied writes and
//! both counters, the identity count, and every resolved word — compared. A
//! policy edit that reaches only one of the two becomes a failure here instead
//! of a silent divergence between the production carry-forward and the
//! prototype measured against it.
//!
//! The scripted chain answers one storage word per request and one raw list per
//! exact block hash, so a case states its chain truth directly.

#![expect(
    clippy::expect_used,
    reason = "the assertions fail loudly on a broken fixture"
)]

use alloy::primitives::{Address, B256, U256};
use degenbot_simulation::probe_support::chain_stub::ChainStub;
use degenbot_simulation::probe_support::modeled_chain::bal_bytes;
use degenbot_simulation::sim::evm2::bal_prefetch::BalSkip;
use degenbot_simulation::sim::evm2::delta_snapshot::{DeltaReport, DeltaSnapshotCache};
use degenbot_simulation::sim::evm2::read_hub::{
    CarryOutcome, CarryRefusal, CarryReport, ReadHub, ReadHubCache,
};
use degenbot_simulation::sim::ReadAnchor;

/// The parent height every case installs its settled generation at.
const HEIGHT: u64 = 100;

/// The address a case declares relevant.
const RELEVANT: u8 = 0x11;

/// The address a case leaves outside its relevance set.
const OUTSIDE: u8 = 0x22;

fn address(tag: u8) -> Address {
    Address::new([tag; 20])
}

fn block_hash(tag: u8) -> B256 {
    B256::new([tag; 32])
}

fn slot(index: u64) -> U256 {
    U256::from(index)
}

/// The installed parent generation a case starts from.
struct Parent {
    /// The parent's own hash; `None` installs a number-only anchor, whose hash
    /// no request can verify.
    hash: Option<B256>,
    /// The identities the parent settles by reading them at its own anchor.
    settled: Vec<(u8, u64)>,
}

/// What the child BAL request answers.
enum List {
    /// One decodable list with these final writes, in list order.
    Decoded(Vec<(u8, u64, u64)>),
    /// No list at the child hash: the request fails.
    Absent,
    /// The endpoint serves neither representation of the method.
    Unsupported,
    /// The child anchor carries no hash, so the request cannot be made.
    Unreachable,
}

/// A carry outcome as the table states it: the lineage by the value both owners
/// share, the BAL skip by the label it reports (a skip's message is the node's,
/// never the policy's).
enum Expected {
    AlreadyCurrent,
    Carried(usize),
    Cold {
        lineage: Option<CarryRefusal>,
        bal: Option<&'static str>,
    },
}

/// What BOTH owners must answer for one case.
struct Expect {
    outcome: Expected,
    writes: Vec<(u8, u64)>,
    overwritten: usize,
    skipped: usize,
}

/// One transition case: the chain it sees, the transition it asks for, and the
/// policy's answer.
struct Case {
    name: &'static str,
    parent: Option<Parent>,
    /// The child's height; a height more than one block above the parent's is a
    /// lineage gap.
    child_height: u64,
    /// The child's own hash; `None` states a number-only child anchor whose BAL
    /// request cannot be made at all.
    child_hash: Option<B256>,
    /// The parent hash from the child's header — the lineage input.
    parent_hash: B256,
    list: List,
    /// The relevance set, as address tags.
    relevance: Vec<u8>,
    /// Advance the child twice, observing the repeat.
    repeat: bool,
    expect: Expect,
}

/// Every identity a case's transition touches, in first-seen order — the read
/// set the two owners are compared over.
fn identities(case: &Case) -> Vec<(u8, u64)> {
    let mut identities = Vec::new();
    if let Some(parent) = &case.parent {
        identities.extend(parent.settled.iter().copied());
    }
    if let List::Decoded(writes) = &case.list {
        for &(tag, index, _) in writes {
            if !identities.contains(&(tag, index)) {
                identities.push((tag, index));
            }
        }
    }
    identities
}

/// The table: every transition the policy distinguishes, named by the behaviour
/// it pins.
#[expect(clippy::too_many_lines)] // one row per transition case, deliberately in one table
fn cases() -> Vec<Case> {
    let parent = || Parent {
        hash: Some(block_hash(0xa1)),
        settled: vec![(RELEVANT, 1), (OUTSIDE, 3)],
    };
    // Two writes to keys the parent carried (one from an address OUTSIDE the
    // relevance set, which relevance may never veto), one relevant new key, and
    // one write to an unknown key outside the set.
    let policy_list = || {
        List::Decoded(vec![
            (RELEVANT, 1, 111),
            (OUTSIDE, 3, 333),
            (RELEVANT, 2, 222),
            (OUTSIDE, 4, 444),
        ])
    };

    vec![
        Case {
            name: "a linked child carries the settled chain and applies the write policy",
            parent: Some(parent()),
            child_height: HEIGHT + 1,
            child_hash: Some(block_hash(0xb1)),
            parent_hash: block_hash(0xa1),
            list: policy_list(),
            relevance: vec![RELEVANT],
            repeat: false,
            expect: Expect {
                outcome: Expected::Carried(2),
                // The decoded list groups each account's slots, so the applied
                // order is the list's own: relevance never reorders a write.
                writes: vec![(RELEVANT, 1), (RELEVANT, 2), (OUTSIDE, 3)],
                overwritten: 2,
                skipped: 1,
            },
        },
        Case {
            name: "a linked child with an empty list carries the chain and writes nothing",
            parent: Some(parent()),
            child_height: HEIGHT + 1,
            child_hash: Some(block_hash(0xb1)),
            parent_hash: block_hash(0xa1),
            list: List::Decoded(Vec::new()),
            relevance: vec![RELEVANT],
            repeat: false,
            expect: Expect {
                outcome: Expected::Carried(2),
                writes: Vec::new(),
                overwritten: 0,
                skipped: 0,
            },
        },
        Case {
            name: "nothing installed leaves the child cold and seeds only relevant new writes",
            parent: None,
            child_height: HEIGHT + 1,
            child_hash: Some(block_hash(0xb1)),
            parent_hash: block_hash(0xa1),
            list: policy_list(),
            relevance: vec![RELEVANT],
            repeat: false,
            expect: Expect {
                outcome: Expected::Cold {
                    lineage: Some(CarryRefusal::NoParent),
                    bal: None,
                },
                writes: vec![(RELEVANT, 1), (RELEVANT, 2)],
                overwritten: 0,
                skipped: 2,
            },
        },
        Case {
            name: "a lineage gap leaves the child cold",
            parent: Some(parent()),
            child_height: HEIGHT + 2,
            child_hash: Some(block_hash(0xb2)),
            parent_hash: block_hash(0xa1),
            list: policy_list(),
            relevance: vec![RELEVANT],
            repeat: false,
            expect: Expect {
                outcome: Expected::Cold {
                    lineage: Some(CarryRefusal::NotConsecutive),
                    bal: None,
                },
                writes: vec![(RELEVANT, 1), (RELEVANT, 2)],
                overwritten: 0,
                skipped: 2,
            },
        },
        Case {
            name: "a number-only parent leaves the child cold rather than guessing lineage",
            parent: Some(Parent {
                hash: None,
                settled: vec![(RELEVANT, 1)],
            }),
            child_height: HEIGHT + 1,
            child_hash: Some(block_hash(0xb1)),
            parent_hash: block_hash(0xa1),
            list: policy_list(),
            relevance: vec![RELEVANT],
            repeat: false,
            expect: Expect {
                outcome: Expected::Cold {
                    lineage: Some(CarryRefusal::ParentHashUnknown),
                    bal: None,
                },
                writes: vec![(RELEVANT, 1), (RELEVANT, 2)],
                overwritten: 0,
                skipped: 2,
            },
        },
        Case {
            name: "a superseded parent hash leaves the child cold",
            parent: Some(parent()),
            child_height: HEIGHT + 1,
            child_hash: Some(block_hash(0xb1)),
            parent_hash: block_hash(0xcc),
            list: policy_list(),
            relevance: vec![RELEVANT],
            repeat: false,
            expect: Expect {
                outcome: Expected::Cold {
                    lineage: Some(CarryRefusal::ParentHashMismatch),
                    bal: None,
                },
                writes: vec![(RELEVANT, 1), (RELEVANT, 2)],
                overwritten: 0,
                skipped: 2,
            },
        },
        Case {
            name: "an unreadable child list leaves the linked child cold with no writes",
            parent: Some(parent()),
            child_height: HEIGHT + 1,
            child_hash: Some(block_hash(0xb1)),
            parent_hash: block_hash(0xa1),
            list: List::Absent,
            relevance: vec![RELEVANT],
            repeat: false,
            expect: Expect {
                outcome: Expected::Cold {
                    lineage: None,
                    bal: Some("transport"),
                },
                writes: Vec::new(),
                overwritten: 0,
                skipped: 0,
            },
        },
        Case {
            name: "an endpoint without the method leaves the linked child cold with no writes",
            parent: Some(parent()),
            child_height: HEIGHT + 1,
            child_hash: Some(block_hash(0xb1)),
            parent_hash: block_hash(0xa1),
            list: List::Unsupported,
            relevance: vec![RELEVANT],
            repeat: false,
            expect: Expect {
                outcome: Expected::Cold {
                    lineage: None,
                    bal: Some("unsupported"),
                },
                writes: Vec::new(),
                overwritten: 0,
                skipped: 0,
            },
        },
        Case {
            name: "a number-only child anchor leaves the linked child cold with no writes",
            parent: Some(parent()),
            child_height: HEIGHT + 1,
            child_hash: None,
            parent_hash: block_hash(0xa1),
            list: List::Unreachable,
            relevance: vec![RELEVANT],
            repeat: false,
            expect: Expect {
                outcome: Expected::Cold {
                    lineage: None,
                    bal: Some("no-anchor-hash"),
                },
                writes: Vec::new(),
                overwritten: 0,
                skipped: 0,
            },
        },
        Case {
            name: "a repeated advance at the child anchor is idempotent on both owners",
            parent: Some(parent()),
            child_height: HEIGHT + 1,
            child_hash: Some(block_hash(0xb1)),
            parent_hash: block_hash(0xa1),
            list: policy_list(),
            relevance: vec![RELEVANT],
            repeat: true,
            expect: Expect {
                outcome: Expected::AlreadyCurrent,
                writes: Vec::new(),
                overwritten: 0,
                skipped: 0,
            },
        },
    ]
}

/// One identity and its word on both owners — the control's first.
type ObservedValue = ((u8, u64), Result<U256, String>, Result<U256, String>);

/// What one case's transition answered on both owners.
struct Observed {
    control: CarryReport,
    delta: DeltaReport,
    /// Each touched identity's word on both owners, compared pairwise.
    values: Vec<ObservedValue>,
    /// The identity count each owner reports after the transition.
    control_len: usize,
    delta_len: usize,
}

/// Whether `outcome` is the case's expected transition.
fn is_expected(outcome: &CarryOutcome, expected: &Expected) -> bool {
    match (outcome, expected) {
        (CarryOutcome::AlreadyCurrent, Expected::AlreadyCurrent) => true,
        (CarryOutcome::Carried { carried_values }, Expected::Carried(count)) => {
            carried_values == count
        }
        (
            CarryOutcome::Cold { lineage, bal },
            Expected::Cold {
                lineage: expected_lineage,
                bal: expected_bal,
            },
        ) => lineage == expected_lineage && bal.as_ref().map(BalSkip::label) == *expected_bal,
        _ => false,
    }
}

/// The relevance list a case's transition is handed.
fn relevance(case: &Case) -> Vec<Address> {
    case.relevance.iter().copied().map(address).collect()
}

/// The chain truth both owners read through: the scripted parent values, the
/// child's post-block words, and the child's list.
fn script(case: &Case, stub: &ChainStub) {
    if let Some(parent) = &case.parent {
        // The parent's settled words differ from every child value, so a carried
        // answer and a freshly read one are never the same word.
        for &(tag, index) in &parent.settled {
            stub.serve_at(HEIGHT, address(tag), slot(index), 7);
        }
    }
    if let List::Decoded(writes) = &case.list {
        for &(tag, index, value) in writes {
            stub.serve_at(case.child_height, address(tag), slot(index), value);
        }
        if let Some(hash) = case.child_hash {
            let bytes: Vec<(Address, U256, U256)> = writes
                .iter()
                .map(|&(tag, index, value)| (address(tag), slot(index), U256::from(value)))
                .collect();
            stub.serve_bal_at(hash, bal_bytes(&bytes));
        }
    } else if matches!(case.list, List::Unsupported) {
        stub.set_bal_unsupported(true);
    }
}

/// Register every identity on the control and drain one round.
async fn read_control(hub: &ReadHub, identities: &[(u8, u64)]) -> Vec<Result<U256, String>> {
    let futures: Vec<_> = identities
        .iter()
        .map(|&(tag, index)| hub.read_storage(address(tag), slot(index)))
        .collect();
    hub.drain_round().await;
    let mut values = Vec::new();
    for read in futures {
        values.push(read.await.map_err(|error| error.to_string()));
    }
    values
}

/// Drive one case through both owners and collect everything they report.
async fn drive(case: &Case) -> Observed {
    let stub = ChainStub::serving_unscripted();
    let provider = stub.provider();
    script(case, &stub);

    let control = ReadHubCache::new(&provider);
    let delta = DeltaSnapshotCache::new(&provider);
    let identities = identities(case);

    if let Some(parent) = &case.parent {
        let anchor = match parent.hash {
            Some(hash) => stub.exact(HEIGHT, hash),
            None => ReadAnchor::unresolved(HEIGHT),
        };
        let control_parent = control.for_anchor(anchor);
        for value in read_control(&control_parent, &parent.settled).await {
            value.expect("the scripted parent answers its own settled word");
        }
        let delta_parent = delta.for_anchor(anchor);
        for &(tag, index) in &parent.settled {
            delta_parent
                .read_storage(address(tag), slot(index))
                .await
                .expect("the scripted parent answers its own settled word");
        }
    }

    let child = match case.child_hash {
        Some(hash) => stub.exact(case.child_height, hash),
        None => ReadAnchor::unresolved(case.child_height),
    };
    let relevance = relevance(case);

    let mut control_hub = None;
    let mut delta_hub = None;
    let mut control_report = None;
    let mut delta_report = None;
    let advances = if case.repeat { 2 } else { 1 };
    for _ in 0..advances {
        let (hub, report) = control
            .advance_bal(child, case.parent_hash, &relevance)
            .await;
        control_hub = Some(hub);
        control_report = Some(report);
        let (hub, report) = delta.advance_bal(child, case.parent_hash, &relevance).await;
        delta_hub = Some(hub);
        delta_report = Some(report);
    }
    let control_hub = control_hub.expect("every case advances once");
    let delta_hub = delta_hub.expect("every case advances once");

    // The identity counts BEFORE any read settles, so the comparison counts the
    // transition's own values only.
    let control_len = control_hub.memoized_slots();
    let delta_len = delta_hub.snapshot_len();

    let mut values = Vec::new();
    let control_values = read_control(&control_hub, &identities).await;
    for (&identity, control_value) in identities.iter().zip(control_values) {
        let (tag, index) = identity;
        let delta_value = delta_hub
            .read_storage(address(tag), slot(index))
            .await
            .map_err(|error| error.to_string());
        values.push((identity, control_value, delta_value));
    }

    Observed {
        control: control_report.expect("every case advances once"),
        delta: delta_report.expect("every case advances once"),
        values,
        control_len,
        delta_len,
    }
}

/// One table of transition cases, driven through both owners: the outcome, the
/// applied writes, both write counters, the identity count, and every resolved
/// word agree — and both agree with the policy's answer.
#[tokio::test]
async fn every_transition_case_answers_identically_through_both_snapshot_owners() {
    for case in cases() {
        let observed = drive(&case).await;
        let name = case.name;

        assert!(
            is_expected(&observed.control.outcome, &case.expect.outcome),
            "{name}: the control answered {:?}, the policy says otherwise",
            observed.control.outcome
        );
        assert!(
            is_expected(&observed.delta.outcome, &case.expect.outcome),
            "{name}: the delta chain answered {:?}, the policy says otherwise",
            observed.delta.outcome
        );
        assert_eq!(
            observed.control.outcome, observed.delta.outcome,
            "{name}: the two owners disagree on the outcome"
        );

        let expected_writes: Vec<(Address, U256)> = case
            .expect
            .writes
            .iter()
            .map(|&(tag, index)| (address(tag), slot(index)))
            .collect();
        assert_eq!(
            observed.control.writes, expected_writes,
            "{name}: the control applied the wrong writes"
        );
        assert_eq!(
            observed.delta.writes, expected_writes,
            "{name}: the delta chain applied the wrong writes"
        );

        assert_eq!(
            (
                observed.control.writes_overwritten,
                observed.control.writes_skipped
            ),
            (case.expect.overwritten, case.expect.skipped),
            "{name}: the control counted the writes wrong"
        );
        assert_eq!(
            (
                observed.delta.writes_overwritten,
                observed.delta.writes_skipped
            ),
            (case.expect.overwritten, case.expect.skipped),
            "{name}: the delta chain counted the writes wrong"
        );

        assert_eq!(
            observed.control_len, observed.delta_len,
            "{name}: the two owners hold different identity counts"
        );

        for (identity, control_value, delta_value) in &observed.values {
            assert_eq!(
                control_value, delta_value,
                "{name}: {identity:?} resolves differently on the two owners"
            );
        }
    }
}

/// The table is the acceptance surface: it must name every carry outcome the
/// policy distinguishes, so a new variant cannot arrive without a case through
/// both owners.
#[test]
fn the_table_covers_every_transition_the_policy_distinguishes() {
    let outcomes: Vec<Expected> = cases()
        .into_iter()
        .map(|case| case.expect.outcome)
        .collect();

    assert!(
        outcomes
            .iter()
            .any(|expected| matches!(expected, Expected::AlreadyCurrent)),
        "the table exercises a repeated advance"
    );
    assert!(
        outcomes
            .iter()
            .any(|expected| matches!(expected, Expected::Carried(_))),
        "the table exercises a carried child"
    );
    for lineage in [
        CarryRefusal::NoParent,
        CarryRefusal::NotConsecutive,
        CarryRefusal::ParentHashUnknown,
        CarryRefusal::ParentHashMismatch,
    ] {
        assert!(
            outcomes.iter().any(|expected| matches!(
                expected,
                Expected::Cold {
                    lineage: Some(held),
                    ..
                } if *held == lineage
            )),
            "the table exercises a cold child whose lineage is {lineage:?}"
        );
    }
    for bal in [
        None,
        Some("transport"),
        Some("unsupported"),
        Some("no-anchor-hash"),
    ] {
        assert!(
            outcomes.iter().any(
                |expected| matches!(expected, Expected::Cold { bal: held, .. } if *held == bal)
            ),
            "the table exercises a cold child whose list answers {bal:?}"
        );
    }
}

/// A repeated advance at an installed child repeats no BAL request on EITHER
/// owner: idempotence is decided before the fetch, and the second call answers
/// the installed handle.
#[tokio::test]
async fn a_repeated_advance_repeats_no_bal_request_on_either_owner() {
    let control_stub = ChainStub::serving_unscripted();
    let control_provider = control_stub.provider();
    control_stub.serve_at(HEIGHT, address(RELEVANT), slot(1), 7);
    control_stub.serve_bal_at(block_hash(0xb1), bal_bytes(&[]));
    let parent = block_hash(0xa1);
    let child = control_stub.exact(HEIGHT + 1, block_hash(0xb1));
    let control = ReadHubCache::new(&control_provider);
    let control_parent = control.for_anchor(control_stub.exact(HEIGHT, parent));
    let settled = read_control(&control_parent, &[(RELEVANT, 1)]).await;
    settled[0].as_ref().expect("the scripted parent answers");
    control_stub.clear();
    let (_, first) = control
        .advance_bal(child, parent, &[address(RELEVANT)])
        .await;
    let after_first = control_stub.bal_requests();
    let (_, repeat) = control
        .advance_bal(child, parent, &[address(RELEVANT)])
        .await;

    let delta_stub = ChainStub::serving_unscripted();
    let delta_provider = delta_stub.provider();
    delta_stub.serve_at(HEIGHT, address(RELEVANT), slot(1), 7);
    delta_stub.serve_bal_at(block_hash(0xb1), bal_bytes(&[]));
    let delta_child = delta_stub.exact(HEIGHT + 1, block_hash(0xb1));
    let delta = DeltaSnapshotCache::new(&delta_provider);
    let delta_parent = delta.for_anchor(delta_stub.exact(HEIGHT, parent));
    delta_parent
        .read_storage(address(RELEVANT), slot(1))
        .await
        .expect("the scripted parent answers");
    delta_stub.clear();
    let (_, delta_first) = delta
        .advance_bal(delta_child, parent, &[address(RELEVANT)])
        .await;
    let delta_after_first = delta_stub.bal_requests();
    let (_, delta_repeat) = delta
        .advance_bal(delta_child, parent, &[address(RELEVANT)])
        .await;

    assert_eq!(
        first.outcome,
        CarryOutcome::Carried { carried_values: 1 },
        "the first advance carries the parent's settled word"
    );
    assert_eq!(
        delta_first.outcome, first.outcome,
        "both owners carry the same chain"
    );
    assert_eq!(
        (after_first, delta_after_first),
        (1, 1),
        "the first advance fetches the list exactly once per owner"
    );
    assert_eq!(
        repeat.outcome,
        CarryOutcome::AlreadyCurrent,
        "the control repeats no transition"
    );
    assert_eq!(
        delta_repeat.outcome, repeat.outcome,
        "the delta chain repeats the same no-op"
    );
    assert_eq!(
        (control_stub.bal_requests(), delta_stub.bal_requests()),
        (after_first, delta_after_first),
        "a repeated advance fetches nothing on either owner"
    );
    assert!(
        repeat.writes.is_empty() && delta_repeat.writes.is_empty(),
        "a repeated advance applies no writes on either owner"
    );
}
