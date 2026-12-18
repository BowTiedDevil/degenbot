# The role-switching worker fleet

The design reference for `degenbot-workers` and its three hosts inside `degenbot-bot`. The decided rationales live in ADR-042; this page owns the tables those citations point at — the role set (§3.1), the slot FSM and its legal-transition table (§3.3), the budget allocation table (§5), the cordon effects (§6), and the deadlock ledger (§10). Where prose and code disagree, the code in `rust/crates/engine/degenbot-workers/src/` is the authority; the tables here are the reviewed contract it implements.

The problem the fleet solves: a per-era pile of parallelism mechanisms, each deriving its own worker/thread/slot count from the cgroup budget, with nothing bounding their sum. The burst evidence (10–11 runnable threads on an 8-core quota) is that luck running out. The fleet is one bounded host in which every execution resource is a *role* a worker can switch into, sized by one budget authority.

## §1 Vocabulary

| Term | Meaning |
|---|---|
| **role** | A unit of work a slot can be leased for (`WorkerRole`). The scheduling unit. |
| **slot** | A persistent host resource (a thread / booted task) that switches roles. The capacity unit. |
| **seat** | A slot a host has bound to a role for the current grant. |
| **pin** | A steady lease held ACROSS cycles, keyed by the LPT bin id. |
| **lane** | A unit of work that takes all external capability through a passed `LaneCtx`, never ambient state. |
| **host** | The dispatcher instance owning a slot set, its queues, and its budget projection. |
| **budget** | `FleetBudget` — the ONE authority bounding the sum of every consumer's declared peak share. |

## §2 Scope and non-goals

In scope: the role enum and its policy attributes, the slot FSM, per-role queues and the grant loop, the budget derivation, the posture FSM, the census/telemetry surface, and the seat hosting inside `degenbot-bot`.

Not in scope: a new scheduler (no work-stealing re-introduction, no io_uring, no executor replacement — the Tokio CPU/I-O split and the LPT bin semantics are *hosted*, not replaced), interactive share auto-tuning (shares are declared, logged, and overridable; they are never heuristically re-derived), and any Python-visible fleet API (only the sim-closure install and result delivery already exist).

## §3 Roles, slots, and the transition table

### §3.1 The roles

`WorkerRole` (`src/role.rs`) is a sized enum: adding a variant without declaring its `ALL_ROLES` position is a compile error, and the conformance harness indexes roles by position, so a new role or a re-ordering fails loudly.

| Role | v1 hosted? | Cordon class | Pinnable | Strengths | Absorbs |
|---|---|---|---|---|---|
| `Solver` | yes | `Never` | yes | `floor(Q) − headroom` seats, one pin per LPT bin; warm L1/L2 + allocator arenas across cycles | the solve-executor runtime's per-bin pinned jobs |
| `SimDriver` | yes | `SimPool` | no | `fleet.sim_slot_cap` (default 4) pipelined sims | the `SimSlots` cap **and** the per-cycle `arb-sim-*` spawn |
| `Resolve` | yes | `Never` | no | pooled, fills remaining capacity | the rayon partition pool's consumers (scoped std threads) |
| `Merge` | yes | `Never` | yes (exactly one) | one pin, fixed key `MERGE_PIN_KEY` | the detached merge sidecar |
| `PoolStateUpdater` | yes | `Deferrable` | no | `fleet.pool_state_updater_slots` (default 4) | the registration intake station's keyed build units |
| `Registrar` | declared | `Deferrable` | no | — | the registration verify-lifecycle driver |
| `Verifier` | declared | `Deferrable` | no | — | published-edge verification reads |
| `Submitter` | declared | `Never` | no | — | settlement submission delivery (never deferrable) |

Declared-not-hosted roles are gating only: adding one later is an enum entry plus a posture/census row, not a redesign. Each role names its own worker-census `resource` id (`role.census_resource`) and its `kind` label surface.

### §3.2 The slot states

`SlotState` (`src/slot.rs`) — one worker slot, persistent across role switches:

| State | Meaning | Holds in-flight work? |
|---|---|---|
| `Idle` | Parked; no lease; zero CPU | no |
| `Leased { claim }` | Dispatch granted a unit under a validated `PinClaim` (role + pin key, or absent for a pooled role) | yes |
| `Running { claim }` | Executing the unit; the `PinClaim` survives from the lease | yes |
| `Pinned { claim }` | Steady lease held across cycles; `PinnedClaim` is total (role + present key); warm arenas intact | yes |
| `Draining { role }` | Finishing its in-flight unit under cordon/resize; takes nothing new | no |

