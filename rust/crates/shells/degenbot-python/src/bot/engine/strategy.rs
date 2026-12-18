//! Strategy-host operator verbs on `PyArbEngine`.
//!
//! The engine boot attaches to a host-minted hub and
//! registers the backrun lane's spawn factory; the engine's start flow boots
//! the enabled drivers and supervises their lane boundaries. These are the
//! operator's runtime verbs over the host's driver FSM. The Python surface is
//! deliberately thin — every decision (admission, configured-ness, the
//! transition table, tombstone semantics) lives in the Rust host, and this
//! module only translates calls and maps typed refusals onto typed Python
//! exceptions.

use super::{Arc, PyArbEngine, StrategyHostError, UnconfiguredStrategyError, UnknownStrategyError};
use crate::prelude::*;

use degenbot_bot::bot_core::{
    EngineSession, FacetBoot, FacetLoop, HeadTriggerComposer, HostedArmBoot, HostedArmFeed,
    HostedBoot, SessionBootError, SessionConstruction,
};
use degenbot_bot::strategy_host::{FacetStatus, HeadReconciler, HostError, StrategyHost};
use degenbot_substrate::driver_spawn::LaneNamespace;
use degenbot_substrate::nonce::{HoldWindow, LanePolicy, NonceAuthority, NonceLane, StrategyId};

/// The lane policy a registered strategy is minted with: the process-default
/// hold window under the strategy's own census label.
///
/// The window is a per-lane parameter so an arm can price a held slot-minute
/// for itself; every registered strategy gets the default window, and the
/// label comes from the closed `StrategyName` vocabulary rather than from the
/// registered string, so the census value set stays compile-time.
fn lane_policy(name: degenbot_strategy::StrategyName) -> LanePolicy {
    LanePolicy::new(HoldWindow::DEFAULT, name.as_str())
}

/// Test-only boot inputs scoped to the calling test thread: an engine boot
/// reads these instead of the process environment or the process-wide config
/// holder, so parallel tests in one process never share one config or DB path.
#[cfg(test)]
#[derive(Clone)]
pub(crate) struct TestBootInputs {
    pub(crate) config: Arc<degenbot_config::schema::BotConfig>,
    pub(crate) loaded: degenbot_config::LoadedConfig,
    pub(crate) installed: bool,
}

#[cfg(test)]
thread_local! {
    static TEST_BOOT_INPUTS: std::cell::RefCell<Option<TestBootInputs>> =
        const { std::cell::RefCell::new(None) };
}

#[cfg(test)]
pub(crate) struct TestBootGuard(());

#[cfg(test)]
impl Drop for TestBootGuard {
    fn drop(&mut self) {
        TEST_BOOT_INPUTS.with(|slot| {
            *slot.borrow_mut() = None;
        });
    }
}

#[cfg(test)]
fn test_boot_inputs() -> Option<TestBootInputs> {
    TEST_BOOT_INPUTS.with(|slot| slot.borrow().clone())
}

#[cfg(test)]
pub(crate) fn install_test_boot_inputs(
    config: Arc<degenbot_config::schema::BotConfig>,
    loaded: degenbot_config::LoadedConfig,
    installed: bool,
) -> TestBootGuard {
    TEST_BOOT_INPUTS.with(|slot| {
        *slot.borrow_mut() = Some(TestBootInputs {
            config,
            loaded,
            installed,
        });
    });
    TestBootGuard(())
}

/// The config snapshot this boot uses: the thread's test input when present,
/// else the process holder.
pub(crate) fn boot_config_arc() -> Arc<degenbot_config::schema::BotConfig> {
    #[cfg(test)]
    if let Some(inputs) = test_boot_inputs() {
        return inputs.config;
    }
    degenbot_config::holder::config_arc().clone()
}

/// The loaded layers this boot reads: the test input when present, else the
/// process loader.
#[cfg(feature = "submission")]
fn boot_loaded_layers() -> Result<degenbot_config::LoadedConfig, degenbot_config::ConfigError> {
    #[cfg(test)]
    if let Some(inputs) = test_boot_inputs() {
        return Ok(inputs.loaded);
    }
    degenbot_config::load_process_config()
}

/// Whether a real boot installed the process config (the state-root gate).
fn boot_config_installed() -> bool {
    #[cfg(test)]
    if let Some(inputs) = test_boot_inputs() {
        return inputs.installed;
    }
    degenbot_config::holder::installed()
}

#[cfg(feature = "submission")]
use degenbot_bot::hosted_sources::{HeadTrigger, HostedHeadClock};
#[cfg(feature = "submission")]
use degenbot_rpc::pending_tx_stream::PendingTxFeedConfig;
#[cfg(feature = "submission")]
use degenbot_submission::head_reconciliation::{
    AlloyChainNonceRead, HeadLanes, HeadReconciliation,
};

/// The submission-ledger lane one hosted strategy stamps through.
#[cfg(feature = "submission")]
type HostedLane = Arc<NonceLane<degenbot_submission::SubmissionLedger>>;

/// One hosted backrun arm's lane, keyed by the ecosystem that boots it.
#[cfg(feature = "submission")]
type BackrunLanes = Vec<(
    StrategyId,
    degenbot_strategy::backrun_driver::BackrunEcosystem,
    HostedLane,
)>;

/// The Python-facing name of a driver's FSM state.
fn state_name(state: degenbot_bot::strategy_host::DriverPose) -> &'static str {
    use degenbot_bot::strategy_host::DriverPose;
    match state {
        DriverPose::Registered => "registered",
        DriverPose::Enabled => "enabled",
        DriverPose::Running => "running",
        DriverPose::Stopped => "stopped",
        DriverPose::Halted => "halted",
        DriverPose::Disabled => "disabled",
    }
}

/// Map a host refusal onto the typed Python exception family.
pub(crate) fn map_host_error(error: HostError) -> pyo3::PyErr {
    match error {
        HostError::UnknownStrategy(id) => UnknownStrategyError::new_err(format!(
            "unknown strategy \"{id}\": the host has no registered driver with that name"
        )),
        HostError::UnconfiguredStrategy(id) => UnconfiguredStrategyError::new_err(format!(
            "strategy \"{id}\" is unconfigured: no facet with its required keys was booted"
        )),
        other => StrategyHostError::new_err(other.to_string()),
    }
}

/// Map a session-boot refusal onto the typed Python exception family: a hosted
/// source that cannot start is a runtime failure the caller settles by dropping
/// the engine, while a host refusal keeps its own mapping.
pub(crate) fn map_session_boot_error(error: SessionBootError) -> pyo3::PyErr {
    match error {
        SessionBootError::Hosted(cause) => pyo3::exceptions::PyRuntimeError::new_err(format!(
            "hosted sources failed to start: {cause}"
        )),
        // A refused start transition (in flight, after a failed launch, or after
        // teardown) is the same runtime failure the caller settles by dropping
        // the engine, and a stream handed out twice is a miswired boot: both are
        // runtime errors, never a silent success.
        SessionBootError::HostedStart(cause) => pyo3::exceptions::PyRuntimeError::new_err(format!(
            "hosted sources failed to start: {cause}"
        )),
        SessionBootError::Stream(cause) => {
            pyo3::exceptions::PyRuntimeError::new_err(format!("hosted sources miswired: {cause}"))
        }
        SessionBootError::Host(cause) => map_host_error(cause),
        SessionBootError::DriverAssembly(cause) => {
            pyo3::exceptions::PyRuntimeError::new_err(format!("driver assembly failed: {cause}"))
        }
    }
}

