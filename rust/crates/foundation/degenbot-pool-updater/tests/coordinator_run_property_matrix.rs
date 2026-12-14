//! The ADR-120 discovery-completeness predicate as an executable coverage claim.
//!
//! The predicate is two-sided: a run never reports `Complete` while a factory
//! candidate is outstanding, and `Complete` is reachable once none is. A
//! one-sided rule gets repaired toward its mirror image, so this matrix names
//! BOTH directions over every family and every scope case. Every cell is either
//! discharged by a named test in `coordinator_run_contract` or listed as pending
//! with a reason: a hole must be listed, not absent.
#![expect(clippy::unwrap_used)]

/// The acceptance suite the matrix claims coverage over.
const SUITE: &str = include_str!("coordinator_run_contract.rs");

#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord)]
enum Family {
    V2,
    V3,
    V4,
}

const ALL_FAMILIES: [Family; 3] = [Family::V2, Family::V3, Family::V4];

/// `P1` and `P2` are the two directions of the predicate; `P3` and `P4` are the
/// scope claims the reconciliation itself rests on.
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord)]
enum Property {
    /// Safety: never complete while `outstanding > 0`.
    P1NeverEager,
    /// Liveness: complete is reachable when `outstanding == 0`.
    P2NeverStrict,
    /// Scope: `reported` counts only addresses in this exchange's own scope.
    P3Scope,
    /// Overshoot: a row outside the census is recorded, never silently reconciled.
    P4Overshoot,
}

const ALL_PROPERTIES: [Property; 4] = [
    Property::P1NeverEager,
    Property::P2NeverStrict,
    Property::P3Scope,
    Property::P4Overshoot,
];

#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord)]
enum ScopeCase {
    /// No exchange row and no live pool: a first run must discover, not complete.
    EmptyRegistry,
    /// A creation older than the discovery lookback window.
    OutsideWindow,
    /// A node that refuses the creation range.
    RefusedRange,
    /// A creation at block 0.
    AtGenesis,
    /// Two candidates listed, one delivered.
    PartialDiscovery,
    /// A creation from an emitter outside the exchange's declared scope.
    ForeignEmitterRow,
    /// Two exchange ids sharing one factory.
    SharedFactory,
    /// A candidate the factory lists that has no committed row.
    RowLessCandidate,
    /// Every candidate discovered and converged.
    FullyReconciled,
    /// A factory that genuinely lists nothing.
    EmptyFactory,
    /// Two exchange ids over one factory, both reconciled.
    SharedFactoryBothReconciled,
    /// A node that silently serves a truncated range. Permanent: see `PENDING`.
    SilentlyTruncatedRange,
}

fn cases_for(property: Property) -> &'static [ScopeCase] {
    use Property::{P1NeverEager, P2NeverStrict, P3Scope, P4Overshoot};
    use ScopeCase::{
        AtGenesis, EmptyFactory, EmptyRegistry, ForeignEmitterRow, FullyReconciled, OutsideWindow,
        PartialDiscovery, RefusedRange, RowLessCandidate, SharedFactory,
        SharedFactoryBothReconciled, SilentlyTruncatedRange,
    };
    match property {
        P1NeverEager => &[
            EmptyRegistry,
            OutsideWindow,
            RefusedRange,
            AtGenesis,
            PartialDiscovery,
            SharedFactory,
            RowLessCandidate,
            SilentlyTruncatedRange,
        ],
        P2NeverStrict => &[FullyReconciled, EmptyFactory, SharedFactoryBothReconciled],
        P3Scope => &[SharedFactory, SharedFactoryBothReconciled],
        P4Overshoot => &[ForeignEmitterRow],
    }
}

