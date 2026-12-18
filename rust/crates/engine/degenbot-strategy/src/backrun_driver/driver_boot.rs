//! The backrun driver's boot handoff: the artifacts a host mints for the
//! driver, and the one recipe that turns them into a running loop.
//!
//! Invariant surface: this module never owns process boot. It resolves the
//! node join from the environment, opens the connector DB, freezes the route
//! registry, and packages everything as a `BackrunBoot` whose only exit is
//! `BackrunBoot::into_driver_future`. A hosted
//! driver call the same resolvers, so the two runtime shapes cannot drift;
//! the spawn factory defers resolution to host-drive time, so a boot that
//! never enables backrun pays for no node connection or DB handle.

use std::path::{Path, PathBuf};
use std::sync::Arc;

use crate::backrun::{BackrunConfig, MevblockerBackrun, TxpoolBackrun};
use crate::execution_context::ExecutionContext;
use crate::strategy_kit::StrategyKit;
use degenbot_db::connection::DegenbotDb;
use degenbot_db::held_read::HeldRead;
use degenbot_db::read_session::{Observation, Observe, PoolChainScope, TokenCatalog};
use degenbot_eventhub::HeadSubscription;
use degenbot_rpc::observation::AlloyObservationProvider;
use degenbot_rpc::provider::AlloyProvider;
use degenbot_rpc::AlloyTickWordSource;
use degenbot_substrate::connector_index::{OnChainLiquidityRanker, V2ConnectorIndex};
use degenbot_substrate::driver_spawn::{
    DriverExit, DriverFuture, DriverSpawnFactory, DriverStart, StopLatch, StopPosture,
};

use super::driver_loop::LoopEnd;
use degenbot_substrate::held_tick_maps::HeldTickMaps;
use degenbot_substrate::pool_ingress::{AlloyLiquidityLogSource, AlloySampleVerifier, DbArm};
use degenbot_substrate::RouteRegistry;

use degenbot_rpc::pending_tx_stream::PendingTxStream;
use degenbot_submission::submission_ledger::SubmissionLedger;
use degenbot_substrate::nonce::NonceLane;

use super::driver_loop::BackrunDriver;
use super::node_capability::NodeCapability;

/// The `eth_getLogs` chunk size for the ingress's per-pool backfill fetch:
/// a long Db-to-head lag is closed in ~1000-block requests.
const BACKFILL_LOG_CHUNK_BLOCKS: u64 = 1_000;

/// The strategy-owned boot product consumed by both runtime shapes.
///
/// It carries the held connector DB, frozen registry, discovery graph,
/// `PoolIngress`, and the facet-selected verification policy as one concrete
/// value. The generic host supplies only hub and nonce-lane runtime handles.
pub struct BackrunStrategyBoot {
    /// The one execution deployment built from the operator-configured
    /// executor and the canonical Ethereum V4/WETH identities.
    pub(crate) ecosystem: BackrunEcosystem,
    pub(crate) cfg: BackrunConfig,
    pub(crate) registry: Arc<RouteRegistry>,
    pub(crate) execution: ExecutionContext,
    /// The boot DB handle the roster and the chain's token catalog were read
    /// from; `None` leaves the discovery lane shut.
    pub(crate) connector_db: Option<Arc<DegenbotDb>>,
    /// The chain's token catalog, read inside the connector roster's own
    /// transaction: the token id/address joins the frame pipeline resolves
    /// against, one snapshot for the process instead of a read per pool.
    pub(crate) token_catalog: Option<Arc<TokenCatalog>>,
    /// The connector DB's frozen cut. The kit's ingress seeds its tick maps
    /// through a tracked holder of it ([`HeldTickMaps`]), so the owner rides
    /// with the product: dropping it would close the cut under that holder.
    /// `None` whenever the connector DB built no arm.
    pub(crate) connector_held: Option<Arc<HeldRead<Observe>>>,
    /// The boot-resolved strategy kit: the provisioning ingress with its
    /// chain arm + chain-sample policy attached, and the discovery handles.
    pub(crate) kit: StrategyKit,
    /// The chain node's `newHeads` endpoint, as the SUBSCRIPTION scope
    /// resolved it (ipc or ws; an http entry is not a feed). `None` polls.
    pub(crate) head_ws_url: Option<String>,
    pub(crate) provider: Option<Arc<AlloyProvider>>,
    /// The chain the node join resolved for, carried so a consumer that needs
    /// a SECOND endpoint for the same chain (the bundle sim) is handed the
    /// join's chain rather than choosing one.
    pub(crate) chain_id: Option<u64>,
    /// The dialer the join used, carried for the same reason: the sim's
    /// client is built by the caller's capability, not by a transport this
    /// module assumes.
    pub(crate) capability: Option<Arc<dyn NodeCapability>>,
    /// The typed boot refusal, if any. A refusing boot still hands the host a
    /// coherent product; the driver reports the error at its driving edge
    /// instead of running on facts the boot could not resolve.
    pub(crate) boot_error: Option<BackrunBootError>,
}