/// The cockpit session-phase table, exposed so the Python `_Phase` translates
/// the host's verdict instead of authoring legality.
///
/// `current` is one of `new`/`started`/`running`/`closed`; `operation` is one
/// of `start`/`run`/`query`/`shutdown`. Returns the next phase name, or `None`
/// when the host refuses the move. The Python `_Phase` maps `None` onto its
/// `PhaseError`.
///
/// # Errors
///
/// `ValueError` for a phase or operation the host table does not name.
#[pyfunction]
pub(crate) fn session_phase_next(current: &str, operation: &str) -> PyResult<Option<&'static str>> {
    use degenbot_bot::strategy_host::SessionPhase;

    let phase = match current {
        "new" => SessionPhase::New,
        "started" => SessionPhase::Started,
        "running" => SessionPhase::Running,
        "closed" => SessionPhase::Closed,
        other => {
            return Err(pyo3::exceptions::PyValueError::new_err(format!(
                "unknown cockpit session phase {other:?}"
            )));
        }
    };

    let next = match operation {
        "start" => phase.on_start(),
        "run" => phase.on_run(),
        "query" => phase.on_query(),
        "shutdown" => Ok(phase.on_shutdown()),
        other => {
            return Err(pyo3::exceptions::PyValueError::new_err(format!(
                "unknown cockpit session operation {other:?}"
            )));
        }
    };
    Ok(next.ok().map(SessionPhase::as_str))
}

/// Resolve the strategy-owned boot product for one engine construction.
///
/// `boot_session` calls this once per engine, so each engine's hosted fleet gets
/// its own DB-backed registry and node join rather than sharing one resolution
/// across the process. This binding only resolves and routes the product — it
/// does not choose a registry, reopen a DB, or author a boot policy.
#[cfg(feature = "submission")]
fn backrun_boot_resources(
    config: Arc<degenbot_config::schema::BotConfig>,
) -> PyResult<degenbot_strategy::backrun_driver::BackrunBootResources> {
    // The boot is ONE record scope in the driver's log bridge: every record it
    // emits is written before this call returns, so a boot that finishes (or
    // whose test finishes) can never land its log lines in a later capture. The
    // bridge owns the mechanism; the boot owns the boundary.
    crate::python_log_layer::log_scope(|| backrun_boot_resolution(config))
}

/// The refusal for a configured-but-unreadable config layer: the loader only
/// fails on a configured layer, so the boot refuses instead of shipping a
/// disabled hosted lane that looks deliberately unconfigured.
#[cfg(feature = "submission")]
fn config_unresolved_error(error: &dyn std::fmt::Display) -> pyo3::PyErr {
    pyo3::exceptions::PyRuntimeError::new_err(format!(
        "operator config layers could not be loaded: {error}"
    ))
}

/// Resolve the boot product for `backrun_boot_resources`'s record scope.
#[cfg(feature = "submission")]
fn backrun_boot_resolution(
    config: Arc<degenbot_config::schema::BotConfig>,
) -> PyResult<degenbot_strategy::backrun_driver::BackrunBootResources> {
    // The four layers this process booted with, so the database path is the
    // same value the console and a pure-Rust consumer resolve (ADR-062 D7).
    let loaded = match boot_loaded_layers() {
        Ok(loaded) => loaded,
        Err(error) => {
            tracing::error!(
                %error,
                "config layers unresolved - hosted backrun boot refused"
            );
            return Err(config_unresolved_error(&error));
        }
    };
    let db_path = degenbot_config::resolve_database_path(&loaded, None).value;
    // The same loaded layers the database path came from: the join resolves
    // the session chain once and carries it to the connector index and the
    // head feed, so a hosted backrun lane cannot run against a chain its
    // operator never named. The capability is the host's transport decision:
    // this host lets the resolved endpoint name its own scheme, so an
    // `ipc://` entry in the operator file reaches the hosted driver.
    let capability = Arc::new(degenbot_strategy::backrun_driver::AnyRequestTransport);
    let join = degenbot_core::runtime::get_runtime().block_on(
        degenbot_strategy::backrun_driver::resolve_backrun_node_join(&loaded, None, capability),
    );
    match join {
        Ok(join) => Ok(degenbot_core::runtime::get_runtime().block_on(
            degenbot_strategy::backrun_driver::resolve_backrun_boot(
                Arc::clone(&config),
                db_path,
                join,
            ),
        )),
        Err(error) => {
            tracing::debug!(
                %error,
                "backrun node join unresolved - hosted registry discovery shut"
            );
            Ok(degenbot_strategy::backrun_driver::BackrunBootResources::unresolved(config, error))
        }
    }
}

/// The registry a build without the submission feature mints: no hosted
/// pending-transaction lane exists, so an empty snapshot answers membership.
#[cfg(not(feature = "submission"))]
fn hosted_route_registry() -> Arc<degenbot_substrate::RouteRegistry> {
    Arc::new(degenbot_substrate::RouteRegistry::new(
        degenbot_bot::connector_index::V2ConnectorIndex::default(),
    ))
}

/// The host's admission status for one strategy: configured iff its facet is
/// active in the resolved typed config. Stance-independent — the runner's
/// posture gate refuses the boot in BOTH stances when the arm it hosts is
/// inactive, so no stance-specific waiver lives at the boot's facet table.
#[must_use]
fn facet_status(
    name: degenbot_strategy::StrategyName,
    cfg: &degenbot_config::schema::BotConfig,
) -> FacetStatus {
    if name.is_active(cfg) {
        FacetStatus::Configured
    } else {
        FacetStatus::Unconfigured
    }
}

