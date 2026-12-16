# ADR-119: Moving-pin pool synchronization — fresh per-batch pins, per-pool cursors, one coordinator

**Status: accepted (implemented; boundary 14 live Base V4 rollout reached 3,489,683 ready per-pool cursors at synced-through block 70,547,091; amended 2026-12-15: one-coordinator / two-policy / durable-scan-frontier contract implemented, with the legacy forward pool engine and exchange-marker liquidity authority retired; amended 2026-12-16: v24 exchange-sync consolidation implemented — configuration-only `exchanges`, durable `exchange_discovery_state`, derived `exchange_sync_status`, probe-backed `pool status`/`database status --json`, restore/recovery contract and launcher guard, and the `pending`/`incomplete`/`missing_cursor` vocabulary; amended 2026-12-16: legacy sync adoption contract recorded for schema v25 — legacy baseline/provenance/staging/resolution semantics, adopt-legacy door and refusal table, D5 transaction-connection fold and D6 commit-time discovery naming amendments (design; implementation pending)).** Pool
bootstrap and catch-up against a pruned node use fresh explicit pins per
snapshot batch and authoritative per-pool sync cursors, sequenced by one
coordinator. A fixed exchange-wide pin is retired as the bootstrap mechanism:
it ages past the node's pruning window, and one exchange stamp cannot
truthfully describe pools snapshotted and caught up at different heights.

## Context

Bootstrapping an exchange historically pinned one block for the whole exchange
and read every pool's state at that pin. On a pruned node, historical state
survives only inside a bounded window behind the head, so a pin taken days
before a long bootstrap finishes is unreadable partway through: the run dies
on missing state, and restarting it means rescanning pools that already
committed. The pin also conflates two different facts — where a pool's state
was *read* and through which block its events have been *accounted for* —
into one exchange-wide stamp.

Two obvious repairs are rejected, and this record says why (see D10):
reading each snapshot subcall against the `latest` tag, and crawling
liquidity history independently per pool. The chosen shape is the serialized
loop from epic `ITMPEG`: catch every already-snapshotted pool up to a fresh
canonical head through one shared event scan, snapshot the next bounded batch
of pending pools at a fresh pin, commit the batch atomically, and repeat.

This record complements [ADR-105](ADR-105-block-anchored-event-sourced-chain-state.md)
(block-anchored chain state) and [ADR-111](ADR-111-mode-scoped-updater-durability.md)
(updater durability); it decides the *pool sync* contract those records do
not: who may move a pool between sync states, what a cursor proves, and when
a pool's events may be applied, discarded, or must force a resnapshot. The
implementation cards under `ITMPEG` (cursor storage, the coordinator, the V4
slice, shared catch-up and discovery, CLI semantics, legacy migration, and
live validation) build against this contract; no code is described here as
already built.

## Decision

### D1 — The coordinator is the only owner of sync-state transitions

One canonical-head pool sync coordinator owns every pool's sync state and
every transition between states. Family adapters supply reads and event
decodes; they never transition a pool, advance a cursor, discard an event
for a pending pool, or mark a pool ready. The states are:

| State | Meaning |
|---|---|
| `Pending` | Identity known; no snapshot committed (initial state; spelled `pending` in the database, Rust, CLI, and Python). |
| `Snapshotting` | A bounded batch containing this pool is being read at one fresh pin; nothing from the batch is visible until the atomic commit. |
| `CatchingUp` | Snapshot committed; event coverage is being advanced toward the current target. |
| `Ready` | Snapshot committed and coverage reaches the coordinator's current target. |
| `ResnapshotRequired` | Committed evidence is no longer usable (non-canonical hashes or an unavailable event range); the pool needs a fresh snapshot before it can be `Ready` again. |

Only the coordinator moves a pool between these states. A transition that
would need a second authority — an adapter deciding on its own that a pool
is caught up, ready, or safely discardable — is a contract violation, not a
shortcut.

### D2 — Fresh explicit pins, per batch; never `latest`

Each snapshot batch selects one fresh canonical head `(block_number,
block_hash)` at batch start, and every read in the batch is pinned to that
block number with the hash verified as canonical evidence before commit.
A pin's lifetime is one batch, not the exchange's bootstrap: batch size
and cadence stay inside a bounded pin-age budget so the pinned state is
still inside the node's pruning window when read. Mixed snapshot
heights across pools are the normal, legitimate result — pools committed in
different batches carry different snapshot pins, and that is evidence, not
corruption.

V2 states the commit rule vacuously, and this record says so rather than
implying more than the code does: V2 stores no per-pool state columns
(`uniswap_v2_pools` and its siblings carry fee/stable configuration only), so
a V2 snapshot commits ONLY its cursor — there is no family row that could
disagree with it — and V2 has no marker to fence, because the fence's
precondition is a marker.

### D3 — Two coordinates per pool, kept separate

Each managed pool carries two distinct coordinates, both `(block_number,
block_hash)`:

- **Snapshot coordinate** — where the pool's committed state was read. It
  changes only on a snapshot (or resnapshot) commit.
- **Synced-through coordinate** — coverage evidence: every event at or
  before this position has been applied, or known absent after a scan that
  covers the pool. It advances through catch-up, including ranges with no
  events for this pool.

Neither coordinate is the pool's last-event position. A pool with no events
between its snapshot and the target still advances synced-through to the
target; its last-liquidity-event position does not move. Family tables'
last-event fields are not overloaded to store these coordinates: the sync
store is a managed-pool record keyed by pool identity, and the two
coordinates above are persisted there (card `6WGKHX`).

Positions compare as `(block_number, log_index)` pairs. A snapshot committed
at block `H` covers all events in blocks `<= H` — the state read at `H`
already includes them — so its coverage position is end-of-block `H`.

The synced-through coordinate is not self-certifying. It is paired with the
bounded receipt window of D4, which is what separates "this position was
already applied" from "this position was never seen". Coverage without
receipts would be an unfalsifiable claim, and receipts without a horizon
would grow one row per applied event, forever (D11).

### D4 — Strict post-cursor application over a bounded receipt window

An event is applied to a pool only when its `(block_number, log_index)`
position strictly postdates the pool's synced-through position, and catch-up
delivers events in canonical `(block_number, log_index)` order. The one
exception is a creating event for a subject that has no cursor yet (D6): by
construction it has no synced-through position to postdate, so it is sequenced
as a creation delivery instead. An event that
arrives after coverage has advanced past its position is never silently
applied late — applying it would double-count its transition.

**Idempotency evidence is a bounded receipt window, not a journal.** For each
subject, catch-up records an `EventPosition` receipt — `(block_number,
log_index)`, with no block hash — for every position it applies, and advances
coverage in the same transaction (D5). The window is bounded by a named
retention horizon measured in blocks behind the advancing synced-through
coordinate (`4096` by default, a named `RECEIPT_RETENTION_BLOCKS` constant,
so a position is inside the window exactly when its block number is at least
`synced_through.block_number - 4096`, saturating): advancing coverage prunes
receipts older than the horizon, and a snapshot commit deletes every receipt
for the subjects it commits, at every height (D7). Pruning happens on every
advance, so a `CatchingUp`/`Ready` pool's receipt count stays bounded by the
horizon even if it is never snapshotted again, and the store holds evidence
for the live catch-up window only — it never accumulates the events
themselves.

What a delivery means depends on where its position sits relative to the two
coordinates:

- **At or before the snapshot coordinate.** The committed snapshot state
  already includes the event, so it is a duplicate by construction: a commit
  clears the subject's receipts outright for exactly this reason, and
  classification never consults a receipt on this side of the pin. Skipped.
- **After the snapshot coordinate and at or before synced-through.** Coverage
  here was earned either by applying the event (which left a receipt) or by a
  scan that proved its absence. With no receipt, the two cases are
  indistinguishable by coordinates alone, so the window decides:

| Evidence | Classification | Effect |
|---|---|---|
| Receipt present | duplicate | skip; no state change |
| No receipt, position inside the retention horizon | late arrival | pool moves to `ResnapshotRequired` (D7); no family effect |
| No receipt, position older than the horizon | unverifiable | duplicate skip, with its own distinct trace entry |

A receipt is therefore evidence about the catch-up range, not about the whole
of coverage: the snapshot is the authority below the pin, the receipt window
is the authority above it.

The third row is a deliberate narrowing of the late-arrival signal, and its
consequence is stated rather than discovered: **a late event older than the
retention horizon can no longer force a resnapshot.** The design leans on
continuous coverage to make that case unreachable in practice — a pool is
caught up on every pass, so a position falls behind the horizon only after
coverage has passed it by many horizon-widths of blocks, which requires
repeated successful passes over that range rather than one missed delivery.
Widening or removing the horizon is a decision for this ADR, not a tuning
knob: a longer window buys late-arrival detection, while an unbounded one
retains a row per applied event forever — the durable per-event record D11
defers, minus the events themselves.

**Pending-discard pin guards have a bounded life.** When a non-creating event
for a pending pool is discarded (D6), the coordinator records a guard for that
subject: the next snapshot pin for it must not fall below the highest
discarded block (nor below the catch-up head that has just been reached). The
guard is sequencing state, not retained event data. It survives only while the
same canonical sequence still requires that lower bound: it is dropped when
the subject's snapshot commits — the committed snapshot includes the discarded
events — and it is cleared when a rewind abandons the branch whole (D7). A
guard recorded by a later discard is a new guard for the next pin. Without the
clearing rules, a stale guard would keep refusing a valid lower canonical pin
for the rest of the process.

### D5 — One serialized loop: shared catch-up, then snapshot, then repeat

The coordinator runs a single serialized sequence per exchange:

