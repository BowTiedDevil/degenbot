//! Target-selection policy above the deployment registry (ADR-098 D4).
//!
//! A session may hold several heterogeneous execution deployments, and the
//! operator decides HOW a solved path chooses one. This module owns that choice
//! and the ordered walk it implies. It encodes nothing: every step of the walk
//! is the deployment's own [`degenbot_execution::ExecutionAdapter::encode`]
//! answer, so selection never grows a capability opinion beside the adapter's.
//!
//! # The two policies
//!
//! [`TargetSelection::FirstCompatible`] (the default) examines the registry in
//! order and binds a path to the FIRST deployment that accepts composition. A
//! deployment that declines for want of capability
//! ([`degenbot_execution::ComposeError::Unsupported`]) is the routine case: the
//! walk advances to the next target without failing or suppressing anything.
//! A typed capital-policy refusal
//! ([`degenbot_execution::ComposeError::InsolventZeroCapital`]) is the same
//! routine case — no target can lend a path the entry capital the policy
//! withholds — and the walk carries the deficit's data into the candidate's own
//! record. Every target declining is that path having no selected deployment, not
//! an error: each examined candidate keeps its own refusal, and the walk reports
//! ONE path-level fact ([`AllTargetsDeclined`]) so the remaining post-solve
//! waste is visible (ADR-107 D6/D9) without turning a session's deployment list
//! into registry standing.
//!
//! [`TargetSelection::AllTargets`] is the explicit fan-out: every registered
//! deployment is offered every path and each runs its own independent
//! candidate with its own outcome.
//!
//! # Composition decides, and it happens once
//!
//! The accepted [`degenbot_execution::TransactionRequest`] travels to
//! simulation on the candidate itself ([`PreparedEncoding`]), so an adapter's
//! `encode` callback runs exactly once per examined target — never once for
//! selection and again for simulation. A target the walk never reaches is never
//! composed at all.
//!
//! # What is NOT a capability decline
//!
//! Only a routine refusal — [`degenbot_execution::ComposeError::Unsupported`] or
//! the typed [`degenbot_execution::ComposeError::InsolventZeroCapital`] — advances
//! the walk. A
//! [`degenbot_execution::ComposeError::Encode`] failure is a primitive encoding
//! error: it is unrecoverable for that candidate, so it ends the walk instead of
//! being reclassified as "this target cannot" — another target would not make
//! the failure disappear, it would only hide it. A declared-interface violation
//! ([`degenbot_execution::ComposeError::Validation`]) is the same hard stop: the
//! adapter produced calldata its own declaration rejects, which is broken code
//! rather than a path the contract cannot handle (ADR-100 D5). A transaction
//! aimed away from the deployment's declared target is likewise that candidate's own refusal (the
//! simulation leaf records `target-mismatch`), and a revert, an unprofitable
//! result, or a failed assessment is a simulation verdict: the walk is over
//! before any of them ran, so none of them can select a later target.

use std::collections::HashMap;

use degenbot_execution::{
    CandidateId, ComposeError, DeclineClass, DeploymentId, TransactionRequest,
};

use crate::candidate::DispatchCandidate;
use crate::deployment::DeploymentRegistry;
use crate::simulator::compose_transaction;

/// How a solved path chooses the deployment that executes it.
///
/// The policy is an operator decision about ORDER and SELECTION, never about
/// encoding: which targets a path is offered to, and whether the first refusal
/// passes the path on. A session naming one deployment is unaffected either way
/// — the order holds one entry and both policies examine it.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Hash)]
pub enum TargetSelection {
    /// Ordered first-compatible: examine the registry in order and execute at
    /// the first deployment that accepts composition. The default.
    #[default]
    FirstCompatible,
    /// Explicit fan-out: every registered deployment is offered every path,
    /// each running an independent candidate and outcome.
    AllTargets,
}

impl TargetSelection {
    /// Every accepted spelling, in the order a refusal lists them.
    pub const NAMES: [&'static str; 2] = ["first_compatible", "all_targets"];

    /// This policy's operator-facing spelling (the configuration name).
    #[must_use]
    pub const fn name(self) -> &'static str {
        match self {
            Self::FirstCompatible => Self::NAMES[0],
            Self::AllTargets => Self::NAMES[1],
        }
    }

    /// Parse a policy from its spelling, or `None` when the name names no
    /// policy (a caller reports that loudly rather than defaulting).
    #[must_use]
    pub fn from_name(name: &str) -> Option<Self> {
        match name {
            "first_compatible" => Some(Self::FirstCompatible),
            "all_targets" => Some(Self::AllTargets),
            _ => None,
        }
    }
}