`Cordoned` is deliberately NOT a slot state: it is a PROCESS-level posture that gates transitions (§6).

### §3.3 The T1–T9 legal-transition table

The FSM is a pure, total function — `transition(from, t, ctx) -> Result<SlotState, RejectedTransition>` — and a move no T-row covers is a loud, typed rejection (`RejectionReason`), never a silent re-wrap.

| Row | From | Transition | To | Guard |
|---|---|---|---|---|
| T1 | `Idle` | `Lease { claim }` | `Leased` | posture admits the role; the `PinClaim` constructor already validated the role/key shape (pinnable roles carry a key, `Merge` carries `MERGE_PIN_KEY`, Solver never carries it) |
| T2 | `Leased` | `Start { unit }` | `Running` | unguarded — intake admitted before a cordon always runs |
| T3 | `Running` (pooled role) | `CompleteToIdle` | `Idle` | — |
| T4 | `Running` (pinnable role) | `CompleteToPinned` | `Pinned` | the validated claim is keyed exactly for pinnable roles; `PinnedClaim` preserves it (exactly one merge pin) |
| T5 | `Pinned` (pooled role) | `CompleteToIdle` | `Idle` | — |
| T6 | `Pinned` | `Start { unit }` | `Running` | same key by construction — the pin IS the key, host-dispatched |
| T7 | `Leased`/`Running`/`Pinned` (deferrable) | `BeginDraining` | `Draining` | the in-flight unit ALWAYS completes |
| T8 | `Draining` | `DrainComplete` | `Idle` | nothing was taken |
| T9 | `Pinned` | `ReleasePin` | `Idle` | epoch boundary only (`ctx.at_epoch_boundary`) |

The named illegal rows, each asserted by exact rejection class in the conformance harness: `Idle → Running` (no lease), mid-unit `Running → Idle` for pinnable roles, re-keying a pin without T9 (`Pinned(Solver, k) → Pinned(Solver, k')`), `Draining → Leased`, and any `CompleteToPinned` for a pooled role. The invariant T7 encodes: a cordon or a resize never cancels work already leased — it only stops new intake.

### §3.4 Pins and arenas

- **Pin key = the LPT bin id.** `Pinned(Solver, k)` is leased only to bin k, across cycles, until an explicit T9 rebalance. A `PinClaim` carries the role with the key (or absence); the merge key is reserved for `Merge` claims, so it never collides with a Solver bin key. Pinning is job→bin task affinity, which survives role switching by construction; tokio exposes no task-to-worker affinity and steals only at yield boundaries, so bin pinning is owned above tokio. A fleet bin unit never yields mid-unit, so it is never migrated; pooled `SimDriver`/`Resolve` units stay freely stealable.
- **Exactly one merge pin** exists; its key is fixed and the host verifies the T4 pipe-drain handoff (the table only sees the key).
- **An arena is never live across a role switch.** `ArenaToken` is minted when a slot FIRST pins, reused as warm identity across every cycle while the pin lives, and released only at T9. `ArenaToken::DETACHED` (0) is the pooled stub and is never minted by the host.
- **A hot key is granted only onto its own seat.** A Solver unit whose key is pinned or in flight is skipped by cold intake; granting it cold would seat one bin on two workers.
- **Pin re-keying is the epoch boundary.** `FleetBudget::pins_require_rekey` is the trigger: a pin-count change (quota re-detection or a config override) rebalances; nothing mid-cycle does.

## §4 The grant loop

One loop (`FleetHost::dispatch`) per host pass, in this precedence order — this is the whole scheduling policy, and it is data the tests assert rather than prose each caller re-derives:

1. **Pinned continuations (T6)** — cycle-critical, keyed to their pin; a pinned bin with a queued unit is granted before anything new is admitted.
2. **sim-before-solve** — queued `SimDriver` units drain before ANY new `Solver` intake when both contend for free slots (a queued sim preempts queue position, never a running walk). Sim grants are capped by the posture's sim-intake cap (§6 effect (b)).
3. **`Solver` intake** — new pin claims, admission-capped by the Solver CPU share: a gated bin parks (the share is the admission limit; the pin count is structural, §5).
4. **`Resolve` chunks** — pooled, fill the remaining capacity.
5. **`PoolStateUpdater`** — the registration intake station drains strictly BEHIND solve/sim/resolve.

