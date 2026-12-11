# ADR-118: Release tags name semantics; compiler builds are derived records

Status: Accepted

## Context

Moving the vyper pin 0.5.0b2 → 0.5.0b3 with byte-identical contract source exposed a
conflation in ADR-101's change table: *"compiler or runtime-bytecode change → next
tag"* treats a toolchain event like a semantic change. The source, wire, and
capabilities of `cmd_executor.vy` are unchanged; a compiler bump must not force a new
on-chain `release_id()`, a new package, or gate repoints. Tagging every (source ×
compiler) pair would turn the release series into a build matrix and move the on-chain
identity — how a deployment selects its encoder and receipt decoder — on every compiler
bugfix.

An earlier draft of this ADR grew into a full certification program (embedded trust
anchors, revocation ledgers, bundle protocols, evidence formats). Adversarial review
never faulted the core distinction, while every seam of that program generated further
defects. This ADR records the decisions only.

## Decision

**D1 — Semantics name the release.** A release tag `cmd_executor/N` names the
transitive `.vy` source closure + manifest (call encoding, capabilities) + golden
calldata. It moves only on semantic change. `release_id()` stays `cmd_executor/2`.

**D2 — Builds are immutable derivations.** A build is keyed `(release, toolchain
identity)`, where the toolchain identity is a canonical structured value hashed as the
build key: exact Python implementation and version, Vyper long version, normalized
effective codegen settings, and hashes of the resolved bytecode-affecting distributions
(e.g. `cbor2`). Changing only a codegen flag changes the build key. Build records
append to the release ratchet's existing ledger; each record hash-pins the complete
Vyper artifact set — including `method_identifiers.json` — and the transitive source
closure. The solc-built `ExecutorV3Harness.json` stays package-owned, outside Vyper
build identity.

**D3 — One explicit designator.** Exactly one release→build designator selects the
operational build; the root toolchain pin must match the designated build's recorded
identity. All other build records are historical verification records: a recorded but
non-designated build is refused for operation unless deliberately configured. A
designation switch moves pin + designator + build-varying generated files (including
the three gas snapshots) in one atomic operation.

**D4 — Production binding verifies the actual baked runtime.** Bind/submission
verifies release/manifest metadata *and* the complete post-bake chain runtime:
expected runtime reconstructed as `bake(build, executor_address, owner,
constructor_set)` with full immutable coverage (owner, all four constructor
addresses, both executor-address-derived V4 delta slots), compared against
`eth_getCode` at the recorded address. Unknown runtime or absent record fails
closed before adapter construction or submission. The verified route must cover
**every** production construction path — `BoundCmdExecutor` *and* direct
`CmdExecutorBinding` construction (Python simulation context, batch-executor stage,
arbitrage binding) — either by routing them through the verified path or by
equivalent verification plus a mandatory final submission guard. ADR-101 D7 stands
unchanged: creation-input verification and one representative production-path
simulation per new deployment before submission is enabled. Raw external runtime
overrides (`EXECUTOR_RUNTIME` raw bytes, arbitrary paths) are explicitly outside
this ADR's certification guarantee.

**D5 — Candidate admission before append.** A staged build is compiled under its
recorded toolchain with the actual running identity asserted (no root substitution);
its artifacts must reproduce; and the existing suites must pass on the candidate —
metadata/manifest agreement, golden calldata, strict two-word receipt decoding,
representative execution. Only then do descriptor + artifacts + index append,
atomically. Probes: deletion, descriptor-identity tamper, regeneration-after-deletion,
unknown-build refusal at the production path, recorded-but-non-designated refusal at
the production path, and deliberate-configuration acceptance — the last two exercised
across the b2→b3 designation switch.

**D6 — Preservation.** Existing release-package schema is preserved; the b2
artifacts gain an explicit grandfathered alias (identical paths, identical hashes);
package/build ownership is disjoint; enforcement is append-only over packages,
builds, and build descriptors.

## Consequences

- A compiler pin move appends a build record and flips the designator. It never cuts
  a release tag. A source, wire, or capability change cuts the next tag.
- ADR-101's change-table row is amended accordingly. That amendment is applied in the
  same ratification operation as this ADR's status change — until then ADR-101's
  header note carries the amendment advisory-ly and its table stays as accepted.
- New enforcement is required at the production binding: today
  `BoundCmdExecutor::bind`/`discover` check manifest metadata only,
  `deployment()` trusts chain-held code without a hash comparison, and several
  production paths construct `CmdExecutorBinding` directly.
- Operational eligibility is explicit current designation, not certifiability: a
  recorded build proves what bytes existed; only the designated (or deliberately
  configured) build is used for operation. There is no revocation subsystem.
- Implementation surface: `scripts/executor_release_ratchet.py` (builds ledger +
  probes), `tests/foundry_executor/build_artifacts.py` (toolchain-aware
  compile-vs-use + candidate admission), a small designator + resolver with
  migration of hardcoded `releases/v2` consumers (or explicit historical-only
  classification), the production runtime-hash binding across
  `BoundCmdExecutor` and direct `CmdExecutorBinding` construction
  (`shells/degenbot-python/src/simulation/context.rs`,
  `engine/degenbot-batch-executor/src/stage.rs`,
  `engine/degenbot-arbitrage/src/cmd_executor.rs`) with end-to-end refusal tests
  through those constructors, migration or explicit retirement of the tier3-oracle
  authoritative verifier (`build-tier3-executor-harness.sh`,
  `verify-tier3-executor-artifact.sh`, the just recipe, its CI job) —
  parameterized by the designated build or replaced by the Foundry-side admission,
  with an isolated historical b2 verification path preserved and full artifact
  comparison including `method_identifiers.json` — the grandfathered b2 record,
  and a b3 candidate carrying the pin move.
