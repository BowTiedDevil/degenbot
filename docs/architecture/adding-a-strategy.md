# Adding a strategy family — the landed-seam runbook

The implementer's conductor for adding the next strategy family to the
Phase-C substrate. It is written from the code that exists, not from the design
docs: every signature is copied from the tree, and every claim a future reader
could dispute carries a `file:line` anchor.

Cross-links: [ADR-054](../adr/ADR-054-strategy-plumbing-surface.md) (the frame
evidence seams), [ADR-057](../adr/ADR-057-strategy-host.md) (the strategy host),
and [ADR-067](../adr/ADR-067-strategy-substrate-home.md) (the substrate home).
The seam-map page (`docs/architecture/strategy-seams.md`) was removed in the
stale-docs cleanup `9e8db621e` and is recoverable from git history. The
proof-gate mock that exercises this
runbook's host path lives at
`rust/crates/engine/degenbot-submission/tests/mock_third_family.rs`.

## 0. Pick the reaction kind first

A strategy picks exactly one reaction kind (ADR-055; `GLOSSARY.md`
"Strategy reaction kinds").

- **Pending-transaction**: implement `PendingTxReaction`
  (`rust/crates/engine/degenbot-strategy/src/pending_tx.rs:68`). Its stages are
  `admit` (`:80`), `discover` (`:99`), `evaluate` (`:111`), `compose` (`:121`),
  `decide` (`:134`), threaded by the neutral artifacts `ComposedIntent` (`:45`)
  and `Decided` (`:56`). `BackrunStrategy` is the reference.
- **Settled-block**: react to sealed blocks through the block pump /
  `StageHandlers` seam. Settlement arbitrage is the only one, and its product
  types are deliberately settlement-shaped; the ADR-018 generalization is
  on-demand (ADR-054).

The host is reaction-kind-agnostic: it registers a *driver* (a runnable loop), not
a strategy trait object. `StrategyHost` never names a family
(`strategy_host.rs:1-30`).

**Evidence / Keeps / Retires**

- Evidence: reaction kind is an existing `GLOSSARY.md` term, and
  `PendingTxReaction` is the only landed family trait
  (`pending_tx.rs:68`).
- Keeps: the two-kind split and the `admit → discover → evaluate → compose →
  decide` stage vocabulary.
- Retires: describing the strategy unit as a "lane" or "sidecar"
  (the removed seam map — stale-docs cleanup `9e8db621e`, recoverable from git
  history).

## 0.1 State provisioning — the boot-resolved `StrategyKit`

Pool-state provisioning is a plane capability (ADR-061), not machinery a
strategy builds. The boot resolves one `StrategyKit` per strategy
(`StrategyKit::resolve`,
`rust/crates/engine/degenbot-strategy/src/strategy_kit.rs`) and hands it to the spawn
factory; a strategy composes `kit.provision.ingress` (the one
`PoolIngress` seam, all three families) and `kit.discovery` (frozen registry +
startup graph), and never an ingress it constructed itself.

Tick maps enter the planning sandbox only through the sealed `TickMapSeed`
boundary (`rust/crates/foundation/degenbot-substrate/src/planning.rs`): the `Db` and
`Chain` provenance constructors are crate-private to the substrate crate and minted by
`PoolIngress`. Every admission crosses the ingress's one `admit` entry with a
family-tagged `PoolAdmission` request (`V2` registers in place; `V3`/`V4`
carry their `slot0` state, either read at head by the ingress or carried from a
replayed post-state, plus an explicit-or-replay origin); a strategy cannot
fabricate a sparse ladder or call `Workspace::register_with_state` directly.

Verification is a typed policy the boot resolves once and the kit carries
(`StrategyKit::verify_level`), passed as an argument to every `admit` call:
`VerifyLevel` (default `bootstrap`) with `strict` / `off` alternatives. The
shared full liquidity-map verifier is a deep module in `degenbot-rpc`; V4
verification targets `PoolManager` + `PoolId`, while `StateView` remains
optional scalar/bootstrap configuration. Integrity is distinct from sampling and
**unconditional** — the Tracked self-contradiction abort and the two-stamp
liquidity clock run under every level, so `off` never means "proceed on a
self-contradictory map".

## 1. Admission — the `StrategyHost` FSM

A family is admitted as a driver FSM instance. The operator-facing verbs
(`rust/crates/engine/degenbot-bot/src/strategy_host.rs`):