`Merge` is pinned at boot and never queued. Queues are bounded and overflow LOUDLY. A cordon onset between two host passes is still honoured: the loop reads the owner's transition feed before granting, and sheds deferrable in-flight units on that pass (T7).

## §5 The budget authority

`FleetBudget` (`src/budget.rs`) is the single sizing authority. Every consumer declares a peak-CPU share; the fleet refuses to boot when the declared shares exceed the quota, because oversubscription at boot is a configuration bug and at runtime is a throttle storm.

**Fractional quota, one floor on both sides.** `Q` is the fleet-local fractional cgroup quota (`crate::quota`). Detection floors it for worker-existence sizing and this authority derives shares against the same `floor(Q)`, so the integer shares sum exactly and the fractional remainder is never a worker. The remainder is spendable only by I/O-dominant consumers (SimDriver slots, ambient I/O), whose measured duty is partial-core by construction; duty that is I/O-dominant by design is *declared* (slot caps, `runtime.io_workers`), never recovered by a ceil.

**The SUM invariant:** `H + A + R + M + S = floor(Q)`.

| Consumer | Symbol | Rule | Terminal override |
|---|---|---|---|
| Reserve (Python bridge, pump, OTel, async GC) | `H` | fixed `1` | `fleet.reserve_cpus` |
| Ambient I/O runtime | `A` | `max(1, floor((Q − H) / 4))` | `runtime.io_workers` |
| Resolve | `R` | fixed `1` (12.4 ms/cycle measured) | — |
| Merge | `M` | exactly one sidecar | — |
| Solver pins | `S` | `floor(Q) − H − A − R − M`, and `>= 2` or the boot fails | `fleet.solver_cpus` |
| SimDriver slots | — | default `4` (today's `SimSlots` cap); duty-counted, remainder-funded | `fleet.sim_slot_cap` |
| PoolStateUpdater slots | — | default `4`; duty-counted, remainder-funded | `fleet.pool_state_updater_slots` |
| Solve headroom | `H_s` | the floor-allocation constant in the seat formula `floor(Q) − H_s` | `solve.solve_headroom` |

**Overrides are terminal:** a configured value wins, is logged, and participates in the same sum check.

**The worked 8-core rows — and the one recorded discrepancy.** At `Q = 8, H = 1` the *rule column* above gives `A = max(1, floor(7/4)) = 1` and therefore `S = 4`: the implementation follows the rule literally. The original table's `A = 2, S = 3` split is reachable by an operator with `DEGENBOT_IO_WORKERS=2` (the terminal override the table and the code both honour), and the SUM invariant holds under either assignment. The rule is the authority; a fix to the table, if ever wanted, is its own card.

**Pins are structural, not a share multiple.** Solver seats = one per LPT bin = `floor(Q) − DEFAULT_SOLVE_HEADROOM`; at the deployed `Q = 8` that is 6 seats, exactly the bin count every dispatch arm binds at. Walk admission stays the share `S`.

**Cross-authority contract, floor on both sides:** `degenbot_core::cpu_budget` floors the fractional quota for worker-existence sizing (a 4.5-core quota buys 4 workers, never a fractional 5th), min'd with affinity; this authority derives the same `floor(Q) − headroom` seat count. Property-tested consequence: solve bins never exceed fleet seats at any affinity, and the two agree exactly once affinity reaches `ceil(Q)`.

**Typed refusals:** oversubscription (`BudgetError::Oversubscribed`, naming declared vs floor), a Solver share below the minimum, and a quota below the 2-core host floor (`BudgetError::BelowHostFloor`).

## §6 The posture FSM

`FleetPosture` is `Nominal ⇄ Cordoned`, driven by the single consumer of `degenbot.cgroup.throttled` (`cpu_budget::cgroup_throttle_delta`). Entering and exiting are LOUD: a structured log line plus posture counters, never a silent degrade.

| Trigger | Rule | Schema key | Default |
|---|---|---|---|
| Enter (a) | `>= N` throttle events inside the burst window | `fleet.cordon_enter_events`, `fleet.cordon_enter_window_ms` | 2 events / 1 s |
| Enter (b) | throttled-time duty above the threshold over the duty window | `fleet.cordon_duty_percent`, `fleet.cordon_duty_window_ms` | >2% / 5 s |
| Exit | continuous clean time after the last dirty sample (hysteresis) | `fleet.cordon_exit_clean_ms` | 10 s |
| Sim intake floor | override, else half the slot cap, floored at 1, never above the cap | `fleet.cordon_sim_intake_floor` | half the cap |
| Lane death | enters from ANY state, no sample hysteresis, STICKY | — | — |

The thresholds are typed keys, runtime-adjustable through the operator channel (op `set_fleet_posture`, `degenbot fleet posture set`) and calibrated from captured soak data. **Share arithmetic is outside this authority** — posture may never move a share.

**Cordon effects** (what the cordoned posture actually does):

- **(a)** no new leases for `Deferrable` roles — a `CordonClass::Deferrable` lease claim is rejected with `RejectionReason::PostureBlocksIntake` on the T1 edge;
- **(b)** `SimDriver` (class `SimPool`) intake is FLOORED, not held — in-flight sims are never cancelled, and new sim intake continues up to the reduced cap;
- **(c)** declared background roles (`PoolStateUpdater`, `Registrar`, `Verifier`) are held at admission — held units wait in the unbounded backlog, never dropped.

**Cordon non-effects:** a running unit always completes (T7/T8), pins are never shed, the merge pin and ambient I/O are never cordoned, and `Submitter` is never deferrable. `Solver` and `Resolve` (`CordonClass::Never`) lease freely: solver admission is posture-INVARIANT — a cordon must never refuse a Solver bin.

**Lane death is a sticky hold, not a throttle sample.** It enters the cordon immediately with its own exit discipline: the clean window NEVER lifts it (the lane is still dead), in-flight paths get terminal receipts at the detection site, and the process stays alive under the cordon effects above. Idempotent while held; the counter still counts every cause. The intake latch carries the typed cause so no later admit can respect held work.

## §7 Lanes, gauges, and the census

A **lane** (`src/lane.rs`) is a unit of work that takes ALL external capability through a passed `LaneCtx` — never ambient state — and runs with NO ambient tokio runtime (the `Handle::try_current() == Err` wedge test pins this structurally). Escalation is an injected, typed, BOUNDED port (`EscalationPort`): the cold-miss budget is the capacity ceiling and is visible at the port's gauge surface; escalated work drives on the port's own capability lane so **CPU cannot starve I/O**, and it propagates the caller's span context. A port NEVER hangs a lane unit waiting out-of-band capacity — beyond the budget the typed `ColdMissBudgetExceeded` returns synchronously. The pooled-seat stub refuses escalation with `PortClosed` rather than silently dropping it.

Fleet slots self-register with the worker census at boot: the census boot walk iterates the active `WorkerRole` set and hands each role's `resource` id, `kind`, thread name, and the plan's `sizing` text. The registration API is label-driven, not enum-driven, so a fleet role needs no change in `degenbot-core`. One card per execution resource — a spread of near-duplicate `resource` ids is how the cardinality budget fails.

## §8 The FFI boundary

Simulation never round-trips Python. A unit's body is a `'static + Send` Rust closure, and no worker crate depends on pyo3 (asserted by a dependency test, not by review). The FFI is crossed only for runtime/startup concerns — installing the sim closure, delivering config/budget echoes, and delivering standalone results to consumers — and those crossings happen at install time in `degenbot-python`, never inside a seat's work. Consequence by construction: no worker ever holds a GIL across role work.

## §9 Boot: the plan tiers

`FleetPlan` (`src/plan.rs`) is the tiered boot authority — one pure function of the budget, versioned by `PLAN_ID` (`fleetplan/1`) and reported once in the boot summary:

| Tier | Condition | Behaviour |
|---|---|---|
| `pinned` | the pinned-role derivation succeeds (`floor(Q) >= H + A + R + M + 2`) | today's topology, byte-stable |
| `serial` | the pinned derivation refuses but the host has the 2-core floor | the serial arm is pending; until it lands the boot REFUSES with the tier's own typed refusal, never a silent narrow |
| `refused` | below 2 cores (`HOST_FLOOR_CORES`) | `BudgetError::BelowHostFloor` |

`runtime.fleet_profile` (`pinned` | `serial`, env `DEGENBOT_FLEET_PROFILE`) forces a binding on any host with 2+ cores; a forced pinned binding below the floor is MARKED `oversubscribed` — latency contract void, correctness contract intact, loud. The plan picks the BINDING and the per-binding projection; the slot geometry stays ONE derivation under each binding, and the plan is boot-frozen (no resize re-derivation).

## §10 The deadlock ledger and the never-drop invariant

Carried over verbatim from the binning work, because each item was paid for by an incident:

1. **No scoped-join under a held `parking_lot` guard.** A scoped join inside a guard's critical section deadlocks the pool it is supposed to fill; the fleet's grant loop mutates queue state only, on disjoint field borrows.
2. **The merge pipe is never stranded.** A unit whose results feed a pipe is never abandoned silently; abandoning one mid-flight trips the loud-abort tripwire (log at error + `std::process::abort`), mirroring the executor discipline. A dead host that abandons a unit with in-flight result sends is the same abort.
3. **Loud abort on executor death** is the default tripwire, not a policy a caller may opt out of.

**Never-drop at admission:** no admission path drops or refuses a unit. A full queue and a cordon hold BOTH convert to a wait (spill into the unbounded host backlog, drain FIFO); the only failure shape is a closed host channel, and that is a loud abort. What differs per role is the cordon effect at admission (§6) and the seat model (§11).

## §11 Hosting: three hosts, one pump

Inside `degenbot-bot` (`arb_engine/seat_host/`), ONE host-message pump serves all three fleet hosts: the pooled pair (sim, registration) and the solve host. What differs is the seat model — the pooled `WorkQueue` pair, the solve host's per-seat keyed mailboxes — while the admission contract is the §10 ledger:

| Host | Role | Cordon effect at admission | Seat model |
|---|---|---|---|
| registration | `PoolStateUpdater` | a cordon HOLDS new intake; held units wait in the backlog, never dropped | pooled work queue |
| sim | `SimDriver` | a cordon still ADMITS sim leases, floored (§6 (b)) | seat pool = the budget's sim slot cap |
| solve | `Solver` | posture-invariant: a cordon must never refuse a Solver bin | per-seat keyed mailboxes |

The boot is construction-stamped: `ArbitrageEngine::with_core_cfg` derives its `FleetBoot` from the caller's config and stamps it with the engine id and a deterministic `cfg_hash` (FNV-1a with the quota folded in bit-exactly). The first construction wins the materialization, every later construction RIDES, and a divergent-cfg ride is counted and warned in production and ILLEGAL in tests. A missing stamp means a caller skipped the construction contract: loud abort, never a silent fallback boot.

The engine-agnostic crate carries a conformance harness (`NoopStubFleetHost`) that is test-declared only: it walks every role through every legal transition, asserts the budget-sum invariant across a scripted quota resize, asserts pin/arena stability across cycles, and fires the stranded-pipe tripwire. It is never runtime-selectable.

## §12 Telemetry surface

| Surface | Source |
|---|---|
| `degenbot_fleet_role_busy_total`, `degenbot_fleet_role_workers{state}` | the per-role occupancy samples the host re-exports after every transition batch (`gauges`), rendered by the bot's `instruments.rs` |
| posture transitions and counters | the posture FSM (enter/exit log line + counters, per-cause) |
| `degenbot_worker_census{resource=…}` | the boot census walk (§7) |
| `degenbot_fleet_profile` | the resolved plan tier, recorded ONCE at boot; a serial-tier resolution alerts in production |
| `arb.solve.bin` span (bin index, makespan histogram) | the solve host, per bin |

The dashboard never grows a second fleet source: occupancy comes from the gauge samples, not from a parallel read of slot state.

## §13 Census binding vocabulary

The worker census records how each row's work binds to host threads, in a CLOSED vocabulary (the `binding` field of a census entry):

| Binding | Meaning |
|---|---|
| `pinned` | dedicated thread(s) owned by the row — the fleet's pinned-binding seats, single-purpose infra threads |
| `shared` | threads shared across concerns — the ambient I/O runtime, runtime pools |
| `logical` | a lane/capacity with no thread of its own — hoisted capacities, registry probes; fleet roles become logical lanes under the serial binding |

The `pinned` count is the dedicated-seat count: a row whose value is `pinned` claims its own OS thread, so it is spendable only by a budget share and never by the fractional remainder.

## Owner

- **Maintainer:** the `degenbot-workers` owner; the hosting side (`arb_engine/seat_host`, `fleet_*_executor`, `fleet_boot`) belongs to the `degenbot-bot` owner, which is the only crate that may plug roles in.
- **Truth of the decisions:** ADR-042 (one role-switching worker fleet — role set, budget authority, posture, deadlock ledger) and its 2026-09-19 §3 amendment (one floor on both sizing sides).
- **Truth of the numbers:** the tables are the reviewed contract; `FleetBudget::derive` / `FleetPlan` / `PosturePolicy::from_config` are the implementation and win every disagreement.
- **Provenance of the claims:** every claim above was verified against the cited modules and tests when this page was written; re-verify against those, not against this prose.