impl BackrunStrategyBoot {
    /// The chain node's `newHeads` endpoint the boot resolved, if any. The
    /// hosted sources watch it for the whole process, so the composition
    /// root reads it off the boot rather than re-resolving a second one.
    #[must_use]
    pub fn head_ws_url(&self) -> Option<&str> {
        self.head_ws_url.as_deref()
    }

    /// The pending-transaction source URL the facet configured (the
    /// `MEVBlocker` searcher feed; the txpool arm leaves it unused). The
    /// hosted sources mint the arm's pump from it.
    #[must_use]
    pub fn feed_url(&self) -> &str {
        &self.cfg.feed_url
    }
}

/// Why a backrun driver could not be booted.
#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
pub enum BackrunBootError {
    /// The chain-node endpoint did not resolve from the layers the host
    /// booted with, or the injected capability could not dial what it
    /// resolved.
    #[error("backrun node join unresolved: {0}")]
    NodeJoin(String),
    /// The bundle-sim endpoint could not be turned into a client: a scheme no
    /// transport dials, or a socket the node does not serve. The endpoint is
    /// the facet's `sim_url` when the operator set one, so the message says
    /// which of the two the driver was reading.
    #[error("backrun sim endpoint {endpoint} unusable: {reason}")]
    SimEndpoint {
        /// The endpoint the driver read.
        endpoint: String,
        /// The capability's own refusal.
        reason: String,
    },
    /// No layer named the chain this session runs against. The endpoint
    /// tables and the connector index are both keyed by chain id, so a boot
    /// that cannot name its chain has nothing to select and refuses rather
    /// than assuming one.
    #[error("backrun session chain unresolved: {0}")]
    SessionChain(String),
    /// The endpoint the join names serves a different chain than the join was
    /// resolved for. A node pointed at another chain answers every later read
    /// with that other chain, so the boot refuses here — before the connector
    /// DB is opened and before any lane is built.
    #[error("node endpoint {endpoint} reports chain id {actual}, not the resolved session chain {chain_id}")]
    ChainMismatch {
        /// The chain the join resolved for.
        chain_id: u64,
        /// The chain the endpoint actually serves.
        actual: u64,
        /// The endpoint the join named.
        endpoint: String,
    },

    /// The connector DB yielded no usable roster for the configured chain. A
    /// database built for another chain reads as an EMPTY index (every load
    /// filters by chain), so this refusal is the only thing a mismatched
    /// boot would otherwise never see.
    #[error("connector index for chain {chain_id} unusable at {path}: {reason}")]
    ConnectorIndex {
        /// The chain the boot needed rows for.
        chain_id: u64,
        /// The database the boot read.
        path: String,
        /// Why that database cannot serve the chain.
        reason: String,
    },

    /// A wallet gas-price read failed at the transport: the node answered
    /// nothing about the chain, so nothing is priced. The message names the
    /// read that failed and carries the transport's own refusal.
    #[error("wallet gas-price transport read failed: {0}")]
    WalletGasPriceTransport(String),

    /// The wallet gas-price read reached the node and it has no block at the
    /// number the pricing needed. A missing block prices nothing: it is
    /// never priced as block zero.
    #[error("wallet gas-price read found no block at {0}")]
    WalletGasPriceMissingBlock(u64),

    /// The block header carried no `baseFeePerGas`. An absent field is not
    /// proof of a pre-EIP-1559 block, so pricing refuses rather than inventing
    /// the 30-gwei legacy constant.
    #[error("wallet gas-price read found no baseFeePerGas at block {0}")]
    WalletGasPriceMissingBaseFee(u64),

    /// The facet declared Aave market DB state and the startup admission
    /// refused it (ADR-112 D7): no healthy continuous updater admits the
    /// declared markets, or the declaration itself is malformed. The payload is
    /// the typed refusal — which boot fact refused — and its rendering is the
    /// refusal's own actionable text.
    #[error("Aave state admission refused at startup: {0}")]
    AaveAdmission(crate::aave_state::AaveBootRefusal),

    /// The signing facet's first on-chain operator nonce read failed. Zero is
    /// not a neutral seed: it claims the chain has consumed nothing, and every
    /// lane stamped from it re-issues nonces already spent.
    #[error("operator nonce read failed at boot for chain {chain_id}: {reason}")]
    OperatorNonce {
        /// The chain the join signs against.
        chain_id: u64,
        /// The provider's own refusal.
        reason: String,
    },

    /// The V3 fork-layout probe read the chain and the fork table disagrees
    /// with it. Every V3 edge the registry carries is then staged with the
    /// wrong slots, so the boot refuses instead of booting a healthy driver
    /// whose discovery lane is shut by a table it cannot serve.
    #[error("v3 fork layout probe refused chain {chain_id}: {reason}")]
    V3ForkLayout {
        /// The chain whose fork table failed the probe.
        chain_id: u64,
        /// The probe's own refusal.
        reason: String,
    },
}