```rust
pub fn register(&mut self, id: impl Into<StrategyId>, facet: FacetStatus)
    -> Result<(), HostError>;                                  // :707
pub fn enable(&mut self, id: &StrategyId) -> Result<DriverPose, HostError>; // :735
pub fn start(&mut self, id: &StrategyId) -> Result<DriverPose, HostError>;  // :756
pub fn halt(&mut self, id: &StrategyId, detail: impl Into<String>)
    -> Result<(), HostError>;                                  // :774
pub fn disable(&mut self, id: &StrategyId) -> Result<(), HostError>;        // :796
pub fn state_of(&self, id: &StrategyId) -> Option<DriverPose>;              // :974
```

`DriverPose` (`:41`) is the authoritative lifecycle:

```text
Registered ──enable()──► Enabled ──start()──► Running ──stop()──► Stopped
                                                  │
                                                  └──halt()──► Halted
Registered/Enabled/Running/Stopped ──disable()──► Disabled
```

- Operator verbs are `register`, `enable`, `disable`; driver-originated moves are
  `start` and `halt`. The transition functions are `on_enable` (`:92`),
  `on_start` (`:105`), `on_halt` (`:118`), `on_stop` (`:132`), `on_disable`
  (`:145`), each returning a typed `FsmDecline` (`:68`) rather than panicking.
- `Halted` and `Disabled` are terminal tombstones: `is_terminal` (`:61`),
  `disable` refuses them (`DisableRejectsTerminal`), and nothing restarts a name
  but a fresh process.
- `Stopped` is **not** terminal: it is where a loop that returned cleanly lands,
  and the record is still disableable. The fold that produces it is
  `record_driver_exit` (`:926`) reached only through `drive_and_fold` (`:954`)
  or `HostSupervisor` (`:993`), so no caller re-implements the await-then-fold
  ritual.
- Enabling an unknown name is `HostError::UnknownStrategy`; a registered name
  with no booted facet is `HostError::UnconfiguredStrategy`
  (`FacetStatus` `:260`, `HostError` `:304`).

**Evidence / Keeps / Retires**

- Evidence: `DriverPose` at `strategy_host.rs:41`; the Python-facing vocabulary
  is mapped in `rust/crates/shells/degenbot-python/src/bot/engine/strategy.rs:30-40`.
- Keeps: the operator state names `registered`/`enabled`/`running`/`stopped`/
  `halted`/`disabled`, and the frozen-tombstone rule.
- Retires: `DriverState` as a type name (it survives only in ADR-057 prose);
  `DriverExit::Stopped` as an untyped no-op; auto-restart of a tombstone.

## 2. The runtime edge — spawn factory and driving

A family that owns a loop attaches a once-only factory and lets the host boot it.
The attach lives in the session boot (`degenbot-bot/src/bot_core/session_boot.rs`),
which owns the whole mint → register → attach → install → start order for both
consumers (the `PyO3` shell and a pure-Rust `cargo add degenbot` consumer):

```rust
pub fn attach_spawn(&mut self, id: &StrategyId, spawn: DriverSpawnFactory)
    -> Result<(), HostError>;                                  // :845
pub fn start_driving(&mut self) -> Result<Vec<DriverTask>, HostError>; // :879
pub async fn drive_and_fold(&mut self, task: DriverTask) -> Result<(), HostError>; // :954
```

`DriverSpawnFactory` (`:486`) is a `FnOnce(Option<LaneNamespace>) -> DriverFuture`
(must be `Send`); `DriverFuture` (`:388`) is a non-`Send` pinned future, because a
lane's replay stack is single-threaded. `start_driving` polls each enabled,
factory-bearing driver under the **ambient multi-thread runtime**
(`degenbot_core::runtime::get_runtime`) via `spawn_blocking` + `block_on`, then
moves the record to `Running` (`:879-925`). Every enabled driver carries a
factory by the start boundary; an enabled record with no loop is refused
(`HostError::MissingSpawn`) rather than skipped. The settlement arm's factory is
the engine pump session's lifetime (`degenbot-bot/src/arb_engine/settlement_driver.rs`),
so that arm starts, stops, and halts through the same FSM while its block clock
stays the one pump the consumer arms.

**Evidence / Keeps / Retires**

