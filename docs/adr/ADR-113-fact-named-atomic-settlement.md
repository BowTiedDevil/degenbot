# ADR-113: Registration standings settle by named facts — a private store, one acquisition per fact

**Status: accepted (implemented).** (2026-12-02; ergo card `KXCJCC`, the second
slice of the registration-ledger architecture work.) Refines the registration
outcome ledger ADR-077 established: the refusal vocabulary, the bounded outcome
tags, and the standings it settles are unchanged; what changes is who may write
them and what a write is called.

## Context

ADR-077 gave the registration pipeline one closed refusal vocabulary and moved
the eligibility gate core-side. The standings that vocabulary settles live in one
shared ledger: one `PoolStanding` per `PreBuildIdentity` (verified, or
unregistrable with the refusal that said so) and one `PathStanding` per hop
signature (registered, or rejected with the denial class that said so). One
store, one answer per key — the shape was right.

What that store exported was not. Three production writers reached the standings
through a generic mutable door, `RegistrationLedgerHandle::with(|ledger| ...)`,
over a bare `RegistrationLedger` that was itself re-exported from `bot_core`
and offered raw storage operations — `settle_pool`, `settle_path`,
`supersede_pool`, `supersede_path`, and four `memoize_*` helpers. Every one
of those names describes storage mechanics; none names the fact being recorded.
Four defects followed from that shape, and each one is the same defect seen from
a different seat.

**The transition policy lived at the call sites.** "A completed verify lifecycle
displaces a settled stable refusal" was a caller matching `Err(conflict)` and
then calling `supersede_pool`. "A capability refusal displaces a verification"
was a second caller, in crawl admission, doing the same thing with a different
record. "A completed registration displaces a settled deny" was a third. Three
policies, three spellings, and each one was only reachable through a call path —
nothing at the store could pin it, so nothing but review kept the three
consistent.

**A two-acquisition window could lose a standing.** The read (a `settle` that
answered a conflict) and the write (a following `supersede`) were separate
acquisitions of the same lock. Nothing in the API forbade another seat settling
that key in between, and the interleaved read-modify-write is precisely the shape
concurrency turns into a silently wrong answer. The store's own doctrine — "the
caller owns the resolution" — licensed it.

**The caller decided evidence.** Whether a contradicting fact displaces the
settled one is a property of the FACTS: the engine's path registry holding a
signature, a verify lifecycle completing over a registered pool, a static
composition fact proving no path through a pool can ever register. It is never a
property of the caller's position in the pipeline. An exported mutable store made
it a property of whoever held the guard.

**Mutability leaked past the closed vocabulary.** The vocabulary was a closed
type; the store was a public, writable map behind a generic door. A consumer
could hold the guard and write a standing no fact had established.

## Decision

**D1 — A named fact is the only write.** The public handle exposes the current
read projections (`pool_standing`, `pool_verified`, `verified_pool_count`,
`unregistrable_record`, `path_standing`, `path_registered`,
`path_rejected`), the eligibility gate (`admit_path`), and five
fact-named operations:

| Operation | The fact it records |
| --- | --- |
| `record_stable_build_refusal(key, record)` | No candidate path through this pool can build (a stable `BuildRefusal`) |
| `record_capability_refusal(key, record)` | No candidate path through this pool can ever compose |
| `record_completed_verification(key)` | The verify lifecycle completed over a registered pool |
| `record_completed_registration(hop_sig)` | The engine's registry holds this signature |
| `record_route_capability_rejection(hop_sig)` | The constructed candidate's whole-route shape is permanently uncomposable |

A `PathStanding::Rejected` records its `PathDenial` — `Policy` for the
strategy pre-filter's deny, `RouteCapability` for the whole-route refusal — at
the first denial, and the gate replays that class on every re-sighting. The two
classes fold through different arms (a counted engine rejection, a bounded
counted skip), so one stable refusal is classified the same way by the producer
and by the replay; the standing holds the class, never the first sighting's
rendering.

The eligibility gate's policy deny is the sixth standing transition and stays
inside the gate that evaluated the policy: the strategy submits its verdict as
data, and a memoized deny must never re-run the predicate.

**D2 — `Settlement<S>` is the answer.** A fact answers `Settled` (the key was
empty and now holds this fact), `AlreadySettled` (the same fact already governs,
so the first record stands — a repeated stable refusal cannot rewrite the first
one, and no report claims a displacement that did not happen), or
`Displaced(S)` carrying the standing the fact's evidence outranked. A
contradiction the fact does NOT outrank is not a settlement at all: it stays a
typed `PoolStandingConflict` / `PathStandingConflict` error, which changes
nothing. Both error types are public handle surface, re-exported from `bot_core`
beside `Settlement`: a caller that receives one must be able to name it, so the
fact operations' `Result` is as public as the `Settlement` they answer.

**D3 — Evidence, written once per fact.** The supersession rule is a property of
the pair, and each operation encodes its own:

| Fact | Against the contradicting standing | Against the same fact |
| --- | --- | --- |
| Completed verification | Displaces any settled `Unregistrable` — a stable build refusal or a capability refusal (the lifecycle ran over a registered pool, so the negative memo was stale) | `AlreadySettled` |
| Capability refusal | Displaces a verification (composition and verification answer different questions; a static refusal says nothing about the lifecycle, and the lifecycle says nothing about composition) | `AlreadySettled` |
| Completed registration | Displaces a path deny (the engine holds the signature whatever a policy settled first) | `AlreadySettled` |
| Stable build refusal | Typed conflict, standing unchanged (a verified pool is a registered pool, so its construction is get-or-register and cannot refuse stably — a settled verified standing here is state corruption, not a skip) | `AlreadySettled` |
| Route-capability rejection | Typed conflict, registration retained (the route fact is not evidence against a path the engine holds) | `AlreadySettled` |