/// The driver's node join: the resolved chain-node HTTP endpoint and the provider
/// built over it. Every boot resolves this the same
/// way, so the boot ranker and the driver read one connection pool.
pub struct BackrunNodeJoin {
    /// The `DEGENBOT_RPC_CHAINID_<id>` endpoint the driver signs against.
    pub rpc_url: String,
    /// The shared node join.
    pub provider: Arc<AlloyProvider>,
    /// The chain this join was resolved for. The join carries it so every
    /// downstream artifact (the connector index, the head feed) reads ONE
    /// chain: a consumer that chose its own could disagree with the node the
    /// driver signs against.
    pub chain_id: u64,
    /// The capability that dialed `rpc_url`. The join keeps it because a later
    /// consumer needs a second endpoint on the same chain — the bundle sim's
    /// `sim_url` override — and that consumer must dial it the way this join
    /// was dialed instead of assuming a transport of its own.
    pub capability: Arc<dyn NodeCapability>,
}

impl BackrunStrategyBoot {
    /// The held connector DB the boot's roster and token catalog were read from.
    #[must_use]
    pub fn connector_db(&self) -> Option<&Arc<DegenbotDb>> {
        self.connector_db.as_ref()
    }

    /// The chain's coherent token catalog, the frame pipeline's token joins.
    #[must_use]
    pub fn token_catalog(&self) -> Option<&Arc<TokenCatalog>> {
        self.token_catalog.as_ref()
    }

    /// The one frozen route registry used by discovery and membership.
    #[must_use]
    pub fn registry(&self) -> &Arc<RouteRegistry> {
        &self.registry
    }

    /// The concrete strategy kit carried by this product.
    #[must_use]
    pub fn kit(&self) -> &StrategyKit {
        &self.kit
    }

    /// The startup discovery graph derived from the registry.
    #[must_use]
    pub fn dfs(&self) -> Option<&crate::anchored_dfs::AnchoredGraph> {
        self.kit.dfs()
    }

    /// The concrete provisioning ingress, including its verification policy.
    #[must_use]
    pub fn ingress(&self) -> &degenbot_substrate::pool_ingress::PoolIngress {
        self.kit.ingress()
    }

    /// The verification policy selected by this strategy facet.
    #[must_use]
    pub fn verify_level(&self) -> degenbot_substrate::pool_ingress::VerifyLevel {
        self.kit.verify_level()
    }
}

/// The shared, ecosystem-neutral facts resolved once before any driver starts.
///
/// Both concrete backrun compositions are built from this value. It owns the
/// only connector DB handle and the only route registry for the process.
pub struct BackrunBootResources {
    config: Arc<degenbot_config::BotConfig>,
    join: Option<BackrunNodeJoin>,
    connector_db: Option<Arc<DegenbotDb>>,
    connector_held: Option<Arc<HeldRead<Observe>>>,
    token_catalog: Option<Arc<TokenCatalog>>,
    registry: Arc<RouteRegistry>,
    boot_error: Option<BackrunBootError>,
}

impl BackrunBootResources {
    /// The registry the generic `StrategyHost` mints over.
    #[must_use]
    pub fn registry(&self) -> &Arc<RouteRegistry> {
        &self.registry
    }

    /// The held DB shared by every concrete strategy product.
    #[must_use]
    pub fn connector_db(&self) -> Option<&Arc<DegenbotDb>> {
        self.connector_db.as_ref()
    }

    /// The chain's token catalog, read once for the whole process.
    #[must_use]
    pub fn token_catalog(&self) -> Option<&Arc<TokenCatalog>> {
        self.token_catalog.as_ref()
    }

    /// The resolved node join's provider, the one connection pool the boot
    /// ranker and the driver sign against. `None` when the join never
    /// resolved (a joinless boot runs no head-feed reconciliation either).
    #[must_use]
    pub fn node_provider(&self) -> Option<&Arc<AlloyProvider>> {
        self.join.as_ref().map(|join| &join.provider)
    }
    /// The typed refusal this boot carries, if any. A refusing boot still
    /// hands the host a coherent product; the driver reports the error at its
    /// driving edge instead of running on facts the boot could not resolve.
    #[must_use]
    pub fn boot_error(&self) -> Option<&BackrunBootError> {
        self.boot_error.as_ref()
    }