- Evidence: factory/host split at `strategy_host.rs:845-925`; the ambient-runtime
  reason is pinned by
  `rust/crates/engine/degenbot-submission/tests/hosted_driver_ambient_runtime.rs`.
- Keeps: "the host decides which drivers run; a driver owns its loop".
- Retires: booting a driver inline on a dedicated current-thread runtime (it
  fails `BlockingAsyncDb::new`).

## 3. The nonce lane — sign-time issuance over one authority

The lane lives beside the authority (`rust/crates/foundation/degenbot-substrate/src/nonce.rs`),
and the **authority mints it**: `NonceAuthority::mint_lane` is the only
constructor, so the binding to the issuance owner is the owner's to hand out.

```rust
pub fn mint_lane<L: NonceLedger>(self: &Arc<Self>, strategy: impl Into<StrategyId>,
                                 ledger: Arc<L>, policy: LanePolicy) -> NonceLane<L>;
pub fn stamp(&self) -> Result<NonceLease, DeclineKind>;
pub fn record_signed(&self, lease: &NonceLease, target: B256, bundle_hash: B256,
                     built_at_head: u64, replaces: Option<B256>) -> Result<(), L::Decline>;
pub fn record_broadcast(&self, lease: &NonceLease) -> Result<(), L::Decline>;
pub fn release(&self, lease: &NonceLease) -> Result<u64, DeclineKind>;
pub fn release_broadcast(&self, nonce: u64) -> Result<u64, DeclineKind>;
pub fn record_hold(&self, lease: &NonceLease, fees: HeldFees, at_head: u64)
    -> Result<DeliveryHold, DeclineKind>;
pub fn release_hold(&self, nonce: u64) -> Result<DeliveryHold, DeclineKind>;
pub fn replace(&self, fees: HeldFees) -> Result<NonceLease, DeclineKind>;
```

`LanePolicy` carries the lane's per-strategy governance: its **hold window** (how
long an unresolved delivery freezes the nonce it was signed against — settlement
and speculative arms price a slot-minute differently) and its **census label**,
a `&'static` value from the closed `StrategyName` vocabulary so the delivery
telemetry's label set stays compile-time.

The ledger arrives as the caller's type behind the `NonceLedger` trait (also
substrate): stamp recording and its promotion to broadcast are the two writes a
lane makes, and naming no submission type is what lets the substrate crate own
the lane. `SubmissionLedger` implements the trait; the composition root that owns
the concrete ledger supplies it. A hosted strategy mints off the host's one
authority — `host.nonce().mint_lane("<name>", ledger, policy)` — the same
constructor every other caller uses.

A delivery attempt whose fate is unknown parks a **delivery-unknown hold** on
both books (`record_hold` on the authority, the ledger record in
`DeliveryUnknown`): the nonce stays occupied and carries the signed bytes' fee
caps. `stamp()` then declines with `DeclineKind::DeliveryUnknownHold` — the lane
never silently re-signs over a possibly-live transaction — until chain evidence
clears the hold or the lane reprices through `replace`, which requires fees that
dominate the held transaction's under the standard replacement bump. The head
sweep (`HeadReconciliation`) releases expired holds into replace-or-dominate and
releases leases the chain has already passed.

`stamp()` is the only issuance entry. It calls `NonceAuthority::lease`, which
returns the **lowest free nonce at or above the confirmed chain nonce** so leases
and broadcasts stay a contiguous prefix. One outstanding lease per strategy
(`DeclineKind::StrategyLeaseOutstanding`); a tracked reservation below the
confirmed nonce is `DeclineKind::BelowChainNonce`.
`release_lease` frees only the lane's own stale lease; `release_strategy` clears
leases **and** broadcasts and belongs to the host's halt/disable edges;
`release_broadcast` is the monitor-expiry escape hatch that re-opens a broadcast
that will never land. Head moves enter the authority through `set_confirmed_reorg`
only — a forward move lands confirmed broadcasts, a rewind restores reorged
broadcasts and returns `ReorgAdvisory`s. A sign path that read the account's next
nonce seeds the clock with `observe_confirmed` (forward-only: it never revokes a
live lease), because the per-head refresh is gated on outstanding work.

**Evidence / Keeps / Retires**

- Evidence: the mint and `stamp` in `degenbot-substrate/src/nonce.rs`; its
  contiguity proptest; the two-strategy lane tests beside it
  (`two_strategies_minted_from_one_authority_stamp_a_contiguous_prefix`,
  `a_rewind_advises_the_minted_lane_whose_lease_it_revoked`).