/// A cell the matrix claims, paired with the test that discharges it.
type Discharged = (Family, Property, ScopeCase, &'static str);

const V2: Family = Family::V2;
const V3: Family = Family::V3;
const V4: Family = Family::V4;
const P1: Property = Property::P1NeverEager;
const P2: Property = Property::P2NeverStrict;
const P3: Property = Property::P3Scope;
const P4: Property = Property::P4Overshoot;

/// Cells discharged by a test in `coordinator_run_contract`.
const DISCHARGED: &[Discharged] = &[
    // P1 - empty registry / empty live set
    (
        V2,
        P1,
        ScopeCase::EmptyRegistry,
        "an_empty_exchange_discovers_its_first_pool_instead_of_reporting_complete",
    ),
    (
        V3,
        P1,
        ScopeCase::EmptyRegistry,
        "an_empty_v3_exchange_discovers_its_first_pool",
    ),
    (
        V4,
        P1,
        ScopeCase::EmptyRegistry,
        "an_empty_v4_exchange_discovers_its_first_managed_pool",
    ),
    // P1 - creation outside the lookback window
    (
        V2,
        P1,
        ScopeCase::OutsideWindow,
        "an_out_of_window_creation_is_not_reported_complete",
    ),
    (
        V4,
        P1,
        ScopeCase::OutsideWindow,
        "an_out_of_window_v4_creation_is_not_reported_complete",
    ),
    // P1 - refused range
    (
        V2,
        P1,
        ScopeCase::RefusedRange,
        "an_unavailable_creation_range_is_not_reported_complete",
    ),
    (
        V4,
        P1,
        ScopeCase::RefusedRange,
        "an_unavailable_creation_range_is_not_reported_complete_for_v4",
    ),
    // P1 - creation at genesis, family-uniform
    (
        V2,
        P1,
        ScopeCase::AtGenesis,
        "a_genesis_creation_is_discovered_for_every_family",
    ),
    (
        V3,
        P1,
        ScopeCase::AtGenesis,
        "a_genesis_creation_is_discovered_for_every_family",
    ),
    (
        V4,
        P1,
        ScopeCase::AtGenesis,
        "a_genesis_creation_is_discovered_for_every_family",
    ),
    // P1 - partial discovery, family-uniform
    (
        V2,
        P1,
        ScopeCase::PartialDiscovery,
        "a_partially_discovered_candidate_set_is_never_complete",
    ),
    (
        V3,
        P1,
        ScopeCase::PartialDiscovery,
        "a_partially_discovered_candidate_set_is_never_complete",
    ),
    (
        V4,
        P1,
        ScopeCase::PartialDiscovery,
        "a_partially_discovered_candidate_set_is_never_complete",
    ),
    // P1 - a row-less candidate the factory lists
    (
        V2,
        P1,
        ScopeCase::RowLessCandidate,
        "an_unregistered_candidate_still_reports_incomplete",
    ),
    // P2 - fully reconciled
    (
        V2,
        P2,
        ScopeCase::FullyReconciled,
        "a_fully_reconciled_candidate_set_completes",
    ),
    (
        V3,
        P2,
        ScopeCase::FullyReconciled,
        "a_v3_run_covers_the_family_and_pins_its_tick_map_read",
    ),
    (
        V4,
        P2,
        ScopeCase::FullyReconciled,
        "a_v4_run_covers_the_family_and_commits_its_managed_pool",
    ),
    // P2 - genuinely empty factory
    (
        V2,
        P2,
        ScopeCase::EmptyFactory,
        "an_empty_factory_is_still_legitimately_complete",
    ),
    // P2 - shared factory, both reconciled
    (
        V2,
        P2,
        ScopeCase::SharedFactoryBothReconciled,
        "a_shared_factory_does_not_leave_an_exchange_incomplete",
    ),
    // P3 - a shared factory neither inflates nor deflates the other exchange
    (
        V2,
        P3,
        ScopeCase::SharedFactory,
        "a_shared_factory_does_not_leave_an_exchange_incomplete",
    ),
    (
        V2,
        P3,
        ScopeCase::SharedFactoryBothReconciled,
        "a_shared_factory_does_not_leave_an_exchange_incomplete",
    ),
    // P4 - an out-of-scope creation does not enter the census
    (
        V2,
        P4,
        ScopeCase::ForeignEmitterRow,
        "a_foreign_emitter_creation_cannot_inflate_the_store",
    ),
    (
        V4,
        P4,
        ScopeCase::ForeignEmitterRow,
        "a_foreign_emitter_creation_cannot_inflate_the_store",
    ),
];

/// A cell the matrix does NOT claim, with the reason it is open. `permanent`
/// marks a cell no test can close, so it is never "fixed" by claiming coverage.
type Pending = (Family, Property, ScopeCase, &'static str, bool);

const PENDING: &[Pending] = &[
    // V3 shares the V2 discovery interval logic but no test pins these cases.
    (V3, P1, ScopeCase::OutsideWindow, "no V3 out-of-window case", false),
    (V3, P1, ScopeCase::RefusedRange, "no V3 refused-range case", false),
    (V3, P1, ScopeCase::RowLessCandidate, "no V3 row-less candidate case", false),
    (V3, P1, ScopeCase::SharedFactory, "no V3 shared-factory case", false),
    (V3, P2, ScopeCase::EmptyFactory, "no V3 empty-factory case", false),
    (V3, P2, ScopeCase::SharedFactoryBothReconciled, "no V3 shared-factory case", false),
    (V3, P3, ScopeCase::SharedFactory, "V3 shared scope never exercised", false),
    (V3, P3, ScopeCase::SharedFactoryBothReconciled, "V3 shared scope never exercised", false),
    (V3, P4, ScopeCase::ForeignEmitterRow, "no V3 foreign-emitter case", false),
    (V4, P2, ScopeCase::EmptyFactory, "no V4 empty-factory case", false),
    (V2, P1, ScopeCase::SharedFactory, "the shared-factory case asserts completion, not refusal", false),
    // V4 enumerates no factory, so factory-scoped candidates do not exist for it.
    (V4, P1, ScopeCase::SharedFactory, "ADR-120 limit 4: V4 exposes no factory enumeration, so SharedFactory does not exist for V4", true),
    (V4, P1, ScopeCase::RowLessCandidate, "ADR-120 limit 4: V4 exposes no factory enumeration, so RowLessCandidate does not exist for V4", true),
    (V4, P2, ScopeCase::SharedFactoryBothReconciled, "ADR-120 limit 4: V4 exposes no factory enumeration, so SharedFactoryBothReconciled does not exist for V4", true),
    (V4, P3, ScopeCase::SharedFactory, "ADR-120 limit 4: V4 exposes no factory enumeration, so SharedFactory does not exist for V4", true),
    (V4, P3, ScopeCase::SharedFactoryBothReconciled, "ADR-120 limit 4: V4 exposes no factory enumeration, so SharedFactoryBothReconciled does not exist for V4", true),
    // ADR-120 "Known limits" 1: only explicit refusals are observable.
    (V2, P1, ScopeCase::SilentlyTruncatedRange, "ADR-120 limit 1: a node that silently serves a truncated range cannot be detected here; only explicit refusals are caught", true),
    (V3, P1, ScopeCase::SilentlyTruncatedRange, "ADR-120 limit 1: a node that silently serves a truncated range cannot be detected here; only explicit refusals are caught", true),
    (V4, P1, ScopeCase::SilentlyTruncatedRange, "ADR-120 limit 1: a node that silently serves a truncated range cannot be detected here; only explicit refusals are caught", true),
];

/// Every cell the matrix names, in a canonical order.
fn matrix() -> Vec<(Family, Property, ScopeCase)> {
    let mut cells = Vec::new();
    for family in ALL_FAMILIES {
        for property in ALL_PROPERTIES {
            for case in cases_for(property) {
                cells.push((family, property, *case));
            }
        }
    }
    cells
}

fn discharged_cells() -> Vec<(Family, Property, ScopeCase)> {
    DISCHARGED
        .iter()
        .map(|(family, property, case, _)| (*family, *property, *case))
        .collect()
}

fn pending_cells() -> Vec<(Family, Property, ScopeCase)> {
    PENDING
        .iter()
        .map(|(family, property, case, _, _)| (*family, *property, *case))
        .collect()
}

/// Every named cell is either discharged by a test or listed as pending.
#[test]
fn every_cell_is_discharged_or_listed_pending() {
    let discharged = discharged_cells();
    let pending = pending_cells();
    let uncovered: Vec<_> = matrix()
        .into_iter()
        .filter(|cell| !discharged.contains(cell) && !pending.contains(cell))
        .collect();
    assert!(
        uncovered.is_empty(),
        "every matrix cell must be discharged or listed as pending; unlisted: {uncovered:?}"
    );
}

/// A cell is never claimed twice, so the complement is exact.
#[test]
fn no_cell_is_both_discharged_and_pending() {
    let discharged = discharged_cells();
    let overlap: Vec<_> = pending_cells()
        .into_iter()
        .filter(|cell| discharged.contains(cell))
        .collect();
    assert!(
        overlap.is_empty(),
        "a cell cannot be both discharged and pending: {overlap:?}"
    );
}

/// No claimed cell sits outside the matrix a property admits.
#[test]
fn claims_stay_inside_their_property_scope() {
    for cell in discharged_cells().into_iter().chain(pending_cells()) {
        let (_, property, case) = cell;
        assert!(
            cases_for(property).contains(&case),
            "{case:?} is not a case of {property:?}"
        );
    }
}

/// A claim that no test backs is a lie, so every named test must exist.
#[test]
fn every_discharged_cell_names_a_test_that_exists() {
    for (family, property, case, test) in DISCHARGED {
        let marker = format!("fn {test}(");
        assert!(
            SUITE.contains(&marker),
            "{family:?}/{property:?}/{case:?} is discharged by `{test}`, which is not a test in the suite"
        );
    }
}

/// Both directions are discharged for every family, so neither can be silently
/// dropped in favour of the other.
#[test]
fn both_directions_are_discharged_for_every_family() {
    let discharged = discharged_cells();
    for family in ALL_FAMILIES {
        for property in [P1, P2] {
            assert!(
                discharged
                    .iter()
                    .any(|(f, p, _)| *f == family && *p == property),
                "{family:?} discharges no {property:?} cell"
            );
        }
    }
}

/// The literal a `ScopeCase` is bound by in the ADR, so the check reads the
/// variant's own name rather than borrowing a family name out of a reason.
const fn case_name(case: ScopeCase) -> &'static str {
    match case {
        ScopeCase::EmptyRegistry => "EmptyRegistry",
        ScopeCase::OutsideWindow => "OutsideWindow",
        ScopeCase::RefusedRange => "RefusedRange",
        ScopeCase::AtGenesis => "AtGenesis",
        ScopeCase::PartialDiscovery => "PartialDiscovery",
        ScopeCase::ForeignEmitterRow => "ForeignEmitterRow",
        ScopeCase::SharedFactory => "SharedFactory",
        ScopeCase::RowLessCandidate => "RowLessCandidate",
        ScopeCase::FullyReconciled => "FullyReconciled",
        ScopeCase::EmptyFactory => "EmptyFactory",
        ScopeCase::SharedFactoryBothReconciled => "SharedFactoryBothReconciled",
        ScopeCase::SilentlyTruncatedRange => "truncated",
    }
}

/// The ADR-120 section a `permanent` flag must rest on.
fn adr_known_limits() -> &'static str {
    let adr = include_str!("../../../../../docs/adr/ADR-120-discovery-completeness-predicate.md");
    let Some(start) = adr.find("## Known limits") else {
        // No section means no justification exists, so every permanent cell fails.
        return "";
    };
    let section = &adr[start..];
    let end = section.find("## Historical").unwrap_or(section.len());
    &section[..end]
}