    /// Build one concrete ecosystem product over the shared facts.
    ///
    /// # Panics
    ///
    /// Panics when the selected facet has a malformed executor address. The
    /// boot preserves the existing loud-failure behavior for invalid config.
    #[must_use]
    #[expect(
        clippy::expect_used,
        reason = "invalid executor config remains a fatal boot error"
    )]
    pub fn strategy_boot(&self, ecosystem: BackrunEcosystem) -> BackrunStrategyBoot {
        let rpc_url = self
            .join
            .as_ref()
            .map_or_else(String::new, |join| join.rpc_url.clone());
        let cfg = ecosystem.config(&self.config, rpc_url);
        let provider = self.join.as_ref().map(|join| Arc::clone(&join.provider));
        let db_arm = self
            .connector_held
            .as_ref()
            .zip(provider.as_ref())
            .map(|(held, provider)| {
                let holder = held
                    .acquire()
                    .expect("the boot's held read admits a holder until it is closed");
                DbArm::new(
                    Arc::new(HeldTickMaps::new(holder)),
                    Arc::new(AlloyLiquidityLogSource::new(
                        Arc::clone(provider),
                        BACKFILL_LOG_CHUNK_BLOCKS,
                    )),
                )
            });
        let kit = StrategyKit::resolve(
            Some(Arc::clone(&self.registry)),
            db_arm,
            provider
                .as_ref()
                .map(|provider| Arc::new(AlloyTickWordSource::new(Arc::clone(provider))) as _),
            provider.clone(),
            cfg.verify_ticks,
            provider
                .as_ref()
                .map(|provider| Arc::new(AlloySampleVerifier::new(Arc::clone(provider))) as _),
        );
        // The head feed reads the chain the join named, so the feed and the
        // endpoint the driver signs against can never be two chains. A
        // joinless boot names no chain and so carries no feed; it halts on
        // its boot error regardless.
        let head_ws_url = self.join.as_ref().and_then(|join| {
            degenbot_config::load_process_config()
                .ok()
                .and_then(|loaded| head_ws_url(&loaded, join.chain_id))
        });

        let executor = cfg
            .executor
            .parse()
            .expect("the facet's executor is a valid address");

        BackrunStrategyBoot {
            ecosystem,
            cfg,
            registry: Arc::clone(&self.registry),
            execution: ExecutionContext::ethereum(executor),
            connector_db: self.connector_db.clone(),
            connector_held: self.connector_held.clone(),
            token_catalog: self.token_catalog.clone(),
            kit,
            head_ws_url,
            provider,
            chain_id: self.join.as_ref().map(|join| join.chain_id),
            capability: self.join.as_ref().map(|join| Arc::clone(&join.capability)),
            boot_error: self.boot_error.clone(),
        }
    }
}

/// The `newHeads` feed the subscription scope names for `chain_id`, or `None`
/// when no layer supplies a feed-capable transport (the driver polls).
pub(crate) fn head_ws_url(loaded: &degenbot_config::LoadedConfig, chain_id: u64) -> Option<String> {
    degenbot_config::resolve_node_subscription_uri(
        loaded,
        chain_id,
        &degenbot_config::NodeOverrides::new(),
    )
    .ok()
    .map(|resolved| resolved.value)
}

/// Resolve the driver's node join, and the chain it is FOR, from the layers the
/// host booted with: the operator file the host selected, the per-chain env
/// families, and the declared defaults, plus the host's explicit chain argument
/// when it has one.
///
/// The chain is resolved ONCE here, ahead of any endpoint, because both the
/// endpoint tables and the connector index are keyed by it: a boot that chose a
/// chain here would resolve another chain's node and then read a database for
/// that same other chain. The resolved value rides out on the join, so no
/// later consumer picks a second one.
///
/// The scope is `request`, so an operator's local `nodes.ipc` entry is the
/// endpoint this consumer gets. `capability` is the caller's answer to how
/// that endpoint is dialed: the boot never assumes a transport, so the same
/// join serves an HTTP node, a WS node, and a unix socket. The chain is
/// handed to the capability alongside the endpoint, so an implementation can
/// bind the provider it builds; [`resolve_backrun_boot`] is where this scope's
/// own verification happens.
///
/// # Errors
///
/// [`BackrunBootError::SessionChain`] when no layer named the session chain
/// (the message names every layer consulted), or
/// [`BackrunBootError::NodeJoin`] when the resolved chain's request endpoint
/// has no layer at all (the message is the resolver's, which names the chain,
/// every layer, and every transport it consulted), or when the capability
/// could not dial the endpoint it resolved.
pub async fn resolve_backrun_node_join(
    loaded: &degenbot_config::LoadedConfig,
    cli_chain_id: Option<&str>,
    capability: Arc<dyn NodeCapability>,
) -> Result<BackrunNodeJoin, BackrunBootError> {
    let chain_id = degenbot_config::resolve_chain_id(loaded, cli_chain_id)
        .map_err(|error| BackrunBootError::SessionChain(error.to_string()))?
        .value;
    let rpc_url = degenbot_config::resolve_node_request_uri(
        loaded,
        chain_id,
        &degenbot_config::NodeOverrides::new(),
    )
    .map_err(|error| BackrunBootError::NodeJoin(error.to_string()))?
    .value;
    let provider = capability
        .request_provider(&rpc_url, chain_id)
        .await
        .map_err(|reason| BackrunBootError::NodeJoin(format!("{rpc_url}: {reason}")))?;
    Ok(BackrunNodeJoin {
        rpc_url,
        provider,
        chain_id,
        capability,
    })
}

/// The driver's boot recipe: the process config, the session's head
/// subscription, and the boot-resolved strategy kit + run-artifact scope.
///
/// The driver has exactly ONE boot path — [`Self::into_driver_future`]. The
/// boot may poll it inline (a driver panic still unwinds the process)
/// and a `StrategyHost` spawns it as a driver task (a panic becomes a tombstone
/// at the task boundary), so two boots cannot
/// drift apart.
pub struct BackrunBoot {
    strategy: BackrunStrategyBoot,
    head_source: HeadSubscription,
    /// The driver's run-artifact root inside a multi-strategy host, so this
    /// driver's journal never collides with another strategy's. `None` keeps
    /// the process-global state root for the standalone single-strategy
    /// driver (strict parity with any direct caller).
    namespace_root: Option<PathBuf>,
    /// The sign-time nonce seam: the one issuer every runtime shape stamps
    /// through. The boot is a host of size N around its own authority; a hosted
    /// driver receives the host's shared nonce lane.
    nonce_lane: Arc<NonceLane<SubmissionLedger>>,
    stream: Option<PendingTxStream>,
}

