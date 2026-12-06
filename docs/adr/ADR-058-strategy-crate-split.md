# ADR-058: The strategy crate split — submission is mechanism, `degenbot-strategy` owns the plane

**Status: accepted** (2026-09-21). Records the landed extraction (commits
442527b36, 5daa9d670, 8888d85fc, c8c56aab0) and the vocabulary ruling that
preceded it (b3a3d91f5). Basis: ADR-055 (pending-transaction strategy seams),
ADR-054 (frame evidence seams), ADR-057 (the strategy host), ADR-019
(strategy-vs-engine), and the executed design. The crate sources remain the
last word on what the code does today.

## Context

Before the split, `degenbot-submission` held two different things at once: the
submission channel (signer, dispatcher, monitor, ledger, submit) and the
backrun strategy that used it — the reaction pipeline, the frame feed, the
anchored DFS, gap quarantine, and the pending-tx driver all lived beside the
signer. The backrun arm's decision layer and loop also straddled
`degenbot-bot`. Nothing owned "concrete strategies" as a concept, so the
umbrella crate was the only place a pure-Rust consumer could find one.

"Strategy" was also overloaded: `ExecutionStrategy` named the four-part
executor-contract seam, and `PendingTxStrategy` named the source-side reaction
contract, so the word could mean any of three different things.

## Decision

### D1 — Submission is mechanism only

`degenbot-submission` owns the channel and nothing strategy-shaped. Its
surface is the signer, fee pricing, transaction params, the bundle target, the
dispatcher, the monitor, the submission ledger, and `submit`; it names no
strategy. A caller hands it a candidate and a `SubmissionTarget` and reads a
`SubmitOutcome`.

### D2 — `degenbot-strategy` owns the plane and the concrete compositions

The strategy-plane crate (442527b36) is the home for concrete strategy
compositions and the vocabulary they compose over. It is pyo3-free. The
backrun arm then moved in (5daa9d670): `backrun.rs` and `backrun_engine.rs`
from `degenbot-bot`; `backrun_strategy.rs`, `backrun_driver.rs` plus its
subtree, `anchored_dfs.rs`, `frame_pipeline.rs`, `pending_tx.rs`,
`market_context.rs`, `gap_probe.rs`, `gap_quarantine.rs`, and
`gap_quarantine_journal.rs` from `degenbot-submission`.

The dependency direction is `strategy → capability crates`. Capability
implementations stay in their own crates and are re-exported here, never
moved. No capability crate depends on `degenbot-strategy`; only the umbrella
`degenbot` crate, `degenbot-python`, and (by the same allowance) any operator
binary may.

### D3 — Vocabulary rulings (b3a3d91f5)

The bare word "strategy" was reserved for the top-level composition only:

- `ExecutionStrategy` → `ExecutionAdapter` (module `strategy.rs` →
  `adapter.rs`). The Python lift needed no class rename of its own: its
  pyclass (`PyPayloadComposer`, Python-visible `PayloadComposer`) was never
  named after the seam, and the trait appeared in the lift only in doc
  comments (renamed with the trait). The four-part Encode / Probe / Assess /
  Fee seam (ADR-025 D2) is an executor-contract adapter, not a strategy.
- `PendingTxStrategy` → `PendingTxReaction`. The pending-transaction pipeline
  is the source-side contract behind backrun-type strategies, not a strategy.
- **Strategy** names a top-level kind of profit opportunity, composed as
  values over six capability slots: source, infrastructure, calculation,
  encoder, simulator, submission.

### D4 — Per-ecosystem types, composition over sub-traits

The backrun arm split into two distinct types (8888d85fc): `MevblockerBackrun`
and `TxpoolBackrun`. Both parameterize the same reaction machinery (frame feed,
anchored discovery, decide gate, simulation, dispatch) by composition; they
differ only in the value of their `SubmissionSlot`:

- `Mevblocker { bundle_url, private_url }` — an `eth_sendBundle` auction on the
  MEVBlocker searcher WebSocket, with the raw-broadcast fan-out leading with
  the private endpoint before the read-provider fallback.
- `PublicFanOut { relays }` — public-mempool relay fan-out with the read
  provider as fallback.

There is no `Backrun` sub-trait. Distinct ecosystems get distinct types;
shared reaction capabilities are mixed in by composition. Both compositions
are independently activatable and can run in one `StrategyHost` process.

### D5 — The plane contract is extracted by subtraction

`strategy_plane.rs` (c8c56aab0) holds the surface the three concrete strategies
demonstrably share and nothing else: `StrategyName` (the facet name, the host
registration id, and the one `select()` path) and `trait Strategy { const NAME }`.
A capability slot with one consumer stays out of the plane. The hosted boot
registers via `StrategyName::ALL` in plane order, and the config resolves the
settlement broadcast endpoints through the same plane surface instead of a
second config copy.