/// Boot this engine's session: resolve the strategy plane's values, then hand
/// them to the core session boot, which owns the mint → register → attach →
/// install → start order.
///
/// This shell resolves what only it can name — the typed configuration's facet
/// table, the loop each facet's driver runs, the resolved backrun boot's route
/// registry and node join, the per-strategy submission lanes with their
/// reconciler, the head trigger, and the state root — and passes them as values.
/// Every facet registers from its `strategy.<facet>.active` key, so enabling an
/// inactive arm fails loudly instead of starting a lane with no operator intent
/// behind it. The settlement row names the engine pump session as its facet's
/// driver loop: settlement's block clock IS that session, so the core boot
/// builds its spawn factory over the driver it mints rather than this shell
/// wrapping the pump again. The boot authors none of that: it registers the
/// values it is handed, in the order it is handed them.
///
/// The host is not a process-once singleton: every engine boots its own host,
/// hub attachment, and hosted sources, so per-engine fleets stay isolated. The
/// process-once parts are the async-runtime bind and the config holder.
///
/// # Errors
///
/// [`SessionBootError`] when the host refuses a registration or a hosted source
/// cannot be minted over the booted hub — a miswired boot fails closed.
pub(crate) fn boot_session(
    bot: Arc<degenbot_bot::bot_core::Bot>,
    stages: Arc<degenbot_bot::arb_engine::EngineStages>,
) -> Result<BootedEngine, pyo3::PyErr> {
    // An engine construction IS the ambient runtime's first use:
    // the fleet boot stamps the process with a fleet, so the shared io
    // runtime must exist - the worker census reports at least the
    // io_runtime_workers row - regardless of whether the backrun lane's
    // node join resolved (a joinless host keeps the registry EMPTY below,
    // but nothing may make the runtime's existence host-dependent). The
    // binding also pins pyo3-async to the shared runtime BEFORE any async
    // seam runs, the second-runtime obligation.
    crate::ambient_runtime::ensure_async_runtime_bound();
    let config_arc = boot_config_arc();
    let cfg = config_arc.as_ref();

    #[cfg(feature = "submission")]
    let backrun_resources = backrun_boot_resources(Arc::clone(&config_arc))?;
    #[cfg(feature = "submission")]
    let registry = Arc::clone(backrun_resources.registry());
    #[cfg(not(feature = "submission"))]
    let registry = hosted_route_registry();

    // The authority every hosted lane stamps through: the lanes resolved below
    // and the host the boot mints share one `Arc`.
    let nonce = Arc::new(NonceAuthority::new(0));

    // Register every strategy under its plane name, in plane order, derived
    // from its `strategy.<facet>.active` key — including settlement:
    // activation isn't a live-only concern. The loop each facet's
    // driver runs is a value here too: settlement's block clock is the engine
    // pump session, whose lifetime the host boots and folds like any other
    // driver, while a backrun facet's factory travels with its hosted arm.
    let facets = degenbot_strategy::StrategyName::ALL
        .into_iter()
        .map(|name| FacetBoot {
            id: StrategyId::new(name.as_str()),
            facet: facet_status(name, cfg),
            driver: match name {
                degenbot_strategy::StrategyName::Settlement => Some(FacetLoop::Pump),
                degenbot_strategy::StrategyName::MevblockerBackrun
                | degenbot_strategy::StrategyName::TxpoolBackrun => None,
            },
        })
        .collect();

    #[cfg(feature = "submission")]
    let (reconciler, state_root, hosted, settlement) = {
        let HostedPlane {
            reconciler,
            state_root,
            hosted,
            settlement,
        } = hosted_plane(&nonce, cfg, &backrun_resources);
        (reconciler, state_root, Some(hosted), settlement)
    };
    #[cfg(not(feature = "submission"))]
    let (reconciler, state_root, hosted): (
        Option<Arc<dyn HeadReconciler>>,
        Option<std::path::PathBuf>,
        Option<HostedBoot>,
    ) = (None, None, None);

    let session = EngineSession::boot(
        SessionConstruction {
            bot,
            stages,
            registry,
            nonce,
            reconciler,
            state_root,
        },
        facets,
        hosted,
    )
    .map_err(map_session_boot_error)?;

    #[cfg(feature = "submission")]
    return Ok(BootedEngine {
        session,
        settlement,
    });
    #[cfg(not(feature = "submission"))]
    Ok(BootedEngine { session })
}

/// The engine wrapper's boot product: the booted session and the settlement
/// lane this boot filed under the host's own lane namespace.
pub(crate) struct BootedEngine {
    pub(crate) session: EngineSession,
    /// The settlement lane the boot minted and filed. The wrapper holds it for
    /// the engine's life: the registration lives exactly as long as the host.
    #[cfg(feature = "submission")]
    pub(crate) settlement: crate::submission::settlement_lane::SettlementLaneHome,
}

/// The hosted plane's resolved values: what the session boot installs on the
/// host and what it hosts as sources.
#[cfg(feature = "submission")]
struct HostedPlane {
    reconciler: Option<Arc<dyn HeadReconciler>>,
    state_root: Option<std::path::PathBuf>,
    hosted: HostedBoot,
    settlement: crate::submission::settlement_lane::SettlementLaneHome,
}

/// Resolve the hosted plane from the resolved backrun boot.
#[cfg(feature = "submission")]
fn hosted_plane(
    nonce: &Arc<NonceAuthority>,
    cfg: &degenbot_config::schema::BotConfig,
    backrun_resources: &degenbot_strategy::backrun_driver::BackrunBootResources,
) -> HostedPlane {
    // The per-strategy submission ledger is the head feed's submission-truth
    // arm: the host refreshes the authority per head and asks this ledger to
    // close outstanding records out, delivering the typed notices to the owning
    // strategy. Every lane stamps through the same authority and records into
    // the same ledger.
    let ledger = Arc::new(degenbot_submission::SubmissionLedger::new());
    let (lanes, backruns, settlement_lane) = hosted_lanes(nonce, &ledger);
    let arms = hosted_arms(cfg, backrun_resources, backruns);
    // A hosted driver scopes its run-artifacts under the host state root; a
    // boot with no resolvable root leaves the namespace unset, so the driver
    // keeps its process-global path.
    let state_root = if boot_config_installed() {
        degenbot_submission::resolve_state_root()
    } else {
        None
    };
    // The settlement lane is filed under the very namespace the host hands its
    // pump-driven settlement driver at the driving edge (so the lane's owner and
    // the driver's artifact scope are one declaration) and into the process's
    // lane registry (so one operator account can never get two authorities).
    let settlement = crate::submission::settlement_lane::SettlementLaneHome::boot(
        crate::submission::settlement_lane::process_lanes(),
        state_root
            .clone()
            .map(|root| LaneNamespace::under(root, settlement_lane.strategy())),
        settlement_lane,
    );
    HostedPlane {
        reconciler: Some(Arc::clone(&ledger) as Arc<dyn HeadReconciler>),
        state_root,
        settlement,
        hosted: HostedBoot {
            arms,
            // The engine's block pump owns the session's ONE head source in
            // every shape this root boots: settlement-only and mixed-strategy
            // boots read the same accepted-header stream, and the per-head
            // reconciliation fires from it. No second `newHeads` subscription
            // and no polled duplicate ride beside the pump.
            clock: Some(HostedHeadClock::PumpOwned),
            trigger: head_trigger(cfg, lanes, backrun_resources),
        },
    }
}

/// The per-strategy submission lanes the head reconciliation folds notices
/// through: the settlement lane plus one lane per backrun ecosystem, all
/// stamping one submission ledger, built before any driver starts.
///
/// The settlement lane is returned so the boot can file it under the host's
/// own lane namespace: the lane is reachable through that filing, never
/// through a process-wide slot.
#[cfg(feature = "submission")]
fn hosted_lanes(
    nonce: &Arc<NonceAuthority>,
    ledger: &Arc<degenbot_submission::SubmissionLedger>,
) -> (
    HeadLanes,
    BackrunLanes,
    Arc<NonceLane<degenbot_submission::SubmissionLedger>>,
) {
    let settlement_id = StrategyId::new(degenbot_strategy::StrategyName::Settlement.as_str());
    let settlement_lane = Arc::new(nonce.mint_lane(
        settlement_id.clone(),
        Arc::clone(ledger),
        lane_policy(degenbot_strategy::StrategyName::Settlement),
    ));
    // Each per-ecosystem backrun gets its own lane and product. The
    // products share the resolver's held DB and frozen registry. The lanes
    // are all built first so the head reconciliation owns the full map
    // before any driver starts.
    let mut lanes = HeadLanes::new();
    lanes.insert(settlement_id, Arc::clone(&settlement_lane));
    let mut backruns = Vec::new();
    for (name, ecosystem) in [
        (
            degenbot_strategy::StrategyName::MevblockerBackrun,
            degenbot_strategy::backrun_driver::BackrunEcosystem::Mevblocker,
        ),
        (
            degenbot_strategy::StrategyName::TxpoolBackrun,
            degenbot_strategy::backrun_driver::BackrunEcosystem::Txpool,
        ),
    ] {
        let id = StrategyId::new(name.as_str());
        let lane = Arc::new(nonce.mint_lane(id.clone(), Arc::clone(ledger), lane_policy(name)));
        backruns.push((id.clone(), ecosystem, Arc::clone(&lane)));
        lanes.insert(id, lane);
    }
    (lanes, backruns, settlement_lane)
}