impl BackrunBoot {
    /// The driver's loop future: it drives [`BackrunDriver::start`] to its
    /// terminal return and reports a clean stop to the host.
    pub fn into_driver_future(self, stop: StopLatch) -> DriverFuture {
        let Self {
            strategy,
            head_source,
            namespace_root,
            nonce_lane,
            stream,
        } = self;
        Box::pin(async move {
            if let Some(error) = strategy.boot_error.clone() {
                stop.close();
                return DriverExit::Halted(format!("backrun driver boot refused: {error}"));
            }
            let handle = match BackrunDriver::start(
                strategy,
                head_source,
                namespace_root,
                nonce_lane,
                stream,
                stop.clone(),
            )
            .await
            {
                Ok(handle) => handle,
                Err(error) => {
                    stop.close();
                    return DriverExit::Halted(format!("backrun driver boot refused: {error}"));
                }
            };
            driver_exit(handle.wait().await)
        })
    }
}

/// The host's exit vocabulary for one loop end: only a wiring failure leaves
/// a tombstone, and it names its cause.
#[must_use]
pub(super) fn driver_exit(end: LoopEnd) -> DriverExit {
    match end {
        LoopEnd::Requested | LoopEnd::Completed => DriverExit::Stopped,
        LoopEnd::Failed(cause) => DriverExit::Halted(cause),
    }
}

/// Resolve every backrun boot fact once for a process.
///
/// The connector DB is opened exactly once, for the chain its node join named.
/// The returned value owns the held handle and the frozen registry; concrete
/// ecosystem products only derive their kit and policy over those shared facts.
///
/// A database that cannot serve that chain yields a product carrying a
/// [`BackrunBootError::ConnectorIndex`] rather than an empty registry the
/// driver would run on.
#[must_use]
pub async fn resolve_backrun_boot(
    config: Arc<degenbot_config::BotConfig>,
    db_path: PathBuf,
    join: BackrunNodeJoin,
) -> BackrunBootResources {
    let chain_id = join.chain_id;
    // The endpoint is bound to the chain the join already resolved, so the
    // guard reads `join.chain_id` rather than resolving a chain of its own:
    // a second resolution could name a different chain than the connector
    // index below loads. Only a disagreement refuses — an endpoint that
    // cannot be reached is the same inconclusive-at-boot case the layout
    // probe treats as "unverified this boot", and a hermetic boot has no
    // node at all.
    let binding = join.provider.bind_to_chain(chain_id).await;
    match binding {
        Ok(()) => {}
        Err(degenbot_core::errors::ProviderError::ChainMismatch { actual, .. }) => {
            return BackrunBootResources {
                boot_error: Some(BackrunBootError::ChainMismatch {
                    chain_id,
                    actual,
                    endpoint: join.rpc_url.clone(),
                }),
                config,
                join: Some(join),
                connector_db: None,
                connector_held: None,
                token_catalog: None,
                registry: empty_registry(),
            };
        }
        Err(error) => {
            tracing::warn!(
                chain_id,
                %error,
                "chain binding unverified this boot - the node could not be asked which chain it serves"
            );
        }
    }
    // The roster is read for the chain the join resolved, and every load
    // filters by it: a database built for another chain yields an EMPTY
    // index rather than an error, so the emptiness check in the roster is
    // what turns a wrong-chain database into a refusal instead of a
    // well-formed, wrong boot.
    let Ok(chain_column) = i64::try_from(chain_id) else {
        return BackrunBootResources {
            config,
            join: Some(join),
            connector_db: None,
            connector_held: None,
            token_catalog: None,
            registry: empty_registry(),
            boot_error: Some(BackrunBootError::ConnectorIndex {
                chain_id,
                path: db_path.display().to_string(),
                reason: OVERSIZED_CHAIN_COLUMN_REASON.to_string(),
            }),
        };
    };
    let roster = load_chain_roster(&db_path, chain_id, chain_column, &join, &config).await;
    BackrunBootResources {
        config,
        join: Some(join),
        connector_db: roster.connector_db,
        connector_held: roster.connector_held,
        token_catalog: roster.token_catalog,
        registry: roster.registry,
        boot_error: roster.boot_error,
    }
}

/// The empty registry a refusing or database-less boot hands the host: a
/// coherent product, never a fabricated roster.
fn empty_registry() -> Arc<RouteRegistry> {
    Arc::new(RouteRegistry::new(V2ConnectorIndex::default()))
}

/// Why an index with no rows is a refusal rather than an empty lane: the
/// database answered, and what it holds is not this chain's connectors.
const EMPTY_CHAIN_ROSTER_REASON: &str =
    "the database holds no pools for this chain (a database built for another chain, or one \
     whose discovery has not run)";

/// Why a chain id the DB cannot address is a refusal rather than a truncated
/// read: a partial chain is not a chain.
const OVERSIZED_CHAIN_COLUMN_REASON: &str =
    "the connector DB stores chain ids in a signed column that cannot hold this chain id";