Settlement keeps a **special-case ledger** in `settlement.rs`, cited as the
open-work map rather than normalizing the cases away. Two entries have since
left it: channel registration went to the common pre-share phase (below), and
boot-time registration went activation-first — the readiness gate resolves the
settlement arm's activation and relay posture BEFORE the boot registers the
facet table, so a facet is `Configured` iff its `strategy.<facet>.active` key is
on, settlement included, and an inactive settlement arm is never reported
configured or active. The process-global submission lane has since left it too:
each engine boot files the settlement `NonceLane` under its own lane namespace,
so the lane is reached through that filing rather than through process-wide
reachability. What remains:

- **Pump-driven driver loop.** The engine pump owns the settlement block clock,
so the arm's hosted driver loop is that pump session's lifetime
(`degenbot-bot/src/arb_engine/settlement_driver.rs`): the boot attaches the
factory over the session driver it mints and `start_driving` boots it like any
other driver. The loop adds no second pump and no second head source, and the
arm's start/stop/halt are the host FSM's (ADR-057 D2); parameterizing the pump's
stage payloads per family stays ADR-018's on-demand work.
- **Common pre-share channel registration — superseded (2026-11-20).** This
  entry described `EngineChannelHandles::registration()` declaring the engine's
  named channels as a `ChannelRegistration`, which `StrategyHost::mint`
  validated before handing the exclusive `&mut Hub` to every strategy's
  registration. The hub has no named channels, so there is no pre-share window
  and no declaration to validate: `mint` pairs a fresh hub with a
  caller-supplied attachment, and the engine's session-event ends are minted by
  the engine
  ([ADR-104](ADR-104-typed-eventhub-intake-and-engine-session-stream.md) D3).
  Settlement remains not-a-registrar for the simpler reason that no strategy
  registers channels at all.
- **Head-source ownership.** The session hub's one head source is claimed once
  at boot and the claimed publisher is routed to exactly one owner: the
  host-side watch/poller when the boot declares one, otherwise the engine block
  pump's accepted-header edge. The hosted head edge, the drivers, and the
  per-head reconciliation consume that one clock, guarded on hosted activity
  ([ADR-104](ADR-104-typed-eventhub-intake-and-engine-session-stream.md) D2).

### D6 — Seam learnings from the exercise

What actually moved differed from the plan:

- **Tests and fixtures moved with their modules.** `trace_*` tests and
  `backrun_lane_e2e` (from `degenbot-bot`) joined `anchored_dfs`,
  `frame_pipeline`, `admit_probe`, the v3/v4 window suites, `frame_liveness`,
  and `quarantine_journal_roundtrip` under the new crate.
  `hosted_driver_ambient_runtime` and `mock_third_family` **stayed** in
  `degenbot-submission`, because they exercise `strategy_host` plus the
  submission surface only. Two out-of-tree seams were blindly repointed to the
  moved paths: the `degenbot-config` env-read allowlist test and the
  `frame_oracle` capture fixture path.
- **A recorded conflict, resolved by carve-out.** Gating settlement
  registration on `strategy.settlement.active` would have broken the pinned
  default-boot enable behavior (the runner resolves its live relay posture
  after the engine exists, and a dry-run boot must still enable the arm). The
  unconditional-`Configured` carve-out was kept and documented in
  `settlement.rs` rather than silently changed.
- **The config hard cut.** `strategy.backrun` was replaced by
  `strategy.mevblocker_backrun` and `strategy.txpool_backrun` typed facets at the
  single declaration site, with env spellings
  `DEGENBOT_STRATEGY_MEVBLOCKER_BACKRUN_*` / `DEGENBOT_STRATEGY_PEER_BACKRUN_*`
  and `StrategyName` becoming `Settlement | MevblockerBackrun | TxpoolBackrun`.
  There are no aliases and no legacy parsing; readiness legality is per facet
  (MEVBlocker bid mode requires `key_file` and `mevblocker_url`). The retired
  single-arm `strategy.name` selector stays undeclared: an exported
  `DEGENBOT_STRATEGY_NAME` is refused at the config boundary by
  `RETIRED_ENV_NAMES`, pinned by
  `retired_env_names_are_refused_at_the_config_boundary`, and the TOML spelling
  is an undeclared key.

## Consequences

- A pure-Rust consumer depends on `degenbot-strategy` for concrete strategies;
  `degenbot-submission` no longer names one.
- Adding a strategy family is one composition type, one config facet, and one
  registration. The plane contract grows only when a shared slot gains a second
  consumer.
- The retired names (`ExecutionStrategy`, `PendingTxStrategy`) and the old
  crate homes survive only in ADR bodies and the historical record.

## Related

- **ADR-055** — the pending-transaction seams the reaction contract serves.
- **ADR-057** — the strategy host that runs the compositions.
- **ADR-054** — the frame evidence seams the reaction stages consume.
- **ADR-019** — strategy vs engine; the six-slot composition is the strategy
  side of that split.
- **ADR-025** — the execution seam the adapter renamed from; the adapter is one
  of the six slots.
- **ADR-026** — settlement / backrun terminology.
- `GLOSSARY.md`, `docs/architecture/adding-a-strategy.md` (the seam-map page was
  removed in the stale-docs cleanup `9e8db621e`).