/// A permanent cell is accepted only when the ADR's own limits name its scope
/// case. A reason that merely mentions a family is not a justification: the ADR
/// has to say it, or the cell is an undocumented claim wearing a `permanent` flag.
fn permanent_is_documented(case: ScopeCase, reason: &str) -> bool {
    if reason.trim().is_empty() {
        return false;
    }
    names_case(adr_known_limits(), case_name(case))
}

/// Whether `haystack` names `name` as a whole token. A longer variant that merely
/// begins with `name` is not evidence for it: SharedFactoryBothReconciled must not
/// justify SharedFactory, or the oracle stops discriminating when a longer variant
/// is added.
fn names_case(haystack: &str, name: &str) -> bool {
    let hay = haystack.to_ascii_lowercase();
    let needle = name.to_ascii_lowercase();
    let mut from = 0;
    while let Some(found) = hay[from..].find(&needle) {
        let start = from + found;
        let end = start + needle.len();
        let left_free = hay[..start]
            .chars()
            .next_back()
            .is_none_or(|c| !c.is_alphanumeric());
        let right_free = hay[end..]
            .chars()
            .next()
            .is_none_or(|c| !c.is_alphanumeric());
        if left_free && right_free {
            return true;
        }
        from = start + 1;
    }
    false
}

/// The production audit both tests drive, so the predicate is exercised through
/// the same entry point the suite uses.
fn audit_permanent(entries: &[Pending]) -> Result<(), String> {
    let mut undocumented = Vec::new();
    for (family, property, case, reason, permanent) in entries {
        if !permanent {
            continue;
        }
        if !permanent_is_documented(*case, reason) {
            undocumented.push(format!(
                "{family:?}/{property:?}/{case:?}: the ADR's Known limits never name `{}`",
                case_name(*case)
            ));
        }
    }
    if undocumented.is_empty() {
        Ok(())
    } else {
        Err(undocumented.join("; "))
    }
}