/// One chain's connector roster: the frozen registry, the held DB, and the
/// refusal when the database cannot serve the chain. Every load filters by the
/// same chain, so this value can never merge two chains' rows.
struct ChainRoster {
    registry: Arc<RouteRegistry>,
    connector_db: Option<Arc<DegenbotDb>>,
    connector_held: Option<Arc<HeldRead<Observe>>>,
    token_catalog: Option<Arc<TokenCatalog>>,
    boot_error: Option<BackrunBootError>,
}

/// Read `chain_id`'s roster out of the boot's database.
///
/// An absent or unopenable database degrades to the discovery-shut lane (a
/// process that has not run discovery yet is a normal boot); a database that
/// opens and then cannot answer for the configured chain is a refusal, because
/// the only ways to get there are a wrong-chain database or a database whose
/// schema the load cannot read.
async fn load_chain_roster(
    db_path: &Path,
    chain_id: u64,
    chain_column: i64,
    join: &BackrunNodeJoin,
    config: &degenbot_config::BotConfig,
) -> ChainRoster {
    let mut connector_db = None;
    let mut connector_held = None;
    let mut token_catalog = None;
    let mut registry = empty_registry();
    let mut boot_error = None;
    if db_path.is_file() {
        match DegenbotDb::open(db_path) {
            Ok((db, _)) => match read_connector_roster(&db, db_path, chain_column, join).await {
                Ok((ix, _catalog)) if ix.is_empty() => {
                    tracing::error!(
                        chain_id,
                        path = %db_path.display(),
                        "connector index has no rows for the configured chain - lane refused"
                    );
                    boot_error = Some(BackrunBootError::ConnectorIndex {
                        chain_id,
                        path: db_path.display().to_string(),
                        reason: EMPTY_CHAIN_ROSTER_REASON.to_string(),
                    });
                }
                Ok((mut ix, catalog)) => {
                    if let Err(probe) = ix.verify_sampled_layouts(&join.provider).await {
                        tracing::error!(
                            chain_id,
                            probe = %probe,
                            "V3 fork layout probe FAILED - lane refused until the fork table is fixed"
                        );
                        boot_error = Some(BackrunBootError::V3ForkLayout {
                            chain_id,
                            reason: probe,
                        });
                    } else {
                        tracing::info!(
                            "v3 fork layout probe: sampled layouts agree with the chain"
                        );
                        ix.set_ranker(Arc::new(OnChainLiquidityRanker::new(Arc::clone(
                            &join.provider,
                        ))));
                        let next_registry = Arc::new(RouteRegistry::new(ix));
                        tracing::info!(
                            edges = next_registry.index().len(),
                            "connector index loaded"
                        );
                        report_rank_evidence(next_registry.index(), &catalog, config).await;
                        match connector_held_read(db_path, chain_id) {
                            Ok(held) => {
                                registry = next_registry;
                                connector_db = Some(Arc::new(db));
                                connector_held = Some(held);
                                token_catalog = Some(Arc::new(catalog));
                            }
                            Err(refusal) => boot_error = Some(refusal),
                        }
                    }
                }
                Err(reason) => {
                    tracing::error!(
                        chain_id,
                        reason,
                        path = %db_path.display(),
                        "connector index load failed - lane refused"
                    );
                    boot_error = Some(BackrunBootError::ConnectorIndex {
                        chain_id,
                        path: db_path.display().to_string(),
                        reason,
                    });
                }
            },
            Err(error) => {
                tracing::warn!(
                    error = %error,
                    path = %db_path.display(),
                    "DEGENBOT_DB_PATH unopenable - lane disabled"
                );
            }
        }
    } else {
        tracing::debug!(path = %db_path.display(), "connector DB absent - lane disabled");
    }

    ChainRoster {
        registry,
        connector_db,
        connector_held,
        token_catalog,
        boot_error,
    }
}

/// Report whether the deep `USDC`/`WETH` pair tops the loaded index's ranking,
/// when either backrun facet asked for rank evidence. Evidence is diagnostic
/// only: a failure logs and the loaded index stands.
async fn report_rank_evidence(
    index: &V2ConnectorIndex,
    catalog: &TokenCatalog,
    config: &degenbot_config::BotConfig,
) {
    if !(config.strategy.mevblocker_backrun.rank_evidence
        || config.strategy.txpool_backrun.rank_evidence)
    {
        return;
    }
    match degenbot_substrate::connector_index::deep_pair_ranking_evidence(index, catalog).await {
        Ok(()) => tracing::info!("rank evidence: deep USDC/WETH pair tops the ranking"),
        Err(error) => tracing::warn!(evidence = %error, "rank evidence FAILED"),
    }
}

/// The connector DB's frozen cut, or the typed refusal when the database opens
/// but cannot serve one (an exclusive maintenance hold, or a schema this binary
/// does not read).
fn connector_held_read(
    db_path: &Path,
    chain_id: u64,
) -> Result<Arc<HeldRead<Observe>>, BackrunBootError> {
    HeldRead::open(db_path)
        .map(|(held, _)| Arc::new(held))
        .map_err(|error| BackrunBootError::ConnectorIndex {
            chain_id,
            path: db_path.display().to_string(),
            reason: format!("the connector DB cannot serve a held read: {error}"),
        })
}