- Keeps: `stamp()` as the one sign-time entry; lowest-free contiguous
  reservation; typed declines.
- Retires: `NonceSource` (the deleted `Dispatcher { start } | Authority(lane)`
  switch); a private reservation table; Python-computed operator nonces; a lane
  constructed anywhere but the authority.

## 4. The ledger attach and typed head notices

The per-strategy ledger is the head feed's submission-truth arm. The session boot
attaches it to the host with a trait object, because `degenbot-bot` cannot name
the submission crate — the composition root builds the reconciler and hands it
over as a value:

```rust
pub fn attach_reconciler(&mut self, reconciler: Arc<dyn HeadReconciler>); // strategy_host.rs:623
pub fn subscribe_head(&self, id: &StrategyId, sink: UnboundedSender<HeadNotice>)
    -> Result<(), HostError>;                                  // :632
pub fn on_head(&self, confirmed: u64) -> Vec<HeadNotice>;      // :673
```

`SubmissionLedger` implements `HeadReconciler` (`submission_ledger.rs:541`);
`reconcile` (`:673`) closes each non-terminal record against `(confirmed,
outstanding)`:

| Record position | Classification | `StrategyNotice` |
|---|---|---|
| `nonce < confirmed` | Landed | `Landed` |
| `nonce >= confirmed` and not outstanding | Stale | `Stale` |
| outstanding, immediate predecessor neither confirmed nor outstanding | Orphaned | `Orphaned { fillable_nonce }` |

`on_head` is the one head entry: it refreshes the authority reorg-safely, asks
the reconciler to reconcile, and delivers each typed `StrategyNotice`
(`strategy_host.rs:397`) only to the owning strategy
(`a_head_update_delivers_each_notice_only_to_its_owner`). The default reaction is
`HeadPolicy::on_notice` (`submission_ledger.rs:527`) → `PolicyAction` (`:483`):
re-stamp on `Orphaned`/`LeaseRevoked`, re-evaluate on `Stale`, retire on
`Landed`. A family feeds its own delivered notices through the policy; the
re-bid itself stays with the caller.

**Evidence / Keeps / Retires**

- Evidence: `impl HeadReconciler for SubmissionLedger` at
  `submission_ledger.rs:541`; the host delivery test at `strategy_host.rs` tests;
  the in-process two-strategy integration
  `two_strategies_drive_lowest_free_repackage_and_orphan_fill`.
- Keeps: one writer (`on_head`) with two value-identical consumers (return vec +
  per-strategy sinks).
- Retires: a driver calling `reconcile`/`set_confirmed_reorg` on its own and
  discarding the notices (the round-2 F2 residual).

## 5. Hub subscription — the typed reaction

There is **no** `ReactionKind::EachPoll`. The reaction vocabulary is the hub's
typed pending ring plus the head clock
(`rust/crates/foundation/degenbot-eventhub/src/`):

- `Hub::open_pending_tx_ring(source: PendingTxSource, capacity: NonZeroUsize) ->
  Result<(PendingTxPublisher, PendingTxView), HubError>` — one ring per source
  kind. The publisher is `Clone` (`push(PendingTx)` / `dropped()`); the view is
  NOT `Clone` (`drain() -> Vec<PendingTx>` / `dropped()` / `capacity()`), so one
  ring has exactly one drainer. A second open for a kind is refused.
- A hosted arm never opens a ring itself: `PendingTxPump::mint(&hub,
  PendingTxFeedConfig)` opens it from the config alone (the config names its
  source kind, so a mismatch is unrepresentable) and hands the arm its
  `PendingTxStream` — the ring's one view behind the pump that owns the feed's
  telemetry. A feed that is its own host (the Python eager path) opens a
  detached ring through `EagerBackrunFeed`.