/// The Encode decision a candidate already carries, so a target the selection
/// walk examined is never composed a second time.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum PreparedEncoding {
    /// The deployment accepted composition: this is the exact transaction to
    /// simulate and, if it clears the policy, to submit.
    Accepted(TransactionRequest),
    /// The deployment declined for want of capability
    /// ([`degenbot_execution::ComposeError::Unsupported`]) — a routine refusal
    /// the walk advanced past.
    Declined(String),
    /// The deployment refused the path as **insolvent under the caller's capital
    /// policy** (`ComposeError::InsolventZeroCapital`) — likewise a routine
    /// refusal the walk advances past, but it keeps the deficit's typed data
    /// (`asset` / `required` / `available`) so the candidate's record, the probe
    /// report, and the operator wire can name the shortfall instead of a
    /// sentence.
    InsolventZeroCapital(degenbot_execution::ZeroCapitalDeficit),
    /// A primitive encoding step failed ([`degenbot_execution::ComposeError::Encode`]),
    /// or the produced transaction violated the interface its adapter declared
    /// ([`degenbot_execution::ComposeError::Validation`]): this candidate's own
    /// exception, and the end of the walk.
    Failed(String),
}

impl PreparedEncoding {
    /// Take the encoding a selection compose produced, keeping its outcome.
    #[must_use]
    fn from_compose_result(result: Result<TransactionRequest, ComposeError>) -> Self {
        match result {
            Ok(transaction) => Self::Accepted(transaction),
            Err(ComposeError::Unsupported(detail)) => Self::Declined(detail),
            // A typed capital-policy refusal is the same routine decline for the
            // WALK (another target cannot lend the path capital either), but its
            // deficit rides along as data rather than as a rendered sentence.
            Err(ComposeError::InsolventZeroCapital(deficit)) => Self::InsolventZeroCapital(deficit),
            Err(ComposeError::Encode(detail)) => Self::Failed(detail),
            // A declared-interface violation is that same verdict: the adapter's
            // own calldata contradicts its declaration, so the walk stops here
            // rather than offering the path to another target (ADR-100 D5).
            Err(ComposeError::Validation(violation)) => Self::Failed(violation.to_string()),
        }
    }

    /// Whether this encoding ends the walk: an accepted transaction selects the
    /// target, a hard error is that candidate's own unrecoverable verdict, and
    /// only a capability decline leaves the path looking for another target.
    #[must_use]
    const fn stops_walk(&self) -> bool {
        !matches!(self, Self::Declined(_) | Self::InsolventZeroCapital(_))
    }

    /// This target's routine refusal, if it is one: the class the path-level
    /// fact folds and the detail the structured log carries.
    #[must_use]
    fn decline(&self, deployment_id: DeploymentId) -> Option<TargetDecline> {
        let (class, detail) = match self {
            Self::Declined(detail) => (DeclineClass::Capability, detail.clone()),
            Self::InsolventZeroCapital(deficit) => {
                (DeclineClass::CapitalPolicy, deficit.to_string())
            }
            Self::Accepted(_) | Self::Failed(_) => return None,
        };
        Some(TargetDecline {
            deployment_id,
            class,
            detail,
        })
    }
}

/// One examined target's routine refusal, in walk order.
///
/// The path, deployment, and adapter detail stay here — record and log data for
/// an operator — while the metric carries only the folded
/// [`DeclineClass`](degenbot_execution::DeclineClass).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct TargetDecline {
    /// The deployment that refused the path.
    pub deployment_id: DeploymentId,
    /// How it refused.
    pub class: DeclineClass,
    /// The adapter's own words.
    pub detail: String,
}

/// One path whose ordered first-compatible walk examined EVERY target offered
/// to it and had every one of them decline routinely — the exhausted walk, and
/// the one case where a path ends with no selected deployment (ADR-107 D6).
///
/// ONE fact per path, whatever the target count: a path- or target-keyed value
/// never becomes a metric label, and each examined candidate still carries its
/// own [`PreparedEncoding`] record.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct AllTargetsDeclined {
    /// The path the walk covered.
    pub path_id: u64,
    /// The examined targets in walk order, each with its own refusal.
    pub declines: Vec<TargetDecline>,
}

impl AllTargetsDeclined {
    /// The targets the walk examined — the count this fact covers.
    #[must_use]
    pub fn declined_targets(&self) -> usize {
        self.declines.len()
    }