/// The whole connector roster for `chain_id` and the chain's token catalog:
/// the V2, V3, V4 and unsupported-family populations and every token row read
/// as ONE frozen cut through a chain-only observation session, then projected
/// onto the index.
///
/// The catalog rides this transaction because the frame pipeline resolves token
/// ids and addresses against it for the process's lifetime: read here, the
/// joins and the index edges describe one snapshot, and no frame pays a read.
///
/// The chain's head evidence is acquired from the production observation
/// provider BEFORE the read transaction opens, so no RPC can run inside
/// `SQLite` and the session is gone before the layout probe and the ranker
/// attach. A boot whose node does not answer still reads its database — an
/// offline boot has always built the lane from the file — through the explicitly
/// named unobserved door, and the session then reports that it observed nothing
/// rather than fabricating a head.
///
/// # Errors
///
/// The scope or session refusal, carrying the database's own message.
async fn read_connector_roster(
    db: &DegenbotDb,
    db_path: &Path,
    chain_id: i64,
    join: &BackrunNodeJoin,
) -> Result<(V2ConnectorIndex, TokenCatalog), String> {
    let scope = PoolChainScope::chain(db_path, chain_id).map_err(|error| error.to_string())?;
    let observation = match Observation::acquire(&AlloyObservationProvider::new(
        AlloyProvider::clone(&join.provider),
    ))
    .await
    {
        Ok(observation) => Some(observation),
        Err(error) => {
            tracing::warn!(
                chain_id,
                %error,
                "connector roster read unobserved this boot: the node answered no head"
            );
            None
        }
    };
    let (roster, catalog) = match observation {
        Some(observation) => db.observe_pool_chain(&scope, observation, |session| {
            Ok((session.connector_roster()?, session.token_catalog()?))
        }),
        None => db.read_pool_chain(&scope, |session| {
            Ok((session.connector_roster()?, session.token_catalog()?))
        }),
    }
    .map_err(|error| error.to_string())?;
    Ok((V2ConnectorIndex::from_connector_roster(&roster), catalog))
}

impl BackrunBootResources {
    /// Build an unresolved product for a host whose node join is absent.
    /// The host still receives a coherent empty registry, and the driver
    /// reports the same typed node-join halt at its driving edge.
    #[must_use]
    pub fn unresolved(config: Arc<degenbot_config::BotConfig>, error: BackrunBootError) -> Self {
        Self {
            config,
            join: None,
            connector_db: None,
            connector_held: None,
            token_catalog: None,
            registry: Arc::new(RouteRegistry::new(V2ConnectorIndex::default())),
            boot_error: Some(error),
        }
    }
}

/// Which per-ecosystem backrun composition a boot constructs. The two
/// compositions are distinct concrete types; this value only routes a boot to
/// the right facet.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum BackrunEcosystem {
    /// The `MEVBlocker` private-auction composition.
    Mevblocker,
    /// The builder-relay composition: the chain node txpool feed plus the
    /// Flashbots-compatible relay fan-out.
    Txpool,
}

impl BackrunEcosystem {
    /// Build the composition's driver config from its facet.
    #[must_use]
    fn config(self, cfg: &degenbot_config::BotConfig, rpc_url: String) -> BackrunConfig {
        match self {
            Self::Mevblocker => MevblockerBackrun::from_config(cfg, rpc_url).into_config(),
            Self::Txpool => TxpoolBackrun::from_config(cfg, rpc_url).into_config(),
        }
    }
}

/// What one frame-trace sink installation did.
#[derive(Debug, Clone, PartialEq, Eq)]
enum FrameTraceSink {
    /// This boot owns the process-global sink at this path.
    Installed(PathBuf),
    /// Another driver already owns the sink; this arm's frames are NOT written
    /// to the first arm's session directory.
    AlreadyOwnedBy(PathBuf),
    /// Minting the directory or publishing the sink failed.
    Failed,
}

/// Install the process-global frame-trace sink: one session artifact
/// directory under `logging.runs_dir` per driver boot. The JSONL records
/// every frame's replay/extract/admit/decision story. At-most-once per process:
/// a second hosted ecosystem cannot steal the sink, and the drop of ITS trace
/// is stated by return value + WARN instead of silently borrowing the first.
#[expect(
    clippy::trivially_copy_pass_by_ref,
    reason = "ecosystem names the engine directory without consuming it"
)]
fn install_frame_trace_sink(ecosystem: &BackrunEcosystem) -> FrameTraceSink {
    install_frame_trace_sink_under(None, ecosystem)
}