1. Select a fresh canonical head.
2. Catch every snapshotted pool (`CatchingUp`/`Ready`) up to that head
   through one shared event scan in canonical order, applying events per D4
   and advancing synced-through per pool — including pools the scan touched
   not at all.
3. Select the next bounded batch of `Pending` pools and snapshot it at a
   fresh pin (D2); commit each pool's state and cursor atomically.
4. Repeat.

Serialization is the correctness mechanism, not an implementation accident:
because step 2 completes before step 3 selects its pin, an event discarded
for a pending pool in step 2 is guaranteed to predate that pool's eventual
snapshot pin, whose state therefore already includes the event's effect.
The discard also raises that subject's pending-discard pin guard (D4), so the
pin selected in step 3 is bounded below by both the catch-up head and every
discard the same canonical sequence still requires.
The pending-event discard race — an event thrown away for a pool whose older
snapshot then becomes necessary — cannot occur in this order, and no
concurrent arrangement may reintroduce it without revisiting this ADR.

Both halves of the loop are single transactions, and the abort guarantee
covers the whole chunk rather than only the family writes: for a snapshot,
the family rows and the cursor certifying them commit together; for catch-up,
the event's family effect, its receipt, and the coverage advance commit
together. The canonical head hash is verified **before** that commit (D7), so
a hash mismatch, a refused family write, or a pruning error rolls back family
effects, receipts and coverage alike — never family rows kept beside a cursor
that denies them, nor an applied event kept without its receipt. A failure to
verify the newly selected head is narrower still: the chunk aborts with
nothing written and **nothing invalidated** — no marking, no receipt deletion,
no cursor movement — because the head's own freshness says nothing about any
pool's stored coordinates (D7).

**The fold's base map is read outside the commit — fenced, not
transactional.** A snapshot batch's reads are RPC and cannot run inside a
write transaction; the catch-up fold has the same shape. Each pool's tick map
is read at its own committed cursor before the coordinator's transaction
opens, and the fold applies onto that base inside the transaction, so the
read is outside the commit and the write alone is atomic. What makes that
safe is a **family-marker fence**: the scan records the family marker — the
last liquidity-update block and log index — that each base was read with, and
the apply re-reads that marker through the transaction connection immediately
before writing. Divergence aborts the whole chunk — nothing written, coverage
unadvanced, the position redelivered to a later scan — so a concurrent family
write is refused rather than overwritten, and coverage is never advanced over
a fold whose base is stale. The fence's limit is exactly its marker: a family
write that does not stamp the marker runs outside the fence and can still race
the fold. Every coordinator-owned family write stamps it; a writer that does
not is outside this contract.

### D6 — Pending pools need no historical events

A registered `Pending` pool is excluded from liquidity-event application.
A non-creating event naming it during a catch-up scan is discarded and not
retained for later application: its future snapshot is taken at a fresh pin
at or after that event — bounded below by the pending-discard pin guard (D4) —
and the snapshot state includes its history by construction. A pool that
already has a snapshot then enters ordinary event application only for events
postdating that snapshot (D4).

**The creation carve-out.** An `Initialize`-style event that *creates* its
subject is different: if the event discovers a subject the coordinator has not
registered — no cursor row yet, and its own application is what writes the
family row — it **is** applied. The registration door validates that the family
row already exists before it will write a cursor, so the creating event's
family effect, the new `Pending` cursor, and the event's receipt commit in
**one transaction** (D2), sequenced at most once per position within the scan.
Only a discovery the coordinator actually applied registers this way; a
discarded or skipped discovery event creates nothing and waits for a delivery
that is applied. The created pool is `Pending`, not ready: it is still
snapshotted by a later batch, and discovery immediately makes the exchange
incomplete again (D8).

**The carve-out's assumption: a creating event names its own row.** The
coordinator keys the `Pending` cursor and the event's receipt by the
event's subject, so a creating event must be able to NAME the family row its
own application writes — before that row exists. This is an assumption the
carve-out rests on, not an implementation detail settled at apply time: the
sequenced subject *is* the identity the write must produce, and a creating
event that cannot state it has no cursor to key. The store's find-or-create
door satisfies it directly: it returns the managed-pool id (with whether it
created the row) BEFORE the detail write, so the event names its row instead
of probing `MAX(id) + 1` and verifying the allocation afterwards. The door's
placement fixes that naming at SCAN time, outside the chunk's transaction, so
a rolled-back creation leaves a named base row with no detail and no cursor;
the retry writes the detail onto that id, and a discovered-but-unsnapped pool —
named, undetailed, uncursored — is exactly the `Pending` initial state this
section describes (D1).

### D7 — Canonical-hash verification and reorg handling

Both coordinates carry the block hash observed when they were set; a hash is
evidence to be checked, never an assertion to be trusted.

- **Above the new head is orphaned without a hash read.** At the start of a
  catch-up pass, a snapshot or synced-through coordinate whose block number is
  above the newly selected canonical head names a block the canonical branch
  no longer reaches — a rewind of the branch that wrote it. The pool is
  classified orphaned and marked `ResnapshotRequired` *before* any
  `canonical_hash_at` query for that block: the adapter cannot answer for a
  block that is gone, and asking it would turn a lowered canonical height into
  an abort on an unknown-block error instead of a recovery. The above-head
  scan also abandons the branch's pending-discard pin guards (D4).
- A snapshot batch whose pin hash is no longer canonical at its block number
  before commit aborts whole: no partial rows, no partially advanced cursors.
- **An unverified new head aborts the chunk without invalidating evidence.**
  The catch-up head's hash is verified before the chunk commits (D5). If that
  verification errors or reports a mismatch, nothing is marked, written or
  deleted — no pool is sent to `ResnapshotRequired`, no receipt is cleared,
  no cursor moves — and the step reports the head as unverified. A head-only
  mismatch says nothing about any pool's stored coordinates; marking the fleet
  would destroy live duplicate windows for a transient read failure. The next
  pass's stored-coordinate scan is what marks pools whose *own* snapshot or
  synced-through hash is actually noncanonical.
- A pool whose snapshot or synced-through hash is not an ancestor of the
  current canonical head has been orphaned by a reorg. It moves to
  `ResnapshotRequired`; its orphaned-branch coverage is never carried
  forward, and no event from the orphaned branch is applied as canonical.
  Resnapshotting it at a fresh pin restores it through the same serialized
  loop. Pools whose hashes remain canonical ancestors are untouched.

**Receipts are invalidated with the state they certify.** Every snapshot
commit deletes all receipts for the subjects it commits — at every height,
not merely those at or below its own pin — and every resnapshot marking
deletes all receipts for the affected subjects, so invalidation is complete
even when the pool is never re-snapshotted. A pool entering
`ResnapshotRequired` therefore starts from no receipts and no carried-forward
coverage, so no orphaned-branch receipt can classify anything after a
resnapshot.

A resnapshot may legitimately land at a **lower** pin than the coordinate it
replaces, and that is accepted rather than refused: a reorg moves the
canonical height down at a block number, so an implementation that refused
every lower pin would force an administrative reset — the very thing routing
orphaned pools through resnapshot (D9) exists to avoid. The full receipt
invalidation above is what makes the lower pin safe: after the resnapshot the
pool holds no evidence from the branch it left, and an event on the new
canonical branch applies once, on its own position, because it postdates the
restored coverage.

The receipt key carries no block hash — it is `(exchange, subject,
block_number, log_index)` — and that is safe by construction rather than by
luck. A receipt is only ever read to classify a position at or before the
pool's own synced-through coordinate, and the only outcome a present receipt
can produce is a *skip*, never an application: a stale receipt can at worst
suppress a re-application, and can never introduce an orphaned-branch effect
into pool state. Branch changes that would make a hash-free receipt
misleading are exactly the events that clear it: reorg-orphaned coordinates
send the pool to `ResnapshotRequired` (clearing every receipt), and a fresh
snapshot commit clears the committed subjects' receipts entirely. A receipt
that outlived its branch is therefore unreachable, because the coordinate
that would have made it readable was discarded in the same transaction.
Adding a hash to the receipt key would preserve evidence this design
deliberately refuses to carry (the orphaned-branch coverage rule above).

### D8 — Exchange completeness is derived, never stamped

There is no exchange-wide snapshot stamp. An exchange is complete (ready)
for a target exactly when both hold:

- the incomplete count is zero — no pool is `Pending`, `Snapshotting`,
  `CatchingUp`, or `ResnapshotRequired`, and no registered subject lacks a cursor row; and