/// What the configured backrun key files yield for the reconciliation's
/// operator account. The three outcomes are distinct because they mean
/// different things to an operator: a boot that names no key file is the old
/// loop's `signer` gate (a documented absence — nothing reconciles), while a
/// key the boot READ AND REFUSED is a configured boot that lost its per-head
/// nonce settlement.
#[cfg(feature = "submission")]
#[derive(Debug, PartialEq, Eq)]
enum OperatorKey {
    /// No key file configured: a documented absence, not a failure.
    Unconfigured,
    /// One configured key file, read and parsed: the operator account.
    Ready(alloy::primitives::Address),
    /// A configured key file the boot cannot sign with: the file and the cause.
    Refused {
        path: std::path::PathBuf,
        reason: String,
    },
}

/// Resolve the operator account from the configured backrun key files: the
/// mevblocker facet's file first, the txpool facet's as the fallback (the two
/// facets name one account). Pure apart from the key file's own read.
#[cfg(feature = "submission")]
fn operator_key(cfg: &degenbot_config::schema::BotConfig) -> OperatorKey {
    let facets = &cfg.strategy;
    let configured = facets
        .mevblocker_backrun
        .key_file
        .as_ref()
        .or(facets.txpool_backrun.key_file.as_ref());
    let Some(path) = configured else {
        return OperatorKey::Unconfigured;
    };
    let refused = |reason: String| OperatorKey::Refused {
        path: path.clone(),
        reason,
    };
    let hex = match std::fs::read_to_string(path) {
        Ok(hex) => hex,
        Err(error) => return refused(format!("the key file is unreadable ({error})")),
    };
    match degenbot_submission::TxSigner::from_key_hex(hex.trim(), 1) {
        Ok(signer) => OperatorKey::Ready(signer.address()),
        Err(error) => refused(format!("the key file is not a signing key ({error})")),
    }
}

/// The reconciliation's operator account, or the reason it has none. A REFUSED
/// key is an error event, never a quiet `None`: the head reconciliation settles
/// the nonce lanes per head, so a refused key disables that whole arm while the
/// rest of the boot runs.
#[cfg(feature = "submission")]
fn reconciliation_operator(
    cfg: &degenbot_config::schema::BotConfig,
) -> Option<alloy::primitives::Address> {
    match operator_key(cfg) {
        OperatorKey::Unconfigured => None,
        OperatorKey::Ready(operator) => Some(operator),
        OperatorKey::Refused { path, reason } => {
            tracing::error!(
                path = %path.display(),
                %reason,
                "the configured backrun key file was refused; the per-head nonce settlement reconciles nothing"
            );
            None
        }
    }
}

/// The drivers' once-per-head reconciliation: one instance per process,
/// built over the resolved node join's provider (a joinless boot drives no
/// head-feed reconciliation) and the operator address the signing key
/// names. No configured key is the old loop's `signer` gate: a boot with no
/// signer reconciles nothing. A key that IS configured but refused is not that
/// gate — it is a boot that lost its settlement arm, and
/// `reconciliation_operator` says so at error level.
///
/// The reconciliation is built over the host itself, which exists only once
/// the session boot mints it — so this returns the composer that receives the
/// minted host, and the boot hands it over. The hosted sources' head edge then
/// fires the composed trigger once per observed head; the drivers never see the
/// reconciliation.
#[cfg(feature = "submission")]
fn head_trigger(
    cfg: &degenbot_config::schema::BotConfig,
    lanes: HeadLanes,
    backrun_resources: &degenbot_strategy::backrun_driver::BackrunBootResources,
) -> Option<HeadTriggerComposer> {
    let operator = reconciliation_operator(cfg);
    let provider = backrun_resources.node_provider().cloned();
    let (Some(provider), Some(operator)) = (provider, operator) else {
        return None;
    };
    Some(Box::new(
        move |host: &Arc<parking_lot::Mutex<StrategyHost>>| {
            let reconciliation = Arc::new(HeadReconciliation::new(
                Arc::clone(host),
                lanes,
                Arc::new(AlloyChainNonceRead(provider)),
                operator,
            ));
            Arc::new(move |head: u64| {
                let reconciliation = Arc::clone(&reconciliation);
                Box::pin(async move {
                    reconciliation.reconcile_head(head).await;
                })
                    as std::pin::Pin<Box<dyn std::future::Future<Output = ()> + Send>>
            }) as HeadTrigger
        },
    ))
}

/// Resolve one hosted arm per ACTIVE backrun facet (both arms can run
/// simultaneously — each kind opens its own hub ring), plus the one head clock
/// the join resolves. Each arm's spawn-factory composer receives its own kind's
/// typed stream from the boot.
///
/// An arm whose endpoint the join could not resolve still hosts a driver: its
/// row names the source kind alone ([`HostedArmFeed::Unresolved`]), so the boot
/// provisions no pump and the driver halts at its live-mode gate.
#[cfg(feature = "submission")]
fn hosted_arms(
    cfg: &degenbot_config::schema::BotConfig,
    backrun_resources: &degenbot_strategy::backrun_driver::BackrunBootResources,
    backruns: BackrunLanes,
) -> Vec<HostedArmBoot> {
    use degenbot_eventhub::PendingTxSource;
    use degenbot_rpc::backrun_feed::BackrunFeedConfig;
    use degenbot_rpc::txpool_feed::TxpoolFeedConfig;
    use degenbot_strategy::backrun_driver::BackrunEcosystem;

    let mut arm_boots = Vec::new();
    for (id, ecosystem, lane) in backruns {
        let boot = backrun_resources.strategy_boot(ecosystem);
        arm_boots.push((id, ecosystem, lane, boot));
    }
    let mut arms = Vec::new();
    for (id, ecosystem, lane, boot) in arm_boots {
        let name = match ecosystem {
            BackrunEcosystem::Mevblocker => degenbot_strategy::StrategyName::MevblockerBackrun,
            BackrunEcosystem::Txpool => degenbot_strategy::StrategyName::TxpoolBackrun,
        };
        if !name.is_active(cfg) {
            continue;
        }
        let source = match ecosystem {
            BackrunEcosystem::Mevblocker => PendingTxSource::Mevblocker,
            BackrunEcosystem::Txpool => PendingTxSource::Txpool,
        };
        let feed = match ecosystem {
            BackrunEcosystem::Mevblocker => {
                HostedArmFeed::Resolved(PendingTxFeedConfig::Mevblocker(BackrunFeedConfig {
                    url: boot.feed_url().to_string(),
                    ..BackrunFeedConfig::for_mainnet()
                }))
            }
            BackrunEcosystem::Txpool => boot.head_ws_url().map_or_else(
                || HostedArmFeed::Unresolved(source),
                |ws_url| {
                    HostedArmFeed::Resolved(PendingTxFeedConfig::Txpool(TxpoolFeedConfig {
                        ws_url: ws_url.to_string(),
                        ..TxpoolFeedConfig::defaults()
                    }))
                },
            ),
        };
        let strategy_boot = backrun_resources.strategy_boot(ecosystem);
        arms.push(HostedArmBoot {
            id,
            feed,
            spawn: Box::new(move |stream, head_source| {
                degenbot_strategy::backrun_driver::backrun_spawn_factory(
                    strategy_boot,
                    head_source,
                    lane,
                    stream,
                )
            }),
        });
    }
    arms
}