- The head clock is the hub's own, not a ring: `Hub::claim_head_source() ->
  Result<HeadSender, AlreadyClaimed>` is the one permanent claim, and
  `Hub::subscribe_head() -> HeadSubscription` is infallible (`hub.rs`,
  `head.rs`).

The per-poll tick a strategy awaits is `HeadSubscription::changed()`
(`head.rs`); `head()`/`borrow_and_update()` read the current `Head` (number plus,
from a full header, its metadata). A subscription is live at the clock's current
value, so a late subscriber does not replay the current head as a new edge. A
family whose hub tick arrives **without** a mempool stream subscribes to the head
clock and never opens a pending ring; the mock pins exactly that
(`tests/mock_third_family.rs`). Pending-transaction strategies drain the typed
view of their own source kind's ring.

**Evidence / Keeps / Retires**

- Evidence: the typed `PendingTxPublisher`/`PendingTxView` pair behind the
  per-kind `Hub::open_pending_tx_ring`; the permanent `Hub::claim_head_source`
  and the infallible `Hub::subscribe_head` with its live-at-current-value
  subscription.
- Keeps: one ring per source kind; one drainer per ring; the hub is
  transport-pure.
- Retires: a per-call or per-registration policy choice; an untyped "reaction
  kind" enum; a union event type with a wrong-variant arm; treating the head tick
  as requiring a mempool source.

## 6. The three driver partitions (boot / loop / policy)

A family's driver is a facade over three partitions, by invariant
(`rust/crates/engine/degenbot-strategy/src/backrun_driver.rs:1-42`, the three-way split):

- `driver_boot` (`driver_boot.rs`) — the strategy-owned boot handoff. The one
  `resolve_backrun_boot(...)` owner opens the connector DB once and returns
  `BackrunBootResources`; each `BackrunStrategyBoot` derives its concrete kit
  and verification policy over those shared facts. Entry points are
  `backrun_boot(...)`, `backrun_spawn_factory(...)`, and
  `resolve_backrun_node_join(&loaded, cli_chain_id, capability)`. The join
  takes the session chain argument (resolved ONCE, then carried out on
  `BackrunNodeJoin::chain_id` for the connector index and the head feed) AND
  the caller's `NodeCapability` — the dialer for whatever transport the
  resolved endpoint names. A family never picks its own transport: an
  `ipc://` entry and a bare socket path are as valid a node join as an
  `http://` one, and an endpoint nothing can dial is a typed
  `BackrunBootError`, not a panic. A new family passes
  `AnyRequestTransport` (scheme-detected) or its own capability.
- `driver_loop` (`driver_loop.rs`) — the loop and every runtime surface it
  touches: `BackrunDriver::start(...)` returns a `DriverHandle` driving
  `LoopPhase`, or a `BackrunBootError` for an endpoint it cannot dial. The
  loop consumes the strategy boot product and host-minted hub; it does not
  reopen the DB or reconstruct a registry.
- `driver_policy` (`driver_policy.rs`) — the bid's economics: price reads,
  relay fan-out, bundle target. Pure reads/derivations, never lifecycle moves.

The facade `backrun_driver.rs` is 42 lines: module doc + `mod` declarations +
`pub use` re-exports, so `degenbot_strategy::backrun_driver::<item>` never
moves. A new family mirrors this shape: a boot module that resolves its
artifacts and mints a spawn factory, a loop module owning only its own runtime
state, and a policy module for its economics.

**Evidence / Keeps / Retires**

- Evidence: the facade is `backrun_driver.rs:1-42`; the partition headers state
  each module's invariant surface.
- Keeps: `backrun_boot`/`backrun_spawn_factory` and the standalone-vs-hosted
  shared `BackrunBootResources` product.
- Retires: `lane_root` (now `namespace_root`), `LaneBoot` (now `LoopBoot`),
  `DriverLifecycle`/`LifecycleDecline`/`LifecycleShared` (now
  `LoopLifecycle`/`LoopDecline`/`LoopShared`) — all renamed by the vocabulary
  sweep without changing crate-public reach.

## 7. Config — one facet per family

A family's operator surface is a typed schema facet, declared once
(`rust/crates/foundation/degenbot-config/src/schema.rs`):

```text
strategy StrategyConfig {
    settlement StrategySettlementConfig {}                      // :363
    mevblocker_backrun StrategyMevblockerBackrunConfig { ... }  // :369
    txpool_backrun StrategyTxpoolBackrunConfig { ... }              // :407
}
```