    /// The bounded class of the exhausted walk: `Capability` only when EVERY
    /// examined target wanted capability, so an insolvency never masquerades as
    /// capability exhaustion.
    #[must_use]
    pub fn class(&self) -> DeclineClass {
        if self
            .declines
            .iter()
            .all(|decline| decline.class == DeclineClass::Capability)
        {
            DeclineClass::Capability
        } else {
            DeclineClass::CapitalPolicy
        }
    }
}

/// What one first-compatible walk produced.
///
/// Generic over the entry it walked: the raw standalone candidates and the
/// pre-admitted transport entries travel the SAME walk, so a walk's product is
/// whatever that caller transported. `T` defaults to
/// [`DispatchCandidate`] — the raw entry's shape — so the spelling without a
/// parameter keeps naming it.
#[derive(Debug)]
pub struct SelectedCandidates<T = DispatchCandidate> {
    /// The examined candidates, each carrying its [`PreparedEncoding`], in path
    /// order and registry order within a path.
    pub examined: Vec<T>,
    /// The candidates the walk stopped short of: an earlier target accepted, or
    /// a hard encode error ended the walk. Never composed, never simulated, and
    /// they produce no record.
    pub retired: Vec<CandidateId>,
    /// The paths whose every offered target declined routinely, one fact each.
    /// A path with an accepted target, a hard failure, or a candidate the walk
    /// never examined is absent — its outcome belongs to the candidate.
    pub all_declined: Vec<AllTargetsDeclined>,
}

impl<T> Default for SelectedCandidates<T> {
    fn default() -> Self {
        Self {
            examined: Vec::new(),
            retired: Vec::new(),
            all_declined: Vec::new(),
        }
    }
}

/// What the walk needs from one candidate entry: the candidate it carries.
///
/// The walk is written once over this trait, so the raw standalone candidates
/// and the pre-admitted transport entries travel the SAME policy — a
/// pre-admitted entry hands the walk the very candidate it transported, so
/// nothing about the entry is recovered from an ID-keyed side table. The
/// interface lives beside the walk that requires it; [`crate::fanout`]
/// implements it for the entries it carries.
pub(crate) trait FanOutEntry: Sized {
    /// The candidate this entry carries.
    fn candidate(&self) -> &DispatchCandidate;
    /// The carried candidate, mutable for the walk's composed encoding.
    fn candidate_mut(&mut self) -> &mut DispatchCandidate;
}

/// Walk one batch's candidates in registry order, per path, and select the
/// first deployment each path's composition accepts.
///
/// `candidates` must name registered deployments only (the fan-out entries —
/// [`crate::dispatch_across_deployments`] and
/// [`crate::dispatch_admitted_across_deployments`] — validate that before
/// selecting);
/// a candidate that names an unregistered one is retired unexamined rather than
/// simulated against an identity the registry cannot describe.
///
/// A path is only ever examined at deployments the caller minted a candidate
/// for: an offer the assembly already dropped (a cap truncation, a payload-served
/// skip) is not re-derived here, because composition needs the solver's rows,
/// not just the path.
pub(crate) fn select_first_compatible<T: FanOutEntry>(
    candidates: Vec<T>,
    deployments: &DeploymentRegistry,
) -> SelectedCandidates<T> {
    // Registry position is the walk's order, so a candidate list minted
    // deployment-major or path-major selects identically.
    let positions: HashMap<DeploymentId, usize> = deployments
        .ids()
        .enumerate()
        .map(|(index, deployment_id)| (deployment_id, index))
        .collect();

    // Group by path, keeping first-appearance order (the solver's order): the
    // walk is independent per path and paths never influence each other.
    let mut order: Vec<u64> = Vec::new();
    let mut by_path: HashMap<u64, Vec<T>> = HashMap::new();
    for candidate in candidates {
        let path_id = candidate.candidate().candidate_id.path_id();
        by_path.entry(path_id).or_insert_with(|| {
            order.push(path_id);
            Vec::new()
        });
        if let Some(group) = by_path.get_mut(&path_id) {
            group.push(candidate);
        }
    }

    let mut selected = SelectedCandidates::default();
    for path_id in order {
        let Some(mut group) = by_path.remove(&path_id) else {
            continue;
        };
        // Registry order first; a path offered more than once at one
        // deployment keeps the caller's order, so the first accepting offer is
        // the one the path executes.
        group.sort_by_key(|candidate| {
            positions
                .get(&candidate.candidate().candidate_id.deployment_id())
                .copied()
                .unwrap_or(usize::MAX)
        });

        let mut walk = group.into_iter();
        let mut examined = 0usize;
        let mut declines: Vec<TargetDecline> = Vec::new();
        let mut decided = false;
        for mut candidate in walk.by_ref() {
            let deployment_id = candidate.candidate().candidate_id.deployment_id();
            let Some(deployment) = deployments.get(deployment_id) else {
                selected.retired.push(candidate.candidate().candidate_id);
                continue;
            };
            examined += 1;
            let prepared = PreparedEncoding::from_compose_result(compose_transaction(
                deployment,
                &candidate.candidate().to_simulate_path(),
            ));
            decided = prepared.stops_walk();
            declines.extend(prepared.decline(deployment_id));
            candidate.candidate_mut().prepared = Some(prepared);
            selected.examined.push(candidate);
            if decided {
                break;
            }
        }
        // The walk examined every target it was offered that the registry
        // could describe, and each refused routinely: the path's own fact,
        // never a per-target one. A retired unregistered row was never
        // examined, so it cannot withhold the fact.
        if !decided && examined > 0 && declines.len() == examined {
            selected
                .all_declined
                .push(AllTargetsDeclined { path_id, declines });
        }
        // Whatever the walk did not reach is retired: an accepted target ends
        // the path's walk, and so does a hard encode error.
        if decided {
            selected
                .retired
                .extend(walk.map(|candidate| candidate.candidate().candidate_id));
        }
    }

    selected
}