impl PyArbEngine {
    /// Run an operator closure under the host lock with the GIL released, so a
    /// slow host call never parks the interpreter.
    fn with_host<T>(&self, py: Python<'_>, f: impl FnOnce(&mut StrategyHost) -> T + Send) -> T
    where
        T: Send,
    {
        py.detach(|| f(&mut self.session.host().lock()))
    }
}

#[pymethods]
impl PyArbEngine {
    /// Enable each named facet through the host's admission gate.
    ///
    /// The first half of the engine's start flow: a hosted driver's loop starts
    /// only for an ENABLED facet, so the facet set is enabled BEFORE the session
    /// consumer's `resume` arms the pump. A facet name the host does not admit
    /// fails here, before production starts. Refusals map exactly as
    /// [`Self::enable_strategy`]'s.
    #[pyo3(signature = (facets))]
    fn enable_facets(&self, py: Python<'_>, facets: Vec<String>) -> PyResult<()> {
        for facet in facets {
            let id = StrategyId::new(facet.as_str());
            self.with_host(py, |host| host.enable(&id))
                .map_err(map_host_error)?;
        }
        Ok(())
    }

    /// Launch the engine's deferred hosted I/O and then its hosted drivers —
    /// the START boundary, ordered by the core session boot.
    ///
    /// The second half of the start flow, called once the session consumer's
    /// `resume` armed the pump: each active arm's feed pump launches BEFORE the
    /// drivers, and the head edge attaches to the hub head source the ENGINE'S
    /// PUMP owns (it registered the source and publishes every accepted header
    /// into it), so each driver's loop finds a live head source. Construction
    /// dials nothing.
    ///
    /// The GIL is released across the whole start, and the ordering (feed pumps
    /// and head edge before any driver loop) lives in the boot.
    ///
    /// # Errors
    ///
    /// `RuntimeError` when the hosted head source cannot be resolved — a
    /// miswired boot fails closed rather than driving a clockless fleet — and
    /// the host's typed refusal when a driver's start is refused. The hosted
    /// start consumes its deferred-I/O latch before launching anything, so a
    /// failure there is terminal: the caller must drop the engine, whose drop
    /// stops the pumps and tears the head edge down.
    fn start_hosted_session(&self, py: Python<'_>) -> PyResult<usize> {
        py.detach(|| degenbot_core::runtime::get_runtime().block_on(self.session.start()))
            .map_err(map_session_boot_error)
    }

    /// Enable a registered, configured strategy. Returns the resulting FSM
    /// state name.
    ///
    /// Raises `UnknownStrategyError` when the name was never registered, and
    /// `UnconfiguredStrategyError` when the name is known but its config facet
    /// was not booted. A lifecycle refusal raises `StrategyHostError`.
    fn enable_strategy(&self, py: Python<'_>, name: &str) -> PyResult<String> {
        let id = StrategyId::new(name);
        let state = self
            .with_host(py, |host| host.enable(&id))
            .map_err(map_host_error)?;
        Ok(state_name(state).to_string())
    }

    /// Disable a non-terminal strategy. Its held nonce reservations are
    /// released. Raises the same typed refusals as `enable_strategy`.
    fn disable_strategy(&self, py: Python<'_>, name: &str) -> PyResult<()> {
        let id = StrategyId::new(name);
        self.with_host(py, |host| host.disable(&id))
            .map_err(map_host_error)
    }

    /// Every registered strategy as `(name, state, halt_reason)`, in
    /// registration order. A halted tombstone carries its cause; every other
    /// state carries `None`.
    fn strategies(&self, py: Python<'_>) -> Vec<(String, String, Option<String>)> {
        self.with_host(py, |host| {
            host.list()
                .into_iter()
                .map(|record| {
                    (
                        record.id().as_str().to_string(),
                        state_name(record.state()).to_string(),
                        record.halt_detail().map(str::to_string),
                    )
                })
                .collect()
        })
    }
}

#[cfg(all(test, feature = "submission"))]
mod tests {
    #![expect(clippy::expect_used, reason = "test assertions fail loudly")]

    use super::*;
    use degenbot_bot::strategy_host::{DriverPose, SpawnDecline};
    use degenbot_substrate::driver_spawn::DriverExit;

    /// Build a thread-scoped hermetic boot input for one test: an absent DB
    /// path (so the boot skips the operator's real connector roster) and the
    /// requested settlement activity, with no process environment mutation and
    /// no process-wide first-wins holder install.
    fn hermetic_boot(settlement_active: bool) -> TestBootGuard {
        let absent = std::env::temp_dir().join("degenbot-boot-test-absent.db");
        let _ = std::fs::remove_file(&absent);
        let mut config = degenbot_config::schema::BotConfig::default();
        config.database.path = absent;
        config.strategy.settlement.active = settlement_active;
        let loaded = degenbot_config::LoadedConfig {
            config: config.clone(),
            provenance: std::collections::BTreeMap::new(),
            entry_provenance: std::collections::BTreeMap::new(),
        };
        install_test_boot_inputs(Arc::new(config), loaded, settlement_active)
    }

    /// The engine's start flow boots a driver that registered a factory and
    /// folds its terminal exit into the FSM, so a self-halt is a queryable
    /// tombstone carried by `strategies()`.
    ///
    /// The probe driver is registered on the booted host: every facet the boot
    /// admits already owns the factory its record promises, and a second attach
    /// is a typed refusal, so a fixture that wants to control an exit owns its
    /// own record.
    #[test]
    fn the_start_flow_boots_a_registered_factory_and_folds_its_exit() {
        let _boot = hermetic_boot(true);
        Python::attach(|py| {
            let engine = PyArbEngine::new(py, None).expect("boot the engine");
            // A spawn factory is attached for a facet the boot HOSTS an arm
            // for: this settlement-only boot hosts no backrun arm, so neither
            // lane carries one.
            assert!(
                !engine
                    .session
                    .host()
                    .lock()
                    .has_spawn(&StrategyId::new("mevblocker_backrun")),
                "an unhosted backrun arm attaches no spawn factory"
            );
            let settlement = StrategyId::new("settlement");
            let id = StrategyId::new("probe_driver");
            {
                let mut host = engine.session.host().lock();
                host.register(id.clone(), FacetStatus::Configured)
                    .expect("register the probe driver");
                assert_eq!(
                    host.attach_spawn(
                        &settlement,
                        Box::new(|_lane| Box::pin(async { DriverExit::Stopped })),
                    ),
                    Err(HostError::Spawn {
                        id: settlement.clone(),
                        decline: SpawnDecline::AlreadyAttached,
                    }),
                    "the boot's own factory is never replaced"
                );
            }

            let (exit_tx, exit_rx) = tokio::sync::oneshot::channel::<DriverExit>();
            engine
                .session
                .host()
                .lock()
                .attach_spawn(
                    &id,
                    Box::new(move |_lane| {
                        Box::pin(async move { exit_rx.await.unwrap_or(DriverExit::Stopped) })
                    }),
                )
                .expect("attach spawn");
            engine.enable_strategy(py, "probe_driver").expect("enable");

            let started = degenbot_core::runtime::get_runtime()
                .block_on(engine.session.start())
                .expect("start driving");
            assert_eq!(started, 1, "the enabled driver with a factory starts");
            assert_eq!(
                engine
                    .strategies(py)
                    .into_iter()
                    .find(|(name, _, _)| name == "probe_driver")
                    .map(|(_, state, _)| state),
                Some("running".to_string())
            );

            exit_tx
                .send(DriverExit::Halted("lane-local violation".to_string()))
                .expect("send exit");

            degenbot_core::runtime::get_runtime()
                .block_on(engine.session.supervisor().wait_settled());
            let record = engine
                .session
                .host()
                .lock()
                .record(&id)
                .expect("the driver exit folds into the FSM");
            assert_eq!(record.halt_detail(), Some("lane-local violation"));
            assert_eq!(
                engine
                    .strategies(py)
                    .into_iter()
                    .find(|(name, _, _)| name == "probe_driver"),
                Some((
                    "probe_driver".to_string(),
                    "halted".to_string(),
                    Some("lane-local violation".to_string())
                ))
            );
            assert_eq!(
                engine.session.host().lock().state_of(&settlement),
                Some(DriverPose::Registered),
                "the probe's start leaves the boot's own facet untouched"
            );
        });
    }