/// Pending cells are open work, except the ones the ADR documents as unobservable.
#[test]
fn only_the_adr_documented_cells_are_pending_permanently() {
    let verdict = audit_permanent(PENDING);
    assert!(
        verdict.is_ok(),
        "permanent cells must be justified by ADR-120's Known limits: {}",
        verdict.unwrap_err()
    );
}

/// The oracle can actually fail: an entry justified only by a family name, or by
/// a scope case the ADR never names, is rejected.
#[test]
fn an_undocumented_permanent_entry_is_rejected() {
    let fabricated: &[Pending] = &[(
        V4,
        P2,
        ScopeCase::EmptyFactory,
        "V4 has no factory enumeration",
        true,
    )];
    let verdict = audit_permanent(fabricated);
    assert!(
        verdict.is_err(),
        "a permanent entry whose justification only names a family must be rejected"
    );
    assert!(
        verdict.unwrap_err().contains("EmptyFactory"),
        "the rejection must name the unsupported scope case"
    );

    let unstated: &[Pending] = &[(V2, P1, ScopeCase::EmptyRegistry, "  ", true)];
    assert!(
        audit_permanent(unstated).is_err(),
        "a permanent entry with no stated reason must be rejected"
    );

    let admitted: &[Pending] = &[(
        V2,
        P1,
        ScopeCase::SilentlyTruncatedRange,
        "ADR-120 limit 1: only explicit refusals are caught",
        true,
    )];
    assert!(
        audit_permanent(admitted).is_ok(),
        "the ADR-documented truncation limit must be accepted"
    );
}