#[cfg(test)]
mod tests {
    use super::*;
    use alloy::primitives::Address;
    use degenbot_execution::{
        ComposerInputs, ExecutionAdapter, PathInfo, ProbeSpecs, TransactionRequest,
    };

    use crate::candidate::{DispatchCandidate, SolveStep};
    use crate::deployment::SimulationDeployment;

    struct DecliningAdapter;

    impl ExecutionAdapter for DecliningAdapter {
        fn encode(
            &self,
            _path: &PathInfo,
            _inputs: &ComposerInputs<'_>,
        ) -> Result<TransactionRequest, ComposeError> {
            Err(ComposeError::unsupported(
                "this target cannot compose the path",
            ))
        }

        fn probe_spec(&self) -> &ProbeSpecs {
            static NO_PROBES: ProbeSpecs = Vec::new();
            &NO_PROBES
        }
    }

    fn declining_deployment(id: DeploymentId) -> std::sync::Arc<SimulationDeployment> {
        std::sync::Arc::new(SimulationDeployment::new(
            id,
            std::sync::Arc::new(DecliningAdapter),
            Address::repeat_byte(0x11),
            Address::repeat_byte(0x22),
            1_000_000,
            None,
            None,
        ))
    }

    fn candidate(path_id: u64, deployment_id: DeploymentId) -> DispatchCandidate {
        DispatchCandidate {
            candidate_id: CandidateId::new(path_id, deployment_id),
            optimal_input: 1_000,
            engine_profit: 1,
            steps: Box::new([SolveStep {
                output: 1_000,
                consumed_input: 1_000,
                state_nonce: 0,
            }]),
            solve_block: 100,
            path_info: PathInfo::new(Vec::new()),
            prepared: None,
        }
    }

    /// A target the registry cannot describe is retired unexamined and cannot
    /// keep the examined target's routine decline from producing the
    /// path-level AllTargetsDeclined fact.
    #[test]
    #[expect(
        clippy::expect_used,
        reason = "the test registry holds one valid deployment"
    )]
    fn an_unregistered_target_does_not_withhold_all_targets_declined() {
        let registered = DeploymentId::new(1);
        let unregistered = DeploymentId::new(2);
        let registry =
            DeploymentRegistry::new(vec![declining_deployment(registered)]).expect("registry");
        let selected = select_first_compatible(
            vec![candidate(7, unregistered), candidate(7, registered)],
            &registry,
        );

        assert_eq!(
            selected.retired,
            vec![CandidateId::new(7, unregistered)],
            "the unregistered target is retired without composing"
        );
        assert_eq!(
            selected.examined.len(),
            1,
            "only the registered target was examined"
        );
        assert_eq!(
            selected.all_declined.len(),
            1,
            "the examined target declined, so the path records its exhausted-walk fact"
        );
        assert_eq!(selected.all_declined[0].path_id, 7);
        assert_eq!(selected.all_declined[0].declined_targets(), 1);
        assert_eq!(
            selected.all_declined[0].declines[0].deployment_id,
            registered
        );
    }
}