    /// The settlement facet's factory is the engine pump session's lifetime:
    /// the boot composes it over the session driver it mints, the start flow
    /// boots it like any other driver, and a session whose block clock was
    /// never armed reports that through the FSM as a tombstone rather than a
    /// `Running` record.
    #[test]
    fn the_settlement_facet_starts_through_the_host_start_flow() {
        let _boot = hermetic_boot(true);
        Python::attach(|py| {
            let engine = PyArbEngine::new(py, None).expect("boot the engine");
            let id = StrategyId::new("settlement");
            assert!(
                engine.session.host().lock().has_spawn(&id),
                "the boot attaches the pump-session loop as the settlement facet's factory"
            );
            engine.enable_strategy(py, "settlement").expect("enable");
            let started = degenbot_core::runtime::get_runtime()
                .block_on(engine.session.start())
                .expect("start driving");
            assert_eq!(
                started, 1,
                "the settlement arm crosses the host's one driving edge"
            );

            degenbot_core::runtime::get_runtime()
                .block_on(engine.session.supervisor().wait_settled());
            let record = engine
                .session
                .host()
                .lock()
                .record(&id)
                .expect("the unarmed clock folds into a tombstone");
            assert!(
                record
                    .halt_detail()
                    .is_some_and(|detail| detail.contains("the block clock is not armed")),
                "the tombstone names the unarmed clock: {:?}",
                record.halt_detail()
            );
        });
    }

    /// The engine boot wires the head feed's per-strategy lanes, reads heads
    /// from the pump-owned hub head source, and leaves the reconcile guard
    /// closed, so an idle boot pays no per-head work.
    #[test]
    fn the_boot_installs_head_lanes_and_starts_with_the_guard_closed() {
        let _boot = hermetic_boot(false);
        Python::attach(|py| {
            let engine = PyArbEngine::new(py, None).expect("boot the engine");
            // The settlement-only shape reports head liveness through the same
            // registry a mixed boot uses: the engine's block pump owns the hub
            // head source, so Python and standalone hosting agree.
            assert!(
                engine.session.host().lock().hub().head_source_is_claimed(),
                "the session boot claimed the hub's one head source"
            );
            assert!(
                !engine.session.host().lock().has_hosted_activity(),
                "a fresh boot has no lease and no record, so the head feed short-circuits"
            );
            // The boot files the settlement lane under this host's own lane
            // namespace, and it is the lane the hosted head reconciliation
            // folds notices through. The operator account is one no other test
            // over the process's registry claims.
            let settlement_lane = engine
                .settlement_lane(alloy::primitives::Address::repeat_byte(0x02), 0, true)
                .expect("the boot filed the settlement lane");

            settlement_lane.stamp().expect("settlement lane stamps");
            assert!(
                engine.session.host().lock().has_hosted_activity(),
                "a live lease opens the reconcile guard"
            );
        });
    }

    /// The boot files the settlement lane under the very namespace the host
    /// hands the settlement driver at its driving edge: the lane's owner and
    /// the driver's artifact scope are one declaration, not two derivations
    /// that can drift.
    #[test]
    fn the_settlement_lane_is_filed_under_the_host_lane_namespace() {
        let _boot = hermetic_boot(true);
        Python::attach(|py| {
            let engine = PyArbEngine::new(py, None).expect("boot the engine");
            let id = StrategyId::new("settlement");
            engine.enable_strategy(py, "settlement").expect("enable");
            let host_namespace = engine.session.host().lock().lane_namespace(&id).ok();

            assert_eq!(
                engine.settlement_lane_scope().namespace().cloned(),
                host_namespace,
                "the filed lane scope is the host's own namespace for the arm"
            );
        });
    }

    /// The process composes ONE lane registry and hands it to every engine, so
    /// two engines signing distinct accounts keep independent authorities: each
    /// resolves the filing it owns, and a stamp in one never reaches the other.
    #[test]
    fn two_engines_signing_distinct_accounts_keep_independent_authorities() {
        let _boot = hermetic_boot(true);
        Python::attach(|py| {
            let first = PyArbEngine::new(py, None).expect("boot the first engine");
            let second = PyArbEngine::new(py, None).expect("boot the second engine");
            assert!(
                Arc::ptr_eq(&first.settlement_lanes(), &second.settlement_lanes()),
                "the composition root hands every engine the process's one registry"
            );
            assert_eq!(
                first.settlement_lane_scope(),
                second.settlement_lane_scope(),
                "co-process engines share one state root, so they name one host scope"
            );

            let first_lane = first
                .settlement_lane(alloy::primitives::Address::repeat_byte(0x0a), 0, true)
                .expect("the first engine resolves its filing");
            let second_lane = second
                .settlement_lane(alloy::primitives::Address::repeat_byte(0x0b), 0, true)
                .expect("the second engine resolves its own filing");
            assert!(
                !Arc::ptr_eq(&first_lane, &second_lane),
                "each engine resolves the lane it filed"
            );
            assert!(
                !Arc::ptr_eq(first_lane.authority(), second_lane.authority()),
                "each engine stamps through its own authority"
            );

            first_lane.stamp().expect("the first host stamps");
            assert!(
                second_lane.authority().outstanding_nonces().is_empty(),
                "the first host's stamp never reaches the second host's authority"
            );
            second
                .settlement_lane(alloy::primitives::Address::repeat_byte(0x0b), 0, true)
                .expect("the second host's filing still resolves");
        });
    }

    /// Two engines that mint their own lanes cannot both stamp one operator
    /// account: the shared registry refuses the second authority instead of
    /// silently double-booking the account's nonces.
    #[test]
    fn two_engines_signing_one_account_refuse_a_second_authority() {
        let _boot = hermetic_boot(true);
        Python::attach(|py| {
            let first = PyArbEngine::new(py, None).expect("boot the first engine");
            let second = PyArbEngine::new(py, None).expect("boot the second engine");
            let account = alloy::primitives::Address::repeat_byte(0x01);

            first
                .settlement_lane(account, 0, true)
                .expect("the first engine binds the operator account");
            assert_eq!(
                second.settlement_lane(account, 0, true).err(),
                Some(degenbot_submission::LaneRefusal::AccountOwned { account }),
                "one account has one authority across the process"
            );
        });
    }

    /// Teardown removes exactly the host's own filing: a peer engine booted over
    /// the same registry keeps its registration, and the operator account the
    /// teardown released is free again.
    ///
    /// Every test in this binary boots into the process's one registry, so these
    /// assertions name this test's own filings and never a registry total — a
    /// peer test's live engine is a filing this test does not own.
    #[test]
    fn teardown_removes_the_hosts_own_registration() {
        let _boot = hermetic_boot(true);
        Python::attach(|py| {
            let first = PyArbEngine::new(py, None).expect("boot the first engine");
            let second = PyArbEngine::new(py, None).expect("boot the second engine");
            assert!(
                Arc::ptr_eq(&first.settlement_lanes(), &second.settlement_lanes()),
                "both boots filed into the one registry"
            );

            // The account is this test's own handle on the filing: a lane only
            // claims it while its filing is registered.
            let account = alloy::primitives::Address::repeat_byte(0x0c);
            first
                .settlement_lane(account, 0, true)
                .expect("the first host claims the operator account");
            assert_eq!(
                second.settlement_lane(account, 0, true).err(),
                Some(degenbot_submission::LaneRefusal::AccountOwned { account }),
                "the peer host's filing is already a second authority for the account"
            );

            drop(first);

            second
                .settlement_lane(account, 0, true)
                .expect("the teardown removed only this host's filing, leaving the peer's");
        });
    }