/// A scope case is justified only by its OWN name, never by a superstring: a
/// longer variant that starts with a shorter one must not lend it evidence.
#[test]
fn a_case_is_not_justified_by_a_superstring() {
    assert!(!names_case(
        "only sharedfactorybothreconciled here",
        "SharedFactory"
    ));
    assert!(names_case(
        "sharedfactory and sharedfactorybothreconciled",
        "SharedFactory"
    ));
    assert!(names_case(
        "sharedfactorybothreconciled",
        "SharedFactoryBothReconciled"
    ));
    assert!(!names_case("rowlesscandidatex", "RowLessCandidate"));

    // The real ADR must justify each V4 cell by its own literal, not a neighbour's.
    let limits = adr_known_limits();
    for case in [
        ScopeCase::SharedFactory,
        ScopeCase::SharedFactoryBothReconciled,
        ScopeCase::RowLessCandidate,
    ] {
        assert!(
            names_case(limits, case_name(case)),
            "ADR-120 must name {case:?} itself, not only a longer variant of it"
        );
    }
}

/// The ADR limits the matrix defers to are still stated where the predicate lives.
#[test]
fn the_adr_known_limits_are_named_in_the_matrix() {
    let named = PENDING
        .iter()
        .any(|(.., reason, _)| reason.contains("limit 1"));
    assert!(named, "ADR-120 limit 1 must be named as a permanent cell");
    let limits =
        include_str!("../../../../../docs/adr/ADR-120-discovery-completeness-predicate.md");
    for clause in ["truncated", "row-less", "scanned interval"] {
        assert!(
            limits.contains(clause),
            "ADR-120 must keep naming the `{clause}` limit the matrix defers to"
        );
    }
}