- the minimum synced-through coordinate over all managed pools reaches the
  target (block number, with that block's canonical hash).

Completeness is derived from per-pool rows on every read. A target is a
ceiling to reach, not a pin every pool was read at: pools legitimately
report different snapshot heights while sharing derived completeness once
their coverage converges. Any newly discovered pool, resnapshot demand, or
coverage shortfall makes the derivation incomplete again.

### D9 — Pruning and missing state retry the in-flight batch only

If a snapshot read hits missing historical state (pruned state at the pin),
the in-flight batch aborts with nothing committed and is retried at a fresh
head. Committed batches are never rescanned or invalidated by another
batch's pruning failure. The same scope applies to catch-up: if the event
range a pool needs is no longer available from its synced-through position,
that pool goes to `ResnapshotRequired` and is restored by a fresh snapshot;
successful arithmetic history is never reconstructed from unavailable state.
A crash or a stale-coverage pool likewise resumes from its own cursor —
never from an exchange-wide restart.

### D10 — Rejected alternatives

- **Independent `latest` reads.** Subcalls against the `latest` tag resolve
  at whatever head the node serves per call, so a batch can silently span
  several heights and hashes: the committed snapshot is not atomic at any
  one `(block_number, block_hash)`, the hash evidence D7 requires cannot be
  verified, and the result depends on node timing. Rejected without a
  fallback spelling.
- **Independent per-pool historical log crawls.** Crawling each pool's event
  history separately repeats the same block ranges once per pool, decides
  discard/apply per pool out of sequence (reintroducing the D5 race), and
  scales cost with pool count instead of chain range. The shared scan in D5
  is one pass over the range serving every snapshotted pool.
- **The fixed exchange-wide pin.** Preserved `latest`-window state and a
  stamp that claims uniform coverage over mixed per-pool progress; on a
  pruned node it expires mid-bootstrap and forces the restart this contract
  exists to avoid.

### D11 — The asynchronous journal is deferred explicitly

A concurrent durable event journal — where events are recorded independently
of snapshot sequencing and pools catch up from the journal at their own
pace — is **deferred**, not adopted and not precluded. The serialized loop
(D5) is the initial design, and it carries the correctness argument by
itself. The journal may be revisited only on measured evidence that
serialized catch-up is the bottleneck (the live-validation card under
`ITMPEG` gathers that evidence), and any future journal must feed the same
coordinator-owned cursors and transitions — it would be a delivery
mechanism under D1/D4, never a second sync authority.

The bounded receipt window (D4) is the opposite arrangement and does not
pre-empt that decision: receipts prove *that* a position was applied and are
pruned behind a horizon, whereas a journal would retain the events themselves
for replay. Nothing in this ADR's correctness rests on stored events.

## Amendment (2026-12-15) — unified pool-sync contract: one coordinator, two run policies, one scan frontier

**Status of this amendment: accepted design; core cutover implemented (7CNBS5).** Boundary 14 accepted the coordinator and retired the fixed-pin bootstrap; the 7CNBS5 cutover removed the legacy forward pool follower, exchange-marker liquidity authority, old branch/follow fences/modes, and the cold-boot command split. Shared Aave continuous machinery and shared transaction primitives remain.

### U1 — One progress authority

`pool_sync_cursors` (per-pool snapshot and synced-through block + hash, state), `pool_sync_event_receipts`, and snapshot/resnapshot state are the only liquidity progress and completeness truth. At v24 `exchanges` is configuration only (`id, chain_id, name, active, factory, deployer`): the legacy `last_update_block`, `last_update_block_hash`, `cursor_origin`, and `discovered_from_genesis` columns are dropped, and no exchange-wide liquidity stamp may decide completion, snapshot seeding, or resume. Discovery completeness has its own per-exchange home in `exchange_discovery_state` (U4 and the v24 amendment); run records and `ProjectionWriterGuard` fences remain only for single-writer exclusion and maintenance and never carry liquidity progress. The legacy fixed-pin→cursor migration table `pool_sync_migration_checkpoints` is not coordinator progress.

### U2 — One bounded coordinator step shared by both policies

Both policies run the same bounded step: refresh the canonical head; reconcile and discover creations; catch up Ready pools through bounded scan chunks (`CATCH_UP_SCAN_CHUNK_BLOCKS = 100_000`); snapshot pending pools in bounded fresh-pin batches; verify the canonical head/pin and bounded scan coordinate; commit family rows + per-pool cursors/coverage + receipts atomically. A step that completes catch-up only does not snapshot until the live cohort reaches the fresh head; aborts leave zero writes, and the existing per-pool contract above is preserved, not rebuilt.

### U3 — Two run policies

- **`UntilTarget(ceiling)`** — one-shot `pool update`. Completion is derived from per-pool rows: no pending pool and minimum coverage reaches the resolved target, with the discovery predicate holding. The fixed `MAX_STEPS = 256` ceiling is not a healthy finite-backlog failure: it must be removed, raised, or made resumable/derived so a 3.6M-row / 9.3M-cursor backlog (~1,136 batches at 8,192) completes or returns a truthful resumable partial report.
- **`Forever`** is continuous follow: it re-observes the fresh head after catch-up and uses the same step transitions. It never returns a false `StepBudget`; cooperative cancellation is terminal, leaves durable progress, and reports a truthful partial report.
- **One-shot target scoping (live finding, 2026-12-15).** `UntilTarget` must not let post-target creations block completion indefinitely. It considers only pools discovered at or before the resolved target for completion; creations above the target remain durable pending work for the next invocation/follow, are never silently dropped, and are reported truthfully. `Forever` absorbs continuous creation churn. Deterministic tests must cover creation events above target and steady-state creation churn.
- **Chain-level follow.** Multiple active exchanges must step interleaved (or an explicit equivalent) so a `Forever` exchange cannot starve later exchanges; cancellation is shared across the chain loop.

### U4 — Separate durable hash-bearing scan frontier

One durable per-exchange discovery-state row in `exchange_discovery_state` records two independent facts: the historical `covered_from_genesis` claim and the canonical-hash-bearing scan frontier `(scanned_block, scanned_hash, scanned_origin)`. It is distinct from per-pool coverage and can never serve as a liquidity completeness stamp. Every committed frontier coordinate is canonical-hash-verified; a rewind/reorg advances it only after canonical verification and classifies affected pools per pool. Pools first discovered in `Forever` are registered and snapshotted/caught up by later bounded steps. The v24 amendment below fixes the table, migration, and door contract; absent row = never scanned, claim-only is a valid positive state, and the legacy `exchanges.discovered_from_genesis` column is gone.

### U5 — Reorg and failure semantics

Validate canonical hashes at every commit. A non-canonical stored pool coordinate routes only the affected pools to `ResnapshotRequired`, and `Forever` automatically resnapshots them on later steps. No exchange-wide branch cursor or follow anchor is required for correctness. An unverified head or failed family write aborts the whole chunk with zero writes and no cursor movement (acceptance example 15 above).

### U6 — Verification and maintenance

Canonical head/pin (and frontier) verification remains mandatory on every coordinator commit. If optional per-chunk on-chain-truth or market-wide verification is retained, it must be a shared coordinator commit guard (red writes zero rows and leaves cursors unadvanced) or a post-run `pool verify`, never a second engine. SQLite/WAL checkpoint cadence is maintenance, not progress; `pool_sync_migration_checkpoints` is the legacy migration table, not coordinator progress.

### U7 — Single-writer exclusion and run records

The coordinator path currently acquires no writer fence; the unified contract requires per-exchange scope `pool-exchange:<chain>:<exchange>`, sorted `ProjectionWriterGuard` acquisition, and a run record (run id, heartbeat, lifecycle, outcome, cancel, stale-record recovery) for both policies. These records/fences are exclusion and maintenance only, never liquidity authority.

### U8 — Snapshot seed and bot-resume consumer migration

Before the v24 cutover, consumer doors derived the bot resume anchor `S` from `exchanges.last_update_block` (`snapshot.rs`, `read.rs`, `held_read.rs`, `read_session/pool_chain.rs`, bot `lifecycle.rs`/`bot.rs`, and exchange-resume helpers). The implemented cutover derives the anchor conservatively from loaded pools' per-pool snapshot/synced-through coordinates (the per-family minimum via one shared helper), so no stale/null bot anchor survives while per-pool coverage is correct and `exchanges` carries no progress columns.

### U9 — Hard cutover surface

One-shot is `pool update`; continuous follow is `pool update --follow`. The legacy `pool sync` engine and its chunk/max-range/checkpoint/verify knobs are removed with no alias; retired flags exit 2 loudly at argv. Python `degenbot.updater.run_pool_update` and its stubtest surface route the same one-shot/follow policies through the shared `run_chain_sync` entry. Reports derive from per-pool rows plus scan frontier/last head, never one exchange stamp. Per AGENTS' backwards-compatibility rule there is no permanent parallel implementation.

### U10 — Retirement plan (ADR-087) and preserved shared machinery

**Pool-only deletion at cutover:** the legacy pool forward follower and its exchange-marker restart semantics; branch-cursor/follow fences and old run modes; the old cold-start refusal command split (coordinator cold start becomes the only cold-start path); `pool sync` knobs/flags/aliases per U9; Python's forward-only entry/plumbing; pool-only tests, tripwires, and stale docs.

**Keep (shared with Aave):** `ContinuousSyncRunner` and the shared Aave continuous recovery/evidence/checkpoint/cap model; shared fetch/decode/apply/prune/transaction and WAL/SQLite maintenance primitives; `ProjectionWriterGuard`/run-registry machinery for exclusion; Aave reset/backfill; historical discovery-coverage fact and legacy migration commands until separately retired. The nine foreign dirty paths named on the boundary-14 rollout card stay outside every card in this sequence and are preserved byte-for-byte.

### U11 — Deferred follow-up sequence (dependency-ordered)

1. **Schema + coordinator foundation:** durable scan frontier table/migration with canonical/rewind rules; coordinator single-writer fences/run records; chain-level multi-exchange stepping; `UntilTarget` step-budget and post-target creation scoping; snapshot-seed consumer migration; verification placement/tests.
2. **Core retirement/cutover:** move Python/core/API to the coordinator; delete the pool-only forward follower, exchange-marker restart semantics, old branch/follow fences/modes, and the old cold-start refusal split; keep shared Aave machinery; delete retired tests/tripwires.
3. **CLI/Python surface cutover:** implement `pool update --follow`; remove or explicitly alias `pool sync` and its knobs; regenerate stubs; update docs; no permanent parallel implementation.
4. **Live validation and ADR closeout:** Base V4 follow, V2/V3 paths, post-target creation churn, reorg/resume/fences, final gates, and ADR status/evidence updates.

This task changes documentation only; the v24 amendment below records its implementation.

## Amendment (2026-12-16) — v24 exchange-sync consolidation (implemented)

This amendment records the schema, vocabulary, read-model, status, and recovery
contract that landed as the v24 atomic cutover.

### V1 — Configuration-only exchanges and one discovery-state home

`exchanges` is configuration only: `id, chain_id, name, active, factory,
deployer`. The legacy progress-looking columns (`last_update_block`,
`last_update_block_hash`, `cursor_origin`, `discovered_from_genesis`) are
dropped in v24, and every raw-SQL reader/writer and public API of those columns
is retired or migrated to configuration-only rows and per-pool cursors.

Discovery completeness has one obvious home per exchange:
`exchange_discovery_state(exchange_id PRIMARY KEY, covered_from_genesis DEFAULT
0, scanned_block, scanned_hash, scanned_origin)`. The genesis claim and the
scanned triple are independent columns preserved by column-preserving upserts:
the frontier writer inserts an absent row with `covered_from_genesis=0` and the
scanned triple and updates only the scanned triple on conflict; the
claim writer inserts/updates only `covered_from_genesis=1` and preserves the
scanned triple. Every discovery-state read and write door is chain-qualified
against `exchanges(chain_id, id)` in the same transaction and returns typed
`DbError::MissingRow` for a wrong-chain or absent exchange without writing or
classifying it as `never_scanned`/genesis. An absent row means never scanned;
a present row with `covered_from_genesis=1` and a NULL triple is a valid
claim-only completeness state, never `never scanned` (ADR-120).

### V2 — One per-pool vocabulary and shared subject union

The initial per-pool cursor state is `pending` (formerly `discovered`), and the
aggregate non-ready count is `incomplete` (formerly an aggregate `pending`)
across the DB CHECK constraint, Rust enums/reports, CLI text/JSON, and Python
JSON. `missing_cursor` is an explicit count: registered subjects are the union
of `pools` and `managed_pools` through `pool_managers`, LEFT JOIN
`pool_sync_cursors`; a subject with no cursor row is synthesized as `pending`,
counted in `missing_cursor` and `incomplete`, and forces both authoritative
floors NULL. Chain aggregation uses sticky unknown floors: any non-empty
exchange with a NULL floor makes the chain floor NULL, while a legitimately
empty `total_pools=0` exchange does not poison it. `PoolSyncReport::report_on`,
`SyncReportView`, `ChainSyncReport`, CLI/Python JSON, and
`ExchangeResumeState`/`exchange_resume_cursors`/`PoolUpdateFailure::resume_lines`
all derive from the same shared subject union and agree row-for-row with
`exchange_sync_status`.

### V3 — Derived read model and probe-backed status

`exchange_sync_status` is a read-only SQL view over configured `exchanges` LEFT
JOIN `exchange_discovery_state`, the subject/cursor aggregate, and
`updater_run_registry` on `pool-exchange:<chain>:<exchange>`. Every configured
exchange appears exactly once, including a never-run exchange; orphan registry
rows whose exchange configuration was deleted are composed outside the view by
the reader spine. The view exposes discovery state presence/scanned fields,
liquidity counts (`pending`, `missing_cursor`, `snapshotting`, `catching_up`,
`ready`, `resnapshot_required`, `incomplete`) and sticky floors; it is a SQL
read model only and a registry row in it is not liveness evidence.
`degenbot pool status --chain <CHAIN> [--name NAME] [--json]` drives the shared
`read_updater_status` spine (one query-only snapshot under shared maintenance
participation plus live fence probes), attaches view rows by projection key,
renders retained orphan entries, and computes explicit `run_health` with
`RunRecord::health(probe, None, now_ms)` for pool-exchange projections so the
inherited registry cursor is ignored and never produces a false `lagging`.
Aave `database status` also uses `None` and never judges cursor lag, while
observation-backed read sessions keep cursor-based Aave health.
`degenbot database status [--json]` uses the same vocabulary for configured,
never-run, claim-only, and orphan entries with deterministic JSON and exit
parity. Discovery status classification is `scanned`, `claim_only`,
`frontier_unavailable`, or `never_scanned`; claim-only renders
`from genesis: yes; scan frontier unavailable (claim retained)`.

### V4 — Reset, backup, and irreversible restore

`exchanges` configuration and `pool_managers` stay; `pool reset` clears the
exchange's pools, tick/liquidity maps, `exchange_discovery_state`,
`pool_sync_cursors`, `pool_sync_event_receipts`, and continuous evidence in one
fenced transaction. The v24 contraction is irreversible to older binaries
(`SchemaAhead` refusal): a production upgrade requires a verified pre-upgrade
backup through `degenbot database backup`, recorded path/digest, and a named
restore owner. Normal `degenbot database restore` requires `--previous-binary`,
derives the normalized Stage-B golden from a manifest-free copy of the
digest-verified source before any destination mutation, quarantines originals
under a write-ahead phase manifest, validates Stage A (schema/integrity/row
probes) and Stage B (disposable-copy previous-binary `database status`) while
the destination remains fenced/quarantined/manifest-tracked, and only then
commits/cleans up. Post-publish validation failure is a fail-closed `PUBLISHED`
hold requiring `degenbot database restore --recover`; normal opens return
`RecoveryRequired`, and the canonical `run_bot.sh` launcher refuses any driver
launch while a sibling restore manifest exists.

## Amendment (2026-12-16) — legacy sync adoption contract (schema v25 design; implementation pending)

**Status of this amendment: accepted design contract for the schema v25 / coordinator / CLI adoption cards; no production code is described as built here.** This section is the source of truth for the adoption door, refusal taxonomy, status classification, recovery transitions, and the D5/D6 amendments below. The v24 amendment above remains in force.

### W1 — Legacy evidence classes and hash provenance (adds to D5/D6)

An exchange created before v24 has legacy-synced state but no per-pool coordinator cursors. Adoption recovers it without pretending a genesis scan happened. Exactly three evidence sources are legal, and the door selects at most one:

| Provenance (`evidenceSource`) | Source | Marker evidence |
|---|---|---|
| `v25_staging` | default when no source flag is given: the v25 durable preservation relation staged by upgrade/heal (the schema card owns its exact relation name) | staged exchange marker `(block, hash, cursor_origin)` plus preserved discovery claim/frontier/cursor provenance |
| `legacy_backup` | `--legacy-db <PATH>`: a read-only pre-v24 (schema-21) backup file | the exchange row's legacy marker `(last_update_block, last_update_block_hash, cursor_origin)` |
| `operator_attestation` | `--anchor-block <BLOCK> --anchor-hash <HASH>` | the explicit marker pair |

- The backup file is opened read-only and never modified.
- Per-subject family stamps (`liquidity_update_block`/`liquidity_update_log_index` on V3/V4 family rows) and liquidity maps are **eligibility corroboration only**; they are never a source of the branch hash. A hashless family stamp — or an entire family stamp set with no exchange marker hash — cannot seed a cursor and cannot supply or synthesize a marker hash. No path derives a marker hash from the current node or from family stamp heights.
- The marker hash must come from the selected evidence class. An absent/null hash is `missing_hash` (whole-run refusal `missing_marker_hash`); a hash that is not `0x` followed by 64 hex characters is `malformed_hash` (`malformed_marker_hash`). A hashless staged or backup marker refuses whole-run even when every subject carries a non-NULL family stamp.
- Provenance source and verification result are durable facts recorded with the adopted baseline and reported on every dry-run, apply, and recovery report.

### W2 — Marker canonical verification (six-value enum) and RPC ordering

Before any state changes, the supplied marker hash is verified as the canonical block hash at `marker.block` on the exchange's chain. The verification outcome is exactly one of the six values:

`verified` | `mismatch` | `unavailable` | `missing_hash` | `malformed_hash` | `wrong_chain`

Derivation, in order:

1. absent/null marker hash -> `missing_hash` (refusal `missing_marker_hash`);
2. marker hash fails `0x` + 64-hex validation -> `malformed_hash` (refusal `malformed_marker_hash`);
3. the RPC endpoint's chain id differs from the exchange's configured `chain_id` -> `wrong_chain` (refusal `wrong_chain_rpc`);
4. RPC transport error, timeout, or block lookup with no canonical block response -> `unavailable` (refusal `canonical_unavailable`);
5. canonical hash at `marker.block` differs from the supplied marker hash -> `mismatch` (refusal `canonical_mismatch`);
6. equal -> `verified`.

**Only `verified` may compute a plan or apply.** Every other value is a whole-run typed refusal with nonzero exit and zero cursor/baseline/provenance/staging/discovery writes. Dry-run reports the refusal state (`canonicalVerification` plus the whole-run refusal entry, `baseline: null`) but never computes or presents an appliable plan. `--force` never overrides any of these values (W6).

**RPC-before-transaction ordering (ADR-112).** Marker reads from staging/backup/argv and canonical-hash acquisition run **before** acquiring the maintenance participation/writer fence (`ProjectionWriterGuard` for `pool-exchange:<chain>:<exchange>`) and before opening the SQLite write transaction. No RPC call occurs inside any database transaction. The fenced transaction re-reads the exchange identity and the marker evidence it depends on as an in-transaction fence; any divergence aborts with `exchange_evidence_conflict` and zero writes.

### W3 — Subject admission and the zero-adoptable rule

Registered subjects are the exchange's shared subject union: V2/V3 rows from `pools` by family and managed-V4 rows through `pool_managers`. For each subject, apply the idempotent-baseline precedence (W6) first, then classify in this precedence order:

1. `evidence_ahead` (stored independent cursor conflict; W4);
2. `evidence_behind` (stored independent cursor conflict; W4);
3. `family_no_per_subject_stamp` — **every V2 subject**: V2 rows carry only fee/config columns and have no per-subject stamp or liquidity map, so V2 is explicitly never marker-adopted;
4. `null_stamp` — V3/V4 subject whose family stamp block is NULL/absent and that has no attributable liquidity map/position rows;
5. `stamp_after_anchor` — V3/V4 subject whose non-NULL family stamp block is greater than `marker.block`;
6. `ambiguous_family_state` — V3/V4 subject whose stamp/map pair cannot be attributed unambiguously: a NULL/absent stamp **with** non-empty liquidity map/position rows, or a non-NULL stamp whose required stamped map relation is unreadable/missing or whose family rows carry conflicting stamps;
7. otherwise the subject is **adoptable**: V3/V4 with a non-NULL family stamp block `<= marker.block` and a consistent stamped map.

`upsert_v4_pools` creates NULL-stamp rows, so a NULL stamp is not proof of coverage. The chain-1 V4 case (12,450 NULL-stamp subjects) is exactly this rule: those subjects fail admission (`null_stamp` or `ambiguous_family_state`) and remain pending/resnapshot; they are never seeded.

Each non-adoptable subject is named in `refusals[]` with `subject`, `class`, `reason`, `scope: "subject"`. Per-subject exclusions do not by themselves fail a run that adopts at least one eligible subject; they leave the named subject pending/resnapshot per W4. Existing real cursor coordinates are never overwritten.

An adoptable subject is seeded at the marker coordinate: `snapshot = synced_through = (marker.block, marker.hash)`, cursor state `catching_up`, with adoption provenance bound to `(marker.block, marker.hash)` (W9).

**Zero-adoptable rule.** Any apply whose adoptable set is empty — V2-only, all-NULL V3/V4, or a mixed exchange with no eligible subject (including one whose only eligible subjects are excluded ahead/behind) — records **no legacy baseline**, writes **zero cursors**, leaves staged evidence intact, and returns the typed whole-run refusal `no_adoptable_subjects` pointing to `--resnapshot-unresolved`. Dry-run reports the same refusal state and counts without presenting an appliable plan. Staged V2/all-NULL evidence is cleared only by the `--resnapshot-unresolved` resolution before normal snapshots run; the zero-adoptable refusal is never a dead end (W10). V2 baseline fabrication is never permitted.

### W4 — Complete refusal-class table

Whole-run refusals (`scope: "whole_run"`, `subject: null`). Any one ends the run with zero writes to cursors, baseline, provenance, discovery state, or staged evidence (a refusal never clears staged evidence):

| Class | Trigger | Exit |
|---|---|---|
| `missing_marker_hash` | selected/implied evidence yields no marker hash (`canonicalVerification = missing_hash`) | 64 |
| `malformed_marker_hash` | marker hash fails `0x` + 64-hex validation (`malformed_hash`) | 64 |
| `canonical_mismatch` | canonical hash at `marker.block` differs from the marker hash (`mismatch`) | 64 |
| `canonical_unavailable` | RPC transport/block lookup unavailable (`unavailable`) | 75 (retryable) |
| `wrong_chain_rpc` | RPC endpoint chain id differs from the exchange chain (`wrong_chain`) | 64 |
| `anchor_within_lookback` | `marker.block <= family discovery lookback`: the forward scan floor `marker.block - lookback` would be `<= 0`, forcing a block-0 scan/genesis claim | 64 |
| `no_legacy_evidence` | the selected/implied evidence source yields no marker evidence at all (no v25 staged evidence, backup lacks the exchange marker row, or the requested chain/exchange has no legacy evidence) | 64 |
| `schema_migration_required` | database schema is behind v25; typed `MigrationRequired` naming `degenbot database upgrade` (ordinary opens never auto-upgrade) | 69 |
| `no_adoptable_subjects` | verified plan whose adoptable set is empty (W3); points to `--resnapshot-unresolved` | 64 |
| `exchange_evidence_conflict` | exchange-level contradiction or rewind: absent exchange for the requested chain/name, evidence belonging to another chain/exchange, in-transaction marker/evidence divergence from the pre-RPC read, or a stored exchange-level fact that contradicts the requested adoption | 64 |

Check ordering: argv/usage errors exit `2` before any DB/RPC access; schema (`schema_migration_required`); exchange identity/evidence read (`no_legacy_evidence`, `exchange_evidence_conflict`); local hash validation (`missing_marker_hash`, `malformed_marker_hash`); RPC verification (`wrong_chain_rpc`, `canonical_unavailable`, `canonical_mismatch`); lookback (`anchor_within_lookback`); then admission and zero-adoptable (`no_adoptable_subjects`). The first failing check is the single whole-run refusal reported; subject refusals are computed only once verification and lookback pass.

Per-subject exclusions (`scope: "subject"`, `subject` names the pool identity):

| Class | Trigger | Effect on that subject |
|---|---|---|
| `evidence_ahead` | stored independent canonical cursor has canonical height `> marker.block` (snapshot or synced-through), or the adoption plan would rewind it | **Preserve** the cursor and its coordinates as-is (never seed at marker); list in `refusals[]`; continue adopting other eligible subjects |
| `evidence_behind` | stored independent cursor is below the marker (either coordinate block `< marker.block`), or mismatched with the marker (coordinate at `marker.block` whose hash differs from `marker.hash`) | Preserve stored coordinates and independent evidence; never seed at marker; transition `catching_up`/`ready`/`snapshotting` (live) to `resnapshot_required` with D7 receipt invalidation; `pending` stays `pending` (and already `resnapshot_required` stays) — never resnapshot-mark a pending row; list in `refusals[]`; continue adopting other eligible subjects |
| `family_no_per_subject_stamp` | every V2 subject (no per-subject stamp/map) | Never marker-adopted; seed zero V2 cursors; leave pending/resnapshot as-is |
| `null_stamp` | V3/V4 subject with NULL/absent family stamp and no attributable map rows | Left pending/resnapshot as-is; never seeded |
| `stamp_after_anchor` | V3/V4 subject with non-NULL stamp block `> marker.block` | Left pending/resnapshot as-is; never seeded |
| `ambiguous_family_state` | V3/V4 subject with NULL stamp + non-empty map, or non-NULL stamp with unreadable/missing/conflicting map/stamp relation | Left pending/resnapshot as-is; never seeded |

`refusals[]` ordering is deterministic: a whole-run entry (when present) first, then subject entries sorted by subject identity ascending. `reason` is a stable human-readable string naming the concrete conflict/coordinate detail.

`exchange_evidence_conflict` is reserved for exchange-level contradiction/rewind; per-subject ahead/behind conflicts are never exchange-wide refusals (an independent ahead cursor is preserved per-subject and does not abort a run that adopts others). When a subject matches both a cursor conflict and a family-stamp exclusion, the cursor exclusion (`evidence_ahead`, then `evidence_behind`) names it.

### W5 — Exact adoption/recovery door, arguments, and provenance enum

```bash
degenbot pool adopt-legacy --chain <CHAIN> --name <NAME> \
    [--legacy-db <PATH> | --anchor-block <BLOCK> --anchor-hash <HASH>] \
    --rpc-url <URL> [--dry-run] [--force]

degenbot pool adopt-legacy --chain <CHAIN> --name <NAME> \
    --resnapshot-unresolved [--dry-run] [--force]
```

- `--chain` and `--name` are required and chain-qualify the exchange. An absent exchange for that chain/name or a wrong-chain identity is refused with zero writes (`exchange_evidence_conflict` on the adoption door; a typed missing-row refusal on the resolution door).
- Source selection (mutually exclusive):
  - no source flag -> v25 staged evidence, provenance `v25_staging`;
  - `--legacy-db <PATH>` -> read-only pre-v24 backup, provenance `legacy_backup`;
  - `--anchor-block <BLOCK> --anchor-hash <HASH>` (both required together) -> explicit operator marker, provenance `operator_attestation`;
  - `--resnapshot-unresolved` -> the recovery disposition (W10); local/offline, no `--rpc-url` required, and no RPC call is issued in this mode (a supplied `--rpc-url` is ignored). It is mutually exclusive with `--legacy-db` and `--anchor-*`.
- Any conflicting source combination, a partial `--anchor-*` pair, or a missing required flag is an argv usage error (exit `2`) before any database or RPC access.
- `--rpc-url <URL>` is required for adoption modes and irrelevant to recovery mode.
- `--dry-run` computes and reports the plan/refusal/resolution counts and writes **nothing** (no cursor, baseline, provenance, staging, discovery, or resolution write).
- `--force` skips **only** the interactive confirmation of an already-valid apply/resolution plan. It never changes verification (`canonicalVerification`), admission, schema, lookback, evidence, or any refusal outcome: a mismatch plus `--force` (or any whole-run refusal plus `--force`) exits nonzero with zero writes. Apply without `--dry-run` prompts unless `--force`; declining confirmation writes nothing.
- The door requires schema v25: any older schema returns typed `MigrationRequired` naming `degenbot database upgrade` (exit 69, zero writes). Ordinary opens never auto-upgrade.
- `degenbot database migrate-pool-sync` stays local/offline, but **must refuse** any exchange carrying legacy adoption staging, adopted legacy baseline/provenance, invalidation, or resolution state. Its typed refusal names the exchange, directs the operator to `degenbot pool adopt-legacy` or `degenbot pool adopt-legacy --resnapshot-unresolved` as applicable, exits 64, and writes zero cursors (contract tests on adopted and invalidated fixtures). It never drops, rewrites, or seeds legacy adoption facts.
- **CLI reference delivery.** `docs/rust-cli.md` is the authoritative flag/exit-code reference: the CLI implementation card (CQ3ER3) must add its `pool adopt-legacy` row/flags/exit codes and the W11 discovery vocabulary to the `pool status` and `database status` rows so it does not disagree with this contract. This contract card owns only the ADR and `docs/cli/pool.md`/`docs/cli/database.md` surfaces.

Provenance enum (exact JSON spelling) for `evidenceSource` and the durable baseline source: `v25_staging` | `legacy_backup` | `operator_attestation`.

### W6 — Idempotency precedence, `--force`, and report/error fields

A valid existing legacy baseline at the same `(marker.block, marker.hash)` takes precedence before per-subject admission: baseline-provenance subjects (membership bound to that coordinate/hash) are **already adopted**. They are never reported as `evidence_ahead` or `evidence_behind`, and they never contribute to a `no_adoptable_subjects` zero-adoptable determination. An idempotent rerun after catch-up progress reports idempotent success (exit 0, `baseline.alreadyPresent: true`) and reconciles only unadopted conflicts: subjects outside the existing baseline membership are classified and admitted/excluded by W3/W4, while existing members keep their cursors and coordinates untouched. A valid existing baseline at a different `(block, hash)` is an `exchange_evidence_conflict` whole-run refusal (never silently replace or mix baselines; the operator uses `--resnapshot-unresolved` first).

Report JSON (deterministic, keys fixed; dry-run and apply emit the same schema; recovery mode sets adoption-only fields to null):

```json
{
  "command": "pool adopt-legacy",
  "mode": "adopt",
  "dryRun": true,
  "chainId": 1,
  "exchangeId": 7,
  "name": "uniswap_v4",
  "evidenceSource": "legacy_backup",
  "markerBlock": 26575116,
  "markerHash": "0xcf0db8f1b2c7a8825007f16b39ba001040268d2c941ed8d5f39e2c6c281b1dcb",
  "canonicalVerification": "verified",
  "adoptableCount": 208902,
  "pendingCount": 12450,
  "resnapshotRequiredCount": 0,
  "refusals": [
    { "subject": "uniswap_v4:0x...", "class": "ambiguous_family_state", "reason": "...", "scope": "subject" }
  ],
  "baseline": {
    "label": "legacy_baseline",
    "block": 26575116,
    "hash": "0xcf0db8f1b2c7a8825007f16b39ba001040268d2c941ed8d5f39e2c6c281b1dcb",
    "source": "legacy_backup",
    "alreadyPresent": false
  },
  "resolution": null
}
```

Field definitions:

- `mode`: exact JSON spelling `adopt` for both adoption sources (dry-run and apply) or `resnapshot_unresolved` for the recovery disposition.
- `evidenceSource`: provenance enum above; `null` in recovery mode.
- `markerBlock` / `markerHash`: the marker coordinate verified or refused; null when `no_legacy_evidence` or in recovery mode. On `missing_marker_hash`, `markerHash` is null; on `malformed_marker_hash`, it carries the rejected input string.
- `canonicalVerification`: the six-value enum whenever hash verification ran or the hash was absent/malformed; `null` only when the refusal precedes hash acquisition (`schema_migration_required`, `no_legacy_evidence`, or a pre-verification `exchange_evidence_conflict` such as an absent/wrong exchange identity detected before the RPC call) and in recovery mode. A **post-verification** `exchange_evidence_conflict` (in-transaction marker/evidence divergence from the pre-RPC read, or an existing valid baseline at a different `(block, hash)`) preserves the computed enum value (for example `verified`). Only `verified` yields a plan/apply; every other value is a whole-run refusal (W2) with nonzero exit and zero writes.
- `adoptableCount`: post-run registered subjects that are baseline-provenance adopted under this baseline coordinate/hash (existing members included, so an idempotent rerun is nonzero when the baseline has members); `0` on any whole-run refusal or in recovery mode.
- `pendingCount`: post-run registered subjects remaining `pending` (including no-cursor synthesized pending); on whole-run refusal, the unchanged current count. In recovery mode it is the post-resolution `pending` count (pending/unproven rows stay pending).
- `resnapshotRequiredCount`: post-run registered subjects in `resnapshot_required` (including `evidence_behind` transitions and pre-existing resnapshot rows); on whole-run refusal, the unchanged current count. In recovery mode it is the post-resolution `resnapshot_required` count, including baseline-dependent live/ready/snapshotting rows moved to `resnapshot_required`.
- `refusals[]`: whole-run entry (if any) first, then subject entries sorted by subject identity; each has exactly `{subject, class, reason, scope}`, with `subject: null` for whole-run.
- `baseline`: `{"label":"legacy_baseline","block":<int>,"hash":"0x…","source":<provenance>,"alreadyPresent":<bool>}` for a verified plan/apply/idempotent rerun; `null` on whole-run refusal and in recovery mode.
- `resolution`: `null` in adoption mode; in recovery mode `{"label":"resolved_by_resnapshot","preservedCount":<int>,"resetCount":<int>,"clearedStagedEvidence":<bool>,"clearedBaseline":<bool>}` (W10).

**One-transaction atomicity.** Apply commits all cursor updates, baseline/provenance membership writes, invalidation transitions, and staging clearing in **one** SQLite transaction under maintenance participation and the writer fence. Any failure or interruption at the cursor-write or baseline-write boundary rolls back the whole transaction: zero changed cursors, no baseline, no provenance membership, no partial live cohort, staged evidence intact. No observer sees a partial live cohort. Idempotent rerun converges.

### W7 — D5 amendment: bounded transaction-connection fold reads

D5's "the fold's base map is read outside the commit" is amended for the coordinator's fold:

- A bounded fold map read **may** run on the coordinator's writer-fence SQLite transaction connection through typed on-connection readers, **one pool at a time**, with no nested store-handle lock: the public typed on-connection map/marker reader doors (`v3_liquidity_map`, `v4_liquidity_map`, marker reads; the scan card promotes the existing `pub(crate)` on-connection bodies) are called while the single writer-fenced `BEGIN IMMEDIATE` transaction is open, the map is folded and written, and the map is discarded before the next pool. No second store handle is opened or locked during the fold.
- The in-transaction family-marker re-read is **retained** as the fence: the scan records the family marker (last liquidity-update block and log index) each base was read with; immediately before writing, the fold re-reads that marker through the transaction connection and aborts the whole chunk on divergence (nothing written, coverage unadvanced, position redelivered to a later scan).
- Correctness is strengthened, not replaced: the writer fence (single-writer exclusion for `pool-exchange:<chain>:<exchange>`; ADR-112) **plus** the SQLite write transaction excludes non-coordinator writers from intervening between the map read and the write; a writer that bypasses both is outside this contract as before. The fold stays bounded to one pool's map at a time (no pre-transaction full-map caching of every touched pool).

### W8 — D6 amendment: commit-boundary discovery naming for ALL families

D6's carve-out that "the door's placement fixes that naming at SCAN time, outside the chunk's transaction" is amended for **all families** (V2, V3, and V4):

- Discovery naming moves into the commit-boundary fold. Scans never write main-DB pool identities, pool rows, or base discovery rows. During a scan window, discoveries are spooled in the ephemeral per-scan scan spool: V4 creations keyed by pool hash, and V2/V3 `PairCreated`/`PoolCreated` candidates keyed by their family identity. The spool is owned by the scan and never visible to other processes.
- At the commit boundary, inside the single writer-fenced transaction, the fold allocates the managed-pool/pool id and family row via public on-connection doors and writes the base row, family/detail rows, cursor, and event receipt atomically inside that transaction. No scan-time main-DB naming occurs.
- A crash or failure mid-window therefore leaves **zero** `pools`, `pool_managers`, base discovery, detail, cursor, or receipt rows for V2/V3/V4 creations from the uncommitted window; the stale ephemeral spool is cleaned on the next acquisition, and resume re-discovers from the last committed boundary without duplicate or skipped identities. A created pool enters `Pending` per D6; discovery still makes the exchange incomplete (D8).

### W9 — Durable legacy baseline, provenance, and invalidation

The legacy adoption baseline is a durable discovery fact on the exchange's discovery-state home (schema v25), strictly separate from `covered_from_genesis` and the scanned frontier `(scanned_block, scanned_hash, scanned_origin)`:

- The nullable pair `(legacy_adopted_block, legacy_adopted_hash)` with paired-null/hash-format CHECKs, plus durable provenance (`v25_staging` | `legacy_backup` | `operator_attestation`), invalidation state, and resolution state sufficient to represent `legacy_adoption_required`, `legacy_baseline_invalidated`, and `resolved_by_resnapshot` without manual SQLite surgery.
- Per-subject adoption membership/provenance bound to the adopted snapshot coordinate/hash distinguishes baseline-dependent adopted subjects from independent pre-existing real cursors. Any later independent coordinator snapshot commit for a subject **must retire that subject's legacy-baseline provenance inside the snapshot's commit transaction**, so provenance never carries onto a new snapshot.
- Writing the baseline never sets `covered_from_genesis=1`, never writes the scanned triple, and never claims block-0 coverage. A baseline-anchored scan records its true non-genesis origin (`scanned_origin = 'windowed'`, never `genesis`).
- The baseline durably stores its verification result: adoption writes a baseline only with stored `canonicalVerification = verified`; durable invalidation records `mismatch`. Read-only status reports these stored results and performs no RPC (W11); live canonical re-verification is a coordinator/run-time act (ADR-120 R3/R5).
- Schema migration and heal preserve legacy evidence only: they never seed `pool_sync_cursors`, never write `legacy_adopted_block`/`legacy_adopted_hash`, and never certify discovery. Only the explicit `degenbot pool adopt-legacy` door adopts a baseline.
- `legacy_adoption_required`: active exchange with preserved unadopted legacy evidence (v25 staging including V2/all-NULL staged evidence, the step-25 unresolved disposition for pre-existing v24 exchanges with surviving legacy evidence, or a missing/untranslatable marker) and no valid baseline. Coordinator one-shot/follow refuses that exchange with a typed `legacy_adoption_required` error naming `degenbot pool adopt-legacy` and `--resnapshot-unresolved` instead of starting a block-0 scan; zero cursor/discovery writes.
- `legacy_baseline_invalidated`: the stored adopted baseline coordinate/hash failed canonical verification (reorg/noncanonical hash mismatch) at coordinator/read-time verification. The coordinator durably marks the baseline invalid and refuses with typed `legacy_baseline_invalidated` naming `degenbot pool adopt-legacy --resnapshot-unresolved`, zero scan/genesis writes. Unavailable/wrong-chain verification is a typed refusal/abort with zero writes and the baseline unchanged — unverified evidence never durably invalidates or anchors a baseline. Reorged/stale baselines are recoverable, never silently treated as covered.
- `resolved_by_resnapshot`: durable resolution recorded by the recovery disposition (W10); a supported state, never a dead end.

### W10 — Recovery dispositions and `--resnapshot-unresolved` transition table

`legacy_adoption_required` and `legacy_baseline_invalidated` are supported recoverable states, not dead ends. Recovery is:

```bash
degenbot pool adopt-legacy --chain <CHAIN> --name <NAME> --resnapshot-unresolved [--dry-run] [--force]
```

Local/offline (no RPC required or issued), under maintenance participation and the writer fence, in **one** transaction it:

1. durably records the resolution (`resolved_by_resnapshot`);
2. clears **only** the exchange's unadopted staged evidence (including the step-25 unresolved disposition; V2/all-NULL staged evidence is cleared only here) **or** its invalidated/adopted legacy baseline and baseline-provenance membership;
3. preserves independent canonical real cursor coordinates, the independent discovery claim/frontier (`covered_from_genesis` and the scanned triple are never modified), and all independent cursor provenance.

It clears `legacy_adoption_required` and `legacy_baseline_invalidated` so normal coordinator snapshots proceed without a legacy baseline or a fabricated genesis claim. It never creates a baseline, never sets `covered_from_genesis`, never deletes independent real cursors, and requires no manual SQLite surgery. Dry-run reports preserved/reset counts and writes nothing; confirmation is required unless `--force`.

Per-state transition table (writer-fenced, re-read inside the transaction):

| Subject state & provenance | Resolution action |
|---|---|
| baseline-dependent adopted `catching_up` | -> `resnapshot_required` (D7 receipt invalidation) |
| baseline-dependent adopted `ready` | -> `resnapshot_required` (D7 receipt invalidation) |
| baseline-dependent adopted `snapshotting` | -> `resnapshot_required` under the writer fence |
| independent `snapshotting` (no baseline provenance) | **Preserved** as `snapshotting` for normal coordinator stale-snapshotting recovery |
| independent `catching_up` / `ready` (real canonical cursor) | **Preserved** unchanged (state and coordinates) |
| `pending` / unproven / NULL-stamp / V2 / no-cursor synthesized | **Stay `pending`** — never call `mark_resnapshot_required` on a pending subject (the state machine rejects `Pending -> ResnapshotRequired` as `IllegalTransition`) |
| already `resnapshot_required` | Stays `resnapshot_required` (baseline membership, if any, retired) |

Any `snapshotting` state is handled under the writer fence (no snapshot commit can race the resolution). Baseline-dependent live/ready rows move to `resnapshot_required`; pending and unproven rows never transition to `resnapshot_required` here. The resolution outcome reports preserved-vs-reset counts: `preservedCount` counts cursor rows whose state, coordinates, and independent provenance are byte-identical before/after (independent real cursors, preserved independent `snapshotting`, pending/unproven rows); `resetCount` counts subjects whose baseline-provenance membership is retired or whose state moves to `resnapshot_required`; `preservedCount + resetCount` equals the exchange's registered subject count. `clearedStagedEvidence` reports clearing of unadopted staged evidence and/or the step-25 unresolved disposition; `clearedBaseline` reports clearing of an adopted/invalidated legacy baseline.

Every durable refusal state has a recovery path: `legacy_adoption_required` and `legacy_baseline_invalidated` are cleared only by `--resnapshot-unresolved` (or a fresh verified adoption); `no_legacy_evidence` is a transient refusal for a request with nothing to recover, not a persisted exchange state.

Recovery refusals: schema behind v25 -> `schema_migration_required` (exit 69, typed `MigrationRequired` naming `degenbot database upgrade`); exchange absent/wrong-chain -> typed missing-row refusal, zero writes; exchange with nothing to clear and no prior resolution (no staged evidence, no baseline, no invalidation, no unresolved disposition) -> `no_legacy_evidence` (exit 64, zero writes); already-resolved exchange with nothing left to clear -> idempotent success exit 0 with resolution counts and zero writes. `--force` only skips confirmation; `--dry-run` writes nothing.

### W11 — Total ordered status classification

Status surfaces (`exchange_sync_status` view plus typed readers, `degenbot pool status`, `degenbot database status --json`, text and JSON) expose a deterministic `discovery_state` classification for every configured exchange, computed from the independent stored facts (legacy state, stored baseline verification/invalidation, resolution, claim, scanned triple) with no RPC. First matching row wins:

| Precedence | Condition | `discovery_state` (exact JSON spelling) | Text discovery line |
|---|---|---|---|
| 1 | baseline present and durably invalidated | `legacy_baseline_invalidated` | `legacy_baseline_invalidated (legacy baseline at block N invalidated; run degenbot pool adopt-legacy --resnapshot-unresolved)` |
| 2 | unadopted staged legacy evidence / unresolved step-25 disposition / missing-or-untranslatable marker, no valid baseline | `legacy_adoption_required` | `legacy_adoption_required (legacy evidence staged; run degenbot pool adopt-legacy or --resnapshot-unresolved)` |
| 3 | verified legacy baseline AND non-null scanned triple | `baseline_scanned` | `legacy baseline at block N; scanned through M (origin, from genesis: yes\|no)` |
| 4 | verified legacy baseline, NULL scanned triple, independent genesis claim = 1 | `claim_baseline` | `legacy baseline at block N; from genesis: yes; scan frontier unavailable (claim retained)` |
| 5 | verified legacy baseline, NULL scanned triple, genesis claim = 0 | `baseline_only` | `legacy baseline at block N; from genesis: no; scan frontier unavailable (baseline retained)` |
| 6 | durable resolution recorded, no valid/invalidated baseline and no blocking legacy state | `resolved_by_resnapshot` | `resolved_by_resnapshot (forward scan may proceed; not genesis coverage)` |
| 7 | present row, non-null scanned triple | `scanned` | `scanned through M (origin, from genesis: yes\|no)` |
| 8 | present row, NULL scanned triple, genesis claim = 1 | `claim_only` | `from genesis: yes; scan frontier unavailable (claim retained)` |
| 9 | present row, NULL scanned triple, genesis claim = 0 | `frontier_unavailable` | `from genesis: no; scan frontier unavailable` |
| 10 | absent row and no legacy state | `never_scanned` | `never scanned` |

Precedence rules made explicit:

- Blocking legacy states (`legacy_baseline_invalidated`, `legacy_adoption_required`) outrank every baseline, resolution, and frontier classification — an exchange that refuses coordination is never presented as scanned or complete, even if an independent frontier exists.
- All legacy/baseline/resolution classifications (rows 1–6) outrank `frontier_unavailable`. `frontier_unavailable` ranks above only `never_scanned` and requires a present discovery row with genesis claim 0, a NULL scanned triple, and no legacy/resolution state. A baseline with a NULL scanned triple is `baseline_only` or `claim_baseline`, never `frontier_unavailable`; a resolved exchange with a preserved NULL frontier is `resolved_by_resnapshot`, never `frontier_unavailable`.
- `resolved_by_resnapshot` outranks the independent frontier classifications so the durable resolution disposition remains observable even when an independent scanned frontier or claim was preserved; the independent discovery fields report the true frontier/claim.
- `baseline_scanned` outranks `claim_baseline`/`baseline_only`: a non-null scanned triple selects `baseline_scanned` regardless of the independent genesis claim. Among NULL-triple baseline states, genesis claim 1 selects `claim_baseline`, else `baseline_only`.
- Existing classification behavior without any legacy/baseline/resolution state is unchanged: `scanned` > `claim_only` > `frontier_unavailable` > `never_scanned`.

Independent discovery/legacy fields are always exposed alongside `discovery_state` (exact JSON keys): `discovery_state`, `discovery_state_present`, `discovery_from_genesis`, `discovery_scanned`, `discovery_scanned_block`, `discovery_scanned_hash`, `discovery_origin`, `legacy_baseline_block`, `legacy_baseline_hash`, `legacy_baseline_source`, `legacy_baseline_verification`, `legacy_baseline_invalidated`, `legacy_adoption_required`, `resolved_by_resnapshot`, `baseline_covered`. `discovery_from_genesis` is true only from the independent genesis claim — never from a baseline; `discovery_scanned`/block/hash/origin report the real frontier independently. `legacy_baseline_block`/`legacy_baseline_hash` are null when no baseline; `legacy_baseline_source` is the provenance enum or null; `legacy_baseline_verification` is the stored six-value verification result (only `verified` at baseline creation; `mismatch` recorded on invalidation) or null when no baseline; the four flags are booleans. `baseline_covered` is the ADR-120 stored forward-complete predicate and is false for rows 1–2.

**Read-only status semantics (no RPC).** `degenbot pool status` and `degenbot database status --json` issue no RPC and have no resolved target/head. For them, "verified legacy baseline" in rows 3–5 means the durable baseline's stored `legacy_baseline_verification = verified` and not durably invalidated; and `baseline_covered` is the stored forward-completeness fact of ADR-120 R3 evaluated from durable rows only (stored verified, not invalidated, `B > family lookback` from local family configuration, stored non-null scan frontier with no stored scan gap/exclusion, no blocking legacy state). Status does not assert target/head reach and does not claim a live canonical re-verification; a coordinator/run pass performs the live verification and target/head reach check (ADR-120 R3/R5).

Contract tests derive from this table: every row, precedence collisions (legacy state + scanned frontier; baseline + scanned; baseline + claim; baseline-only; resolved + preserved frontier; `frontier_unavailable` against each legacy state), exact JSON spellings, and text labels.

## Acceptance examples

These examples are the testable contract for the downstream cards. Each is
stated as setup → stimulus → required outcome at the coordinator interface,
with fake adapters standing in for chain reads.

1. **Event before the snapshot.** Pool snapshotted at block `100` (coverage =
   end of `100`). Catch-up to `120` delivers events at `(99, 5)` and
   `(100, 7)`. Outcome: neither is applied — both are already reflected in
   the snapshot state — and coverage advances to `120`.
2. **Event after the snapshot, delivered twice.** The same pool receives an
   event at `(101, 3)`, then the identical event again after coverage passes
   `101`. Outcome: the transition applies exactly once; the duplicate
   changes no pool state and no cursor.
3. **No-event coverage advancement.** A pool snapshotted at `100` has no
   events in `(100, 120]`. Outcome: synced-through advances to
   `(120, canonical_hash(120))`, its last-event position is unchanged, and
   it counts toward completeness for target `120`.
4. **Pruning during a batch.** A batch pinned at `100` fails reading the
   third of five pools: the node reports missing historical state.
   Outcome: no pool of the batch is committed and no cursor moves;
   previously committed batches are byte-identical; the same five identities
   retry at a fresh pin (say `115`) and commit there. No exchange restart.
5. **Crash recovery.** The process dies after a snapshot commits at `100`
   but before catch-up, and in a second run mid-catch-up-chunk. Outcome:
   restart resumes from the per-pool cursors; the interrupted chunk is
   wholly absent (atomic rollback); events in `(100, target]` apply exactly
   once; no committed pool is re-snapshotted or rescanned from genesis.
6. **Reorg.** A pool's synced-through is `(100, hashA)`; the canonical hash
   at `100` becomes `hashB` and the branch containing `hashA` is orphaned.
   Outcome: the pool becomes `ResnapshotRequired`, no orphaned-branch event
   is applied as canonical coverage, and a fresh resnapshot restores it to
   `Ready`; a sibling pool whose coordinates are ancestors of the new
   canonical head is untouched. Separately: if a batch's pin hash changes
   before commit, the whole batch aborts uncommitted. Separately again, when
   the reorg *lowers* the head — a pool's coordinate is at `150` and the new
   canonical head is `120` — that pool is marked `ResnapshotRequired` from
   the coordinate's block number alone, before any `canonical_hash_at(150)`
   call; an adapter that raises "unknown block" for `150` must never be
   consulted, and the pass must recover rather than abort.
7. **New pool discovery, creating carve-out.** An `Initialize` at `110`
   discovers a pool this coordinator has not registered — no cursor row, no
   family row. Outcome: the creating event IS applied; its family row, its
   `Pending` cursor and its receipt commit in one transaction (the
   registration door would refuse a cursor with no family row behind it), and
   the position is sequenced at most once even if the scan delivers it twice.
   The pool then enters `Pending` with derived completeness immediately
   false; it is snapshotted by a later batch (say a pin at `120`) and only
   then catches up and becomes ready. A non-creating event naming an already
   registered pending pool is still discarded (example 8), and a discovery
   event that was itself discarded or skipped creates nothing.
8. **Pending-pool discard is safe only in sequence.** A non-creating event
   for a `Pending` pool at `105` is discarded during catch-up to `110`.
   Outcome: the pool's next snapshot pin is `>= 110` — chosen after the
   discard in the serialized order and bounded below by both the catch-up head
   and the guard the discard raised — so the snapshot includes the event's
   effect and no transition is lost. A coordinator trace in which the pin
   predates a discard for the same pool is a test failure.
9. **Derived completeness with mixed heights.** Target `120`; pool A is
   snapshotted at `100` and caught up to `120`, pool B snapshotted at `115`
   and caught up to `120`, no pending pools. Outcome: complete, despite the
   mixed snapshot heights. With B only at `115` the same registry is
   incomplete, and advancing B through a no-event range to `120` completes
   it — no exchange stamp is ever written.
10. **Duplicate inside one scan.** During a single catch-up pass to `120`,
    the shared scan returns the same event `(105, 2)` twice — a page
    boundary repeats it. Outcome: applied once; the second delivery finds its
    receipt and changes no pool state and no cursor, and the trace records it
    as a duplicate.
11. **Duplicate across restart.** Coverage is `120` and the receipt for
    `(105, 2)` is inside the retention horizon. The process restarts and the
    node re-delivers `(105, 2)`. Outcome: classified duplicate from the
    persisted receipt and skipped; no resnapshot demanded. A store that lost
    receipts here would misread every post-restart redelivery as a late
    arrival — the failure the durable window exists to prevent.
12. **Late arrival inside the horizon.** Coverage is `300`, the horizon is
    `4096`, and the pool holds no receipt for `(120, 4)` even though the
    position is inside the horizon. The event is delivered. Outcome: genuine
    late arrival — the pool moves to `ResnapshotRequired` with no family
    effect applied, and the trace names the missing receipt.
13. **Receipt pruned beyond the horizon.** The pool was snapshotted at
    `100` and coverage has advanced to `9000`, so receipts below `4904` were
    pruned on the same advances that passed them. A redelivery of
    `(2000, 4)` — above the snapshot pin, older than the horizon — arrives.
    Outcome: unverifiable — treated as a duplicate skip with its own distinct
    trace entry naming the position as beyond the retention horizon; the pool
    does not resnapshot, and its coverage and family state are unchanged. A
    delivery at `(90, 4)` instead would be covered by the snapshot pin and
    skipped on that ground.
14. **Lower-pin resnapshot clears an orphaned receipt.** A pool carries a
    snapshot at `150` and a receipt for `(130, 7)` earned on a branch a reorg
    orphaned; the canonical height at the replaced block moved down, so it is
    marked `ResnapshotRequired` and resnapshotted at the **lower** pin `120`.
    Outcome: the marking deleted every receipt for the subject (not only those
    at or below a pin), the lower pin is accepted rather than refused, and
    coverage restarts at end-of-`120`. The canonical branch's `(130, 7)` event
    now postdates that coverage and applies exactly once — the orphaned
    branch's receipt never suppresses it, and no receipt from the old branch
    survives to classify anything.
15. **An unverified head aborts the chunk and invalidates nothing.** A
    catch-up pass selects head `200` and sequences two events, but
    `canonical_hash_at(200)` errors (or returns a hash other than the head's).
    Outcome: nothing is written and nothing is invalidated — no pool is marked
    `ResnapshotRequired`, no receipt is deleted, no cursor moves — the step
    reports the head as unverified, and pool state, receipt set and
    synced-through are byte-identical to their pre-chunk values. The next
    pass's stored-coordinate scan marks only pools whose own coordinates are
    actually noncanonical. Where a write *is* refused after sequencing (a
    family write error), the family effects, receipts and coverage advance
    roll back together.
16. **The discard guard dies with its branch and its snapshot.** A discard at
    `105` recorded a guard; the next snapshot for that pool commits at `120`.
    Outcome: the commit removed the guard, so a later pass pinning at `118`
    is not refused by a bound the committed snapshot already satisfied. In a
    second run the same guard is raised and then a rewind lowers the head;
    the above-head scan clears the guard with the branch, so no stale bound
    refuses the next valid pin. A guard raised by a *later* discard still
    bounds the next pin.

## Consequences

- **Pruned-node bootstrap terminates.** Pins are taken fresh per batch inside
  the pruning window, and failure retries are scoped to the in-flight batch;
  a multi-day bootstrap no longer depends on multi-day-old state.
- **Resume is per-pool.** Cursors are durable evidence: crash, pruning, and
  reorg recovery touch only the pools whose evidence actually broke.
- **Creating events are the one exception to "pending pools take no events".**
  A discovery that creates an unregistered subject is applied with its family
  row, cursor and receipt in one transaction (D6); every other event naming a
  pending pool is still discarded and bounded by a guard that expires with its
  branch and its snapshot (D4).
- **Idempotency is evidence with a horizon.** The duplicate/late-arrival
  distinction survives restart, but only inside the retention window; beyond
  it a late event is unverifiable and skipped (D4). That is a bounded
  guarantee and must be read as one — widening the horizon is an ADR-level
  change, and an operator who needs an unbounded guarantee needs the journal
  this record defers (D11).
- **One sequencing point to reason about — and to keep fast.** The
  coordinator serializes catch-up and snapshotting per exchange; that
  serialization is the price of the D5 race-freedom argument, and its
  throughput cost is measured, not assumed away (D11).
- **Mixed heights become a reporting obligation.** Operators and surfaces
  (CLI/Python) must present `incomplete` (including pending and
  missing-cursor subjects), `missing_cursor`, minimum coverage, and the current
  pin derived from per-pool rows; showing one exchange stamp would misstate the
  registry this contract creates.
- **Legacy fixed-pin rows are a migration, not an assumption.** Rows written
  under the old exchange pin carry no per-pool cursors; classifying them
  (catch-up vs. resnapshot) is the migration card's explicit, dry-runnable
  work. This ADR neither backfills them nor licenses treating the old stamp
  as cursor evidence.
- **Retirement follows the code cutover.** When the coordinator and adapters
  land, the fixed-pin bootstrap path and its tripwires are deleted per
  ADR-087 rather than kept as a parallel spelling.