    /// Both per-ecosystem backrun facets are hosted side by side: the boot
    /// registers each under its own id, so either (or both) can be enabled
    /// independently in the same process.
    #[test]
    fn the_boot_hosts_both_backrun_facets_independently() {
        let _boot = hermetic_boot(false);
        Python::attach(|py| {
            let engine = PyArbEngine::new(py, None).expect("boot the engine");
            let names: Vec<String> = engine
                .strategies(py)
                .into_iter()
                .map(|(name, _state, _halt)| name)
                .collect();
            assert!(
                names.contains(&"mevblocker_backrun".to_string()),
                "the mevblocker facet is registered on the host: {names:?}"
            );
            assert!(
                names.contains(&"txpool_backrun".to_string()),
                "the peer facet is registered on the host: {names:?}"
            );
        });
    }

    /// The stance-independent posture rule at the host's facet table: every
    /// strategy — settlement included — registers configured iff its
    /// `strategy.<facet>.active` key is on. Activation isn't a live-only
    /// concern, and the stance-independent runner gate
    /// refuses the boot in both stances before the host serves a session.
    #[test]
    fn each_facet_is_configured_iff_its_active_key_is_on() {
        #[expect(clippy::type_complexity)]
        let name_and_active: [(
            degenbot_strategy::StrategyName,
            fn(&mut degenbot_config::schema::BotConfig),
        ); 3] = [
            (degenbot_strategy::StrategyName::Settlement, |cfg| {
                cfg.strategy.settlement.active = true;
            }),
            (degenbot_strategy::StrategyName::MevblockerBackrun, |cfg| {
                cfg.strategy.mevblocker_backrun.active = true;
            }),
            (degenbot_strategy::StrategyName::TxpoolBackrun, |cfg| {
                cfg.strategy.txpool_backrun.active = true;
            }),
        ];
        for (name, activate) in name_and_active {
            let mut cfg = degenbot_config::schema::BotConfig::default();
            assert_eq!(
                facet_status(name, &cfg),
                FacetStatus::Unconfigured,
                "a defaulted config activates no facet"
            );
            activate(&mut cfg);
            assert_eq!(
                facet_status(name, &cfg),
                FacetStatus::Configured,
                "the activated facet registers configured"
            );
        }
    }

    /// A test subscriber capturing every event's level and rendered fields, so a
    /// boot signal is asserted where it is emitted rather than through a log
    /// file that a test boot never opens.
    #[derive(Clone, Default)]
    struct EventCapture(Arc<parking_lot::Mutex<Vec<(tracing::Level, String)>>>);

    impl EventCapture {
        fn events(&self) -> Vec<(tracing::Level, String)> {
            self.0.lock().clone()
        }
    }

    #[derive(Default)]
    struct FieldCapture(Vec<String>);

    impl tracing::field::Visit for FieldCapture {
        fn record_str(&mut self, field: &tracing::field::Field, value: &str) {
            self.0.push(format!("{}={value}", field.name()));
        }

        fn record_debug(&mut self, field: &tracing::field::Field, value: &dyn std::fmt::Debug) {
            self.0.push(format!("{}={value:?}", field.name()));
        }
    }

    impl<S: tracing::Subscriber> tracing_subscriber::Layer<S> for EventCapture {
        fn on_event(
            &self,
            event: &tracing::Event<'_>,
            _ctx: tracing_subscriber::layer::Context<'_, S>,
        ) {
            let mut fields = FieldCapture::default();
            event.record(&mut fields);
            self.0
                .lock()
                .push((*event.metadata().level(), fields.0.join(" ")));
        }
    }

    /// The fixture key files the operator-key tests write, removed on drop so a
    /// failing case leaves no stray file behind the next run.
    struct KeyFiles {
        dir: std::path::PathBuf,
        suffix: String,
    }

    impl KeyFiles {
        fn new(suffix: &str) -> Self {
            Self {
                dir: std::env::temp_dir(),
                suffix: format!("{suffix}-{}", std::process::id()),
            }
        }

        fn path(&self, stamp: &str) -> std::path::PathBuf {
            self.dir
                .join(format!("degenbot-operator-key-{}-{stamp}.key", self.suffix))
        }
    }

    impl Drop for KeyFiles {
        fn drop(&mut self) {
            for stamp in ["readable", "notakey", "absent"] {
                let _ = std::fs::remove_file(self.path(stamp));
            }
        }
    }

    /// The two facets name ONE operator account, so the resolver reads the
    /// mevblocker facet's key file first and the txpool facet's as the fallback
    /// — never a second account.
    #[test]
    fn the_operator_key_prefers_the_mevblocker_facet_and_falls_back_to_the_peer() {
        let files = KeyFiles::new("precedence");
        let hex = format!("0x{}", "02".repeat(32));
        let mevblocker = files.path("readable");
        std::fs::write(&mevblocker, format!("{hex}\n")).expect("write the operator key");
        let peer = files.path("notakey");
        std::fs::write(&peer, "nothex").expect("write the refused key");
        let expected = degenbot_submission::TxSigner::from_key_hex(&hex, 1)
            .expect("the fixture key is a secp256k1 scalar")
            .address();

        let mut peer_only = degenbot_config::schema::BotConfig::default();
        peer_only.strategy.txpool_backrun.key_file = Some(mevblocker.clone());
        assert_eq!(
            operator_key(&peer_only),
            OperatorKey::Ready(expected),
            "the peer facet's key file names the operator when the mevblocker facet has none"
        );

        let mut both = degenbot_config::schema::BotConfig::default();
        both.strategy.mevblocker_backrun.key_file = Some(mevblocker);
        both.strategy.txpool_backrun.key_file = Some(peer);
        assert_eq!(
            operator_key(&both),
            OperatorKey::Ready(expected),
            "one operator: the mevblocker facet's key file wins, the peer's is a fallback"
        );
    }

    /// A refused key file is NOT the absent-key case. No key configured is the
    /// old loop's `signer` gate — a documented absence, nothing reconciles —
    /// while a key the boot REFUSED is a configured boot that lost its per-head
    /// nonce settlement. `read_to_string(..).ok()` and `from_key_hex(..).ok()`
    /// welded both into one quiet `None`, so an unreadable or non-key file
    /// disabled the arm with no trace.
    #[test]
    fn a_configured_key_file_is_not_confused_with_an_absent_one() {
        let files = KeyFiles::new("outcomes");
        let readable = files.path("readable");
        let notakey = files.path("notakey");
        let absent = files.path("absent");
        let hex = format!("0x{}", "02".repeat(32));
        std::fs::write(&readable, format!("{hex}\n")).expect("write the operator key");
        std::fs::write(&notakey, "nothex").expect("write the refused key");
        let _ = std::fs::remove_file(&absent);
        let expected = degenbot_submission::TxSigner::from_key_hex(&hex, 1)
            .expect("the fixture key is a secp256k1 scalar")
            .address();
        let with_key = |path: &std::path::Path| {
            let mut cfg = degenbot_config::schema::BotConfig::default();
            cfg.strategy.mevblocker_backrun.key_file = Some(path.to_path_buf());
            cfg
        };

        let unconfigured = degenbot_config::schema::BotConfig::default();
        assert_eq!(
            operator_key(&unconfigured),
            OperatorKey::Unconfigured,
            "a boot that names no key file reconciles nothing, by design"
        );
        assert_eq!(reconciliation_operator(&unconfigured), None);

        assert_eq!(
            operator_key(&with_key(&readable)),
            OperatorKey::Ready(expected),
            "a readable key names the operator account verbatim"
        );
        assert_eq!(
            reconciliation_operator(&with_key(&readable)),
            Some(expected)
        );

        for (label, path) in [("unreadable", &absent), ("not a key", &notakey)] {
            let resolved = operator_key(&with_key(path));
            let refused = match &resolved {
                OperatorKey::Refused {
                    path: named,
                    reason,
                } => {
                    assert_eq!(named, path, "the refusal names the file it read");
                    assert!(!reason.is_empty(), "the refusal carries its cause");
                    true
                }
                OperatorKey::Unconfigured | OperatorKey::Ready(_) => false,
            };
            assert!(
                refused,
                "a {label} key file is REFUSED, never the absent-key case: {resolved:?}"
            );
            // The reconciliation still has no operator — the arm is disabled —
            // but the reason is no longer silent (see the signal test).
            assert_eq!(reconciliation_operator(&with_key(path)), None);
        }
    }