The two denial classes are different facts about one signature and neither is
evidence against the other, so the first denial's class stands whichever class
arrives second.

Every rule names both sides of the pair explicitly, and the two answers
together make every reachable outcome total: a first application settles, a
repeat answers `AlreadySettled`, three facts displace a contradicting standing,
and two answer a typed conflict without changing anything.

**Priced, not taken: independent latches per fact.** Because the two facts
displace each other's standing, a capability-refused `Verified` pool and a
verified `Unregistrable` pool are both writable, which reads as oscillation.
That flap is unreachable today: a family-level capability refusal settles only
for the families whose settlement declaration denies `compose` (Solidly stable,
Balancer, Curve stableswap, `LfjBinned`), while the verify lifecycle runs only
over a concentrated-liquidity key (V3/V4), so no key can hold both facts.
Splitting verification and compose capability into independent latches is
therefore not taken now; reopen the decision if V3/V4 gains a permanent compose
refusal or verification expands to reserve-pair families.

**D4 — Private mutable storage.** `RegistrationLedger` is `pub(crate)`; its
`with` door and every raw settle/supersede operation are deleted; the bare store
is no longer exported from `bot_core`. The only ways to write a standing are the
five facts on `RegistrationLedgerHandle`. Each fact reaches the map in ONE
acquisition of the store's lock, so a read-then-write window cannot be
interleaved — the former two-acquisition race is unrepresentable rather than
unlikely. No compatibility layer, no feature flag, no test-only mutable
backdoor: deletion is the retirement (ADR-087).

**D5 — Reporting follows the displacement, outside the lock.** A fact that
displaces a standing emits its WARN report after the guard is released, so
reporting can never hold another capability out of the standings. The report
names the key and the displaced standing; a repeat reports nothing. The route
capability rejection's contradiction is the exception, and it is the caller's:
the typed `PathStandingConflict` rides back to crawl admission, which reports it
where it asked — the same warning behavior the pre-cutover path had.

**D6 — One identity door.** `pool_memo_key` moves from the store to
`PreBuildIdentity`, the type it constructs. A key constructor on the ledger made
the store a namespace for a value the store does not own; the ledger forwards
nothing.

## Consequences

- The transition policy is testable where it lives. Each of the five facts has a
  named acceptance test for its cross-kind rule, one test pins every fact's
  repeat, and the concurrent-seat test races two facts over one key from eight
  threads and asserts exactly one `Settled`, no same-kind `Displaced`, and one
  coherent final standing.
- Callers shrank. Crawl admission's build, capability, eligibility, and register
  stages and the verify lifecycle's completed-pool writer each call one fact and
  report nothing themselves; the three hand-rolled settle-or-supersede blocks
  are gone.
- The standings stay one truth with one owner. No consumer can hold a writable
  borrow, so a second table cannot be forked from the guard.
- The read projections clone out of the lock. A caller reads a standing value,
  never a reference into the store, which is what lets the store stay private.
- Cost: a fact's evidence lives with the fact, so adding a new registration fact
  means adding an operation and its rule rather than a call-site match. That is
  the trade the ADR buys: one place to read instead of n call sites to audit.

## Alternatives considered

- **Keep the generic mutable store and document the policy.** Rejected: the two
  policies that matter are evidence-specific, and documentation does not make the
  two-acquisition window unrepresentable. A doc comment also cannot fail a build
  when a fourth caller invents a fifth spelling.
- **A `settle_or_supersede` helper beside the raw operations.** Rejected: it
  moves the choice rather than removing it. The caller still selects between two
  doors by deciding which fact it is holding, and the raw doors remain for the
  next caller to use instead.
- **A typestate handle per standing.** Rejected as a different slice's work: the
  value the ADR needs is "the fact names its own arbitration", not a type-level
  proof that a caller holds the right standing. A typestate would widen the
  surface the caller must thread without changing the transition rules.
- **Move the standings into the state lock.** Rejected: the crawl's synchronous
  stages read the standings and the async verify lifecycle writes them after its
  own work — one lock for both would couple a pool's verify duty to every state
  reader's latency.
- **Keep `RegistrationLedger` public for the read projections.** Rejected: a
  public store type is a public mutation door in waiting, and the projections read
  identically through the handle (one clone more, one lock acquisition already
  taken).

## Evidence

Acceptance tests in `bot_core/registration_ledger.rs`:
`verify_completed_displaces_stable_refusal_and_reports_once`,
`stable_build_refusal_against_verified_pool_is_contradiction`,
`capability_refusal_against_verified_pool_displaces_and_reports`,
`completed_registration_displaces_rejected_path_and_reports`,
`route_capability_refusal_on_registered_path_retains_registration`,
`each_repeated_fact_is_already_settled_and_reports_nothing`,
`a_first_path_denial_keeps_its_class_against_a_different_one`, and
`concurrent_fact_transitions_leave_one_coherent_standing`. Displaced-standing
reports are counted by a WARN capture layer, so "reported once" is measured
rather than described. Ported producer tests — the eligibility gate, path dedup,
crawl admission's memoized-refusal/bounded-skip/capability arms, the verify
lifecycle's completed-pool fact, and the crawl unit parity suite — remain green
over the narrowed interface. `arb_engine/crawl/unit/tests.rs`'s
`a_resighted_route_capability_refusal_folds_the_same_bounded_skip`,
`a_resighted_policy_deny_still_folds_a_counted_reject`,
`the_gate_replays_the_memo_cause_without_re_evaluating`, and
`a_registered_signature_still_outranks_a_memoized_deny` pin that the standing's
denial class is replayed rather than re-derived.