Each facet's `active` key is its activation; there is no single-arm
`strategy.name` selector (it is deliberately undeclared: an exported
`DEGENBOT_STRATEGY_NAME` is refused at the config boundary by
`RETIRED_ENV_NAMES`, pinned by
`retired_env_names_are_refused_at_the_config_boundary`, and the TOML spelling is
an undeclared key). To add a family: add a `StrategyName`
variant in `degenbot-strategy/src/strategy_plane.rs`, add a `StrategyXConfig`
facet struct with its keys, add the `strategy.<name>` row, and extend the schema
tests (`strategy_facets_are_declared_as_typed_sections`,
`strategy_activation_keys_parse_and_collapse_to_defaults`). The boot sets
`FacetStatus::{Configured, Unconfigured}` from the facet so `enable` fails loudly
on a name the config never configured.

**Evidence / Keeps / Retires**

- Evidence: the facets are declared exactly once
  (`strategy_facets_are_declared_as_typed_sections`); the retired
  `strategy.name` selector is refused at the config boundary by
  `RETIRED_ENV_NAMES` (`retired_env_names_are_refused_at_the_config_boundary`),
  and its TOML spelling is an undeclared key.
- Keeps: one declaration site; no strategy-scoped ad-hoc env reads outside the
  schema.
- Retires: parallel env-only strategy selection; the single-arm selector.

## 8. Python thinness rules

The PyO3 layer translates, never decides
(`rust/crates/shells/degenbot-python/src/bot/engine/strategy.rs:1-20`):

- Every admission/configured-ness/FSM decision is the Rust host's. A typed
  refusal maps to a typed exception (`map_host_error`, `:42`).
- The cockpit session phase is the host's `SessionPhase` table
  (`strategy_host.rs:169`), exposed as `session_phase_next` (`:59`); Python's
  `_Phase` translates the verdict and never authors legality (the session-phase consolidation
  surface).
- The Python driver shell's engine surface is declared once as
  `ENGINE_SEAM_MEMBERS` (`tests/fakes/engine.py:30`) and parity-bound against the
  real engine and the `.pyi` stub by
  `tests/arbitrage/test_engine_fake_parity.py`. A new Python surface is added
  only when a consuming site needs it; the fake and stub move in lockstep.

**Evidence / Keeps / Retires**

- Evidence: module doc at `strategy.rs:1-20`; `FakeEngine` (`engine.py:115`) and
  the parity test.
- Keeps: "Rust is the engine; Python is a driver shell".
- Retires: Python-derived FSM legality (`_Phase` if-chains); five divergent
  private engine doubles (one shared fake now).

## 9. The test-surface pattern

Pin every seam a family depends on at its own level:

- **Name-level pins** (`include_str!` textual scans): `tests/nonce_issuer_unified.rs`
  asserts `NonceSource` never reappears and every signing path stamps through a
  `NonceLane`.
- **Observability-name pins**: `tests/trace_default.rs` and
  `tests/trace_explicit.rs` pin emitted trace names.
- **Behavioral integration**: module `#[cfg(test)]` tests own the FSM tables and
  the host/ledger round-trips (`strategy_host.rs` tests,
  `submission_ledger.rs` `two_strategies_drive_lowest_free_repackage_and_orphan_fill`).
- **The proof-gate mock**: `tests/mock_third_family.rs` registers, enables, runs,
  and stops a mock family through the real host/seam path with no production
  edits, exercising admission declines, lane contiguity, ledger classification,
  the head tick without a mempool, and the session-stop surface.

**Evidence / Keeps / Retires**

- Evidence: `mock_third_family.rs`; `trace_default.rs`/`trace_explicit.rs`.
- Keeps: one fake bound to the real surface; behavioral pins.
- Retires: unbound private doubles; a seam pinned in only one language.

## 10. Worked checklist

1. Pick the reaction kind (§0).
2. Add the config facet + `StrategyName` variant + schema test (§7).
3. Implement the family body (`PendingTxReaction` or settled-block stage).
4. Add the driver partitions: a boot resolver + spawn factory (§6).
5. Bind the lane: `host.nonce().mint_lane("<name>", ledger.clone(), policy)` (§3),
   with the strategy's `LanePolicy` (hold window + census label).
6. Register the facet and attach the spawn in the boot (§1, §2).
7. Subscribe head notices and feed them through `HeadPolicy` (§4).
8. Pin the seams, including a mock-family integration test (§9), and update the
   engine fake parity if the Python surface moved (§8).

## Appendix — seam inventory