    /// The refusal is a VISIBLE signal: one error event naming the file and the
    /// cause, emitted where the resolution loses its operator. An unconfigured
    /// boot emits none — the absence is documented, not a failure — and a
    /// readable key is silent too, so the event is exactly the refusal.
    #[test]
    fn a_refused_key_file_emits_one_error_event_and_nothing_else_does() {
        use tracing_subscriber::layer::SubscriberExt;

        let files = KeyFiles::new("signal");
        let readable = files.path("readable");
        let notakey = files.path("notakey");
        let absent = files.path("absent");
        let hex = format!("0x{}", "02".repeat(32));
        std::fs::write(&readable, format!("{hex}\n")).expect("write the operator key");
        std::fs::write(&notakey, "nothex").expect("write the refused key");
        let _ = std::fs::remove_file(&absent);
        let with_key = |path: &std::path::Path| {
            let mut cfg = degenbot_config::schema::BotConfig::default();
            cfg.strategy.mevblocker_backrun.key_file = Some(path.to_path_buf());
            cfg
        };

        let capture = EventCapture::default();
        let subscriber = tracing_subscriber::Registry::default().with(capture.clone());
        tracing::subscriber::with_default(subscriber, || {
            let unconfigured = degenbot_config::schema::BotConfig::default();
            assert_eq!(reconciliation_operator(&unconfigured), None);
            assert!(
                capture.events().is_empty(),
                "no key configured is a documented absence, not a failure: {:?}",
                capture.events()
            );

            assert_eq!(
                reconciliation_operator(&with_key(&readable)),
                Some(
                    degenbot_submission::TxSigner::from_key_hex(&hex, 1)
                        .expect("the fixture key is a secp256k1 scalar")
                        .address()
                )
            );
            assert!(
                capture.events().is_empty(),
                "a readable key signals nothing: {:?}",
                capture.events()
            );

            for (label, path) in [("unreadable", &absent), ("not a key", &notakey)] {
                let before = capture.events().len();
                assert_eq!(reconciliation_operator(&with_key(path)), None);
                let events = capture.events();
                assert_eq!(
                    events.len(),
                    before + 1,
                    "a {label} key file is one visible signal: {events:?}"
                );
                let event = &events[before];
                assert_eq!(
                    event.0,
                    tracing::Level::ERROR,
                    "a lost head settlement is an error, never a debug note: {event:?}"
                );
                assert!(
                    event.1.contains(&path.display().to_string()),
                    "the signal names the refused file: {event:?}"
                );
                assert!(
                    event.1.contains("refused"),
                    "the signal says the key was refused, not missing: {event:?}"
                );
            }
        });
    }

    /// The refusal signal belongs to the PRODUCTION call site, not the helper:
    /// `head_trigger` is the composer the boot installs as the hosted head edge,
    /// and it is the one place the operator account is asked for. The
    /// helper-driven tests above stay green if the composer stops asking — or
    /// asks only after a gate a refused boot never clears — so this drives
    /// `head_trigger` itself: a configured-but-refused key yields EXACTLY one
    /// error event naming the file it read, and no trigger at all.
    #[test]
    fn the_head_trigger_site_announces_a_refused_key_and_composes_no_trigger() {
        use tracing_subscriber::layer::SubscriberExt;

        let files = KeyFiles::new("trigger");
        let readable = files.path("readable");
        let notakey = files.path("notakey");
        let absent = files.path("absent");
        let hex = format!("0x{}", "02".repeat(32));
        std::fs::write(&readable, format!("{hex}\n")).expect("write the operator key");
        std::fs::write(&notakey, "nothex").expect("write the refused key");
        let _ = std::fs::remove_file(&absent);
        let with_key = |path: &std::path::Path| {
            let mut cfg = degenbot_config::schema::BotConfig::default();
            cfg.strategy.mevblocker_backrun.key_file = Some(path.to_path_buf());
            cfg
        };
        // A joinless resource refuses the head edge on its own, so every arm
        // below answers `None`; the EVENT is what separates a refused key from
        // an absent one at this call site.
        let resources = || {
            degenbot_strategy::backrun_driver::BackrunBootResources::unresolved(
                Arc::new(degenbot_config::schema::BotConfig::default()),
                degenbot_strategy::backrun_driver::BackrunBootError::NodeJoin(String::from(
                    "no node join in this test",
                )),
            )
        };

        let capture = EventCapture::default();
        let subscriber = tracing_subscriber::Registry::default().with(capture.clone());
        tracing::subscriber::with_default(subscriber, || {
            let unconfigured = degenbot_config::schema::BotConfig::default();
            let unresourced = resources();
            assert!(
                head_trigger(&unconfigured, HeadLanes::new(), &unresourced).is_none(),
                "a boot that names no key file composes no head trigger"
            );
            assert!(
                capture.events().is_empty(),
                "an unconfigured boot is a documented absence, never a signal: {:?}",
                capture.events()
            );

            let signed = with_key(&readable);
            let unresourced = resources();
            assert!(
                head_trigger(&signed, HeadLanes::new(), &unresourced).is_none(),
                "a joinless boot composes no trigger even with a readable key"
            );
            assert!(
                capture.events().is_empty(),
                "a readable key signals nothing at the trigger site: {:?}",
                capture.events()
            );

            for (label, path) in [("unreadable", &absent), ("not a key", &notakey)] {
                let before = capture.events().len();
                let cfg = with_key(path);
                let unresourced = resources();
                assert!(
                    head_trigger(&cfg, HeadLanes::new(), &unresourced).is_none(),
                    "a {label} key disables the head arm, so no trigger is composed"
                );
                let events = capture.events();
                assert_eq!(
                    events.len(),
                    before + 1,
                    "the production site emits exactly one signal for a {label} key: {events:?}"
                );
                let event = &events[before];
                assert_eq!(
                    event.0,
                    tracing::Level::ERROR,
                    "a lost head settlement is an error at the trigger site: {event:?}"
                );
                assert!(
                    event.1.contains(&path.display().to_string()),
                    "the signal names the file the composer read: {event:?}"
                );
            }
        });
    }
}

#[cfg(all(test, feature = "submission"))]
mod boot_config_tests {
    use super::config_unresolved_error;

    /// A broken config layer must refuse the boot with a message that names the
    /// loader failure, never quietly disable the hosted lane.
    #[test]
    fn a_config_layer_failure_is_a_loud_boot_refusal() {
        let error = config_unresolved_error(&"bad TOML at line 4");
        assert!(error.to_string().contains("bad TOML at line 4"), "{error}");
    }
}