#[expect(
    clippy::trivially_copy_pass_by_ref,
    reason = "ecosystem names the engine directory without consuming it"
)]
fn install_frame_trace_sink_under(
    root: Option<&Path>,
    ecosystem: &BackrunEcosystem,
) -> FrameTraceSink {
    if let Some(existing) = degenbot_runs::trace_jsonl_default() {
        tracing::warn!(
            ecosystem = ?ecosystem,
            owned_by = %existing.display(),
            "frame-trace sink already owned by another driver; this arm's frame trace is dropped rather than written into the first arm's session"
        );
        return FrameTraceSink::AlreadyOwnedBy(existing.to_path_buf());
    }
    let engine = match ecosystem {
        BackrunEcosystem::Mevblocker => "backrun-mevblocker",
        BackrunEcosystem::Txpool => "backrun-peer",
    };
    let run = match root {
        Some(root) => degenbot_runs::RunDirectory::create_in(root, engine),
        None => degenbot_runs::RunDirectory::create(engine),
    };
    match run {
        Ok(run) => {
            if publish_trace_sink(&run) {
                FrameTraceSink::Installed(run.trace_jsonl_path().to_path_buf())
            } else {
                FrameTraceSink::Failed
            }
        }
        Err(error) => {
            tracing::warn!(%error, "frame-trace artifact directory failed - JSONL capture disabled");
            FrameTraceSink::Failed
        }
    }
}

/// Publish `run`'s trace path as the process-global sink; a refused install
/// (another publisher won the race) is a WARN and `false`, never a success
/// line claiming capture is live.
fn publish_trace_sink(run: &degenbot_runs::RunDirectory) -> bool {
    if degenbot_runs::set_trace_jsonl_default(run.trace_jsonl_path().to_path_buf()) {
        tracing::info!(
            path = %run.session_dir().display(),
            "frame trace artifact session created"
        );
        true
    } else {
        tracing::warn!(
            path = %run.session_dir().display(),
            "frame-trace artifact session created but the trace sink install was refused; JSONL capture disabled"
        );
        false
    }
}

/// Assemble a runnable driver from the strategy-owned boot product.
///
/// The standalone and hosted paths call this same function. It performs no
/// registry, DB, node, or per-ecosystem resolution; those facts were already
/// composed by [`resolve_backrun_boot`] and [`BackrunBootResources`].
#[must_use]
pub fn backrun_boot(
    strategy: BackrunStrategyBoot,
    head_source: HeadSubscription,
    namespace_root: Option<PathBuf>,
    nonce_lane: Arc<NonceLane<SubmissionLedger>>,
    stream: Option<PendingTxStream>,
) -> BackrunBoot {
    install_frame_trace_sink(&strategy.ecosystem);
    BackrunBoot {
        strategy,
        head_source,
        namespace_root,
        nonce_lane,
        stream,
    }
}

/// The spawn factory a `StrategyHost` registers for a concrete backrun
/// strategy. The product is moved into the factory once; starting the driver
/// never reopens the DB or reconstructs its registry.
pub fn backrun_spawn_factory(
    strategy: BackrunStrategyBoot,
    head_source: HeadSubscription,
    nonce_lane: Arc<NonceLane<SubmissionLedger>>,
    stream: Option<PendingTxStream>,
) -> DriverSpawnFactory {
    Box::new(move |start: DriverStart| {
        let DriverStart { lane, stop } = start;
        stop.declare(StopPosture::Drained);
        let namespace_root = lane.map(|ns| ns.root().to_path_buf());
        Box::pin(async move {
            backrun_boot(strategy, head_source, namespace_root, nonce_lane, stream)
                .into_driver_future(stop)
                .await
        })
    })
}

#[cfg(test)]
#[expect(clippy::unwrap_used, clippy::expect_used)]
mod trace_install_tests {
    use super::*;

    /// The install mints a session directory + seeds `trace.jsonl`, and the
    /// second ecosystem's boot cannot steal the at-most-once sink: it reports
    /// the drop by typed outcome and log instead of silently sharing the first.
    #[test]
    fn install_marks_the_session_and_is_first_driver_wins() {
        let root = tempfile::tempdir().unwrap();
        let installed =
            install_frame_trace_sink_under(Some(root.path()), &BackrunEcosystem::Mevblocker);
        let first = degenbot_runs::trace_jsonl_default()
            .map(std::path::Path::to_path_buf)
            .expect("install installs a session trace default");
        assert_eq!(installed, FrameTraceSink::Installed(first.clone()));
        assert!(
            first.is_file(),
            "trace.jsonl seeded on disk: {}",
            first.display()
        );
        assert!(first.to_string_lossy().contains("backrun-mevblocker"));

        let second = install_frame_trace_sink_under(Some(root.path()), &BackrunEcosystem::Txpool);
        assert_eq!(
            second,
            FrameTraceSink::AlreadyOwnedBy(first.clone()),
            "the second arm's dropped trace is an observable outcome"
        );
        let after = degenbot_runs::trace_jsonl_default()
            .map(std::path::Path::to_path_buf)
            .expect("the default stays installed");
        assert_eq!(
            first, after,
            "second ecosystem's boot must not steal the sink"
        );

        let other_root = tempfile::tempdir().unwrap();
        let run = degenbot_runs::RunDirectory::create_in(other_root.path(), "backrun-peer")
            .expect("run directory mints");
        assert!(
            !publish_trace_sink(&run),
            "a refused sink publish reports false instead of claiming capture is live"
        );
        assert_eq!(
            degenbot_runs::trace_jsonl_default().map(std::path::Path::to_path_buf),
            Some(first),
            "the existing owner stays the sink after a refused publish"
        );
    }
}