| Seam | File:line | Signature |
|---|---|---|
| Host register | `strategy_host.rs:707` | `register(id, FacetStatus) -> Result<(), HostError>` |
| Host enable | `strategy_host.rs:735` | `enable(&id) -> Result<DriverPose, HostError>` |
| Host start | `strategy_host.rs:756` | `start(&id) -> Result<DriverPose, HostError>` |
| Host halt | `strategy_host.rs:774` | `halt(&id, detail) -> Result<(), HostError>` |
| Host disable | `strategy_host.rs:796` | `disable(&id) -> Result<(), HostError>` |
| Host attach spawn | `strategy_host.rs:845` | `attach_spawn(&id, DriverSpawnFactory)` |
| Host driving edge | `strategy_host.rs:879` | `start_driving() -> Vec<DriverTask>` |
| Host stop fold | `strategy_host.rs:954` | `async drive_and_fold(DriverTask)` |
| Host reconciler attach | `strategy_host.rs:623` | `attach_reconciler(Arc<dyn HeadReconciler>)` |
| Host head entry | `strategy_host.rs:673` | `on_head(confirmed) -> Vec<HeadNotice>` |
| Session phase table | `strategy_host.rs:169` | `SessionPhase::{on_start,on_run,on_query,on_shutdown}` |
| Authority lease | `nonce_authority.rs:295` | `lease(&StrategyId) -> Result<NonceLease, DeclineKind>` |
| Authority reorg head | `nonce_authority.rs:247` | `set_confirmed_reorg(confirmed) -> Vec<ReorgAdvisory>` |
| Lane bind | `degenbot-substrate/src/nonce.rs` | `NonceAuthority::mint_lane(strategy, ledger, LanePolicy) -> NonceLane` |
| Lane stamp | `submission_ledger.rs:404` | `stamp() -> Result<NonceLease, DeclineKind>` |
| Ledger reconcile | `submission_ledger.rs:673` | `reconcile(confirmed, outstanding) -> Vec<Notification>` |
| Head policy | `submission_ledger.rs:527` | `on_notice(&HeadNotice) -> Result<PolicyAction, DeclineKind>` |
| Hub pending ring | `degenbot-eventhub/src/hub.rs` | `open_pending_tx_ring(PendingTxSource, NonZeroUsize) -> Result<(PendingTxPublisher, PendingTxView), HubError>` |
| Hub head subscribe | `degenbot-eventhub/src/hub.rs` | `subscribe_head() -> HeadSubscription` (infallible; `claim_head_source() -> Result<HeadSender, AlreadyClaimed>` is the one claim) |
| Driver boot | `backrun_driver/driver_boot.rs:227` | `backrun_boot(...) -> BackrunBoot` |
| Driver factory | `backrun_driver/driver_boot.rs:264` | `backrun_spawn_factory(...) -> DriverSpawnFactory` |
| Driver loop | `backrun_driver/driver_loop.rs:1114` | `BackrunDriver::start(...) -> DriverHandle` |
| Config strategy section | `degenbot-config/src/schema.rs:362` | `strategy StrategyConfig { settlement, mevblocker_backrun, txpool_backrun }` |
| Engine fake parity | `tests/arbitrage/test_engine_fake_parity.py` | binds `ENGINE_SEAM_MEMBERS` to real engine + stub + fake |

## Discrepancies between the brief and the landed seams (Fistle log)

The proof gate found no step that required a production edit; the mock compiles
and passes against the public API as-is. Four names in the task brief do not
exist in the tree; the runbook documents the landed equivalent rather than
inventing them:

| Brief name | Landed shape | Disposition |
|---|---|---|
| `ReactionKind` / `EachPoll` | Typed pending ring (`Hub::open_pending_tx_ring`) + the per-poll tick `HeadSubscription::changed` | Documented as the typed reaction (§5); no production change needed. |
| `NonceAuthority::lane_for` | `NonceAuthority::mint_lane(strategy, ledger, LanePolicy)` (`degenbot-substrate/src/nonce.rs`) | Documented as the lane's only constructor (§3). |
| `DriverState` | `DriverPose` (`strategy_host.rs:41`) | Documented as `DriverPose` (§1); `DriverState` is retired prose. |
| `persist_observables` (test) | Observability-name pins `tests/trace_default.rs`, `tests/trace_explicit.rs` | Documented as the observability pin pattern (§9). |

If a future family needs a typed `ReactionKind` enum or a `persist_observables`
pin, that is a new shape, not an existing seam; the patch belongs in its own
change with the mock updated to exercise it.
