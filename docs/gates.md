# Hook gates and maintained baselines

This page documents the gates a person maintains: the **git hooks** declared in
`scripts/gates.toml` (each with its one CI coverage form) and the
**maintained baselines** — a ratchet's census, a catalog, a pinned surface —
that a green run certifies and a change must keep true. A ratchet is a gate that
fails on *new* occurrences of a defect class while grandfathering the existing
ones in a census, so the count can only shrink. The capability-home gates are
decided by [ADR-084](adr/ADR-084-capability-homes.md).

It is deliberately not an index of the ordinary test suite. Behavioural, parity,
measurement and release-verification tests carry their intent beside the code
they exercise, and the command contract below is their register; listing them
here would turn every test rename into a docs edit and still lag the tree. What
belongs here is what a green run cannot say for itself: a hook's trigger and
scope, a census whose rows a person edits, a catalog whose prose only a person
can write, and the repair each red path names. A hook with no heading on this
page fails `just gates-check` ([The gate registry](#the-gate-registry)).

The command contract: `just test` is the default development gate, `just
pre-push` the local push verdict, `just test-rust` the canonical cargo and
doc-test gate, and CI the remote full-matrix verdict. The focused `check-*`
aliases are diagnostics over the same bodies, never additional mandatory
executions. Each entry below names the failure class it prevents (with the
incident where known), where the gate body lives, where its census/data file
lives, how to add an entry, and how to run it locally.

Nine ratchets, plus three gates that are deliberately not ratchets: comment
hygiene carried a census and now fails outright, the publication plan's check has
no census to extend, and the environment-surface scan (section 8) enumerates its
sanctions beside the scanner that applies them. A finding in any of them is an
edit to the code or the manifests, never a row.

| Ratchet | Gate body | Census / data | Local command |
| --- | --- | --- | --- |
| Comment hygiene | `scripts/hooks/comment-hygiene.sh` | none — zero tolerance, no census and no waiver | `just lint-comment-hygiene` |
| Config-derived statics | `rust/crates/facade/degenbot/tests/architecture_gates.rs::config_derived_statics_are_classified` | `rust/crates/facade/degenbot/tests/config_derived_statics_census.txt` | `just check-config-derived-statics` |
| Worker census | `rust/crates/foundation/degenbot-core/src/worker_census.rs` (spawn sites: `scripts/hooks/worker_census_spawn_gate.py`; live counts: `pubsub_runtime.rs`) | `scripts/hooks/worker-census-spawn-inventory.txt` + `REGISTERED_RESOURCE_IDS` + the `register(...)` call sites themselves | `just check-worker-census-spawn` |
| Stub drift | `prek.toml` `stub-drift-staged` -> `just gen-stubs --check`; `tests/ffi/test_ffi_stub_drift.py` (compile-coupled test carries the `stub_drift` marker; runs once as the CI `stub-drift` job) | the committed `src/degenbot/_ffi/*.pyi` tree | `just lint-stub-drift` |
| pytest noise gate | `scripts/pytest_noise_gate.sh` | the `signatures` array in that script | `just test-python-noise-gate` |
| Capability catalog | `rust/crates/facade/degenbot/tests/architecture_gates.rs::capability_catalog_covers_every_public_crate` | `docs/capabilities.md` (the catalog itself) | `just check-capability-catalog` |
| Dependency charter | `rust/crates/facade/degenbot/tests/architecture_gates.rs::dependency_charter_is_respected` | `rust/crates/facade/degenbot/tests/dependency_charter.txt` | `just check-dependency-charter` |
| Pools root surface | `rust/crates/facade/degenbot/tests/architecture_gates.rs::pools_root_surface_is_pinned` | `rust/crates/facade/degenbot/tests/pools_root_surface_census.txt` plus the `POOLS_ROOT_PUB_ITEMS` pin | the workspace suite (`just test-rust-nextest -p degenbot`) |
| Pools and solve doors | `rust/crates/facade/degenbot/tests/architecture_gates.rs::consumer_paths_cross_only_the_door` (the authored door table) | `rust/crates/facade/degenbot/tests/pools_deep_path_allowlist.txt`; the solve and engine doors carry no census | the workspace suite (`just test-rust-nextest -p degenbot`) |
| Publication plan check | `scripts/publication_plan.py --check` | none — the withheld population is empty, so a withheld member is a manifest repair and not a row | `just check-publication-plan` |
| Tool catalog | `scripts/tool_catalog_check.py` | `rust/tools/README.md` (the living catalog itself) | `just check-tool-catalog` |
| Environment surface | `scripts/env_surface.py` (adapters: `degenbot-config`'s `no_stray_env_reads` and `schema_completeness`; pytest: `tests/test_env_surface.py`) | none — the allowlist lives beside the scanner, and the key inventory is swept from the tree | `python3 scripts/env_surface.py reads`; the adapters run under `just test-rust-affected` / `just test-rust` |

### The gate registry

`scripts/gates.toml` declares every git hook exactly once: its id, stage, entry
command, file trigger and flags, and the facts its identity needs beyond the
wiring line. `prek.toml` stays the file git loads, but its hook lines are
rendered from the registry by `just gates-regen`. The prose above a hook line
stays in `prek.toml`, beside the gate it explains — only the facts are
generated.

Every hook is mandatory: there is no local-only waiver, so each entry also
states

| Field | Meaning |
| --- | --- |
| `scope` | The population judged. `index` is the staged file list prek passes (and `pass_filenames` is then true), `staged` is the commit's own content the gate derives for itself, `tree` is any wider population — the working tree, the workspace, or the outgoing push range |
| `data` | The repo-relative files the gate reconciles — a census, a catalog, a config. Each must exist; an empty list is stated, never implied |
| `docs` | The heading on this page that documents the gate's failure class (the registry section for a wiring or format gate) |
| `probe` | The pytest node ids that keep the gate honest. Each must name a test function the committed tree defines, checked by import-free `ast` — `gates-check` never collects or runs pytest |
| `ci_job` + one form | Exactly one CI coverage declaration (below) |

The four CI coverage forms are the whole contract, and presence in `ci.yml` is
never sufficient — the registry checks that the workflow and the justfile
actually support the claim:

- `ci_entry` + `ci_relation = "direct"` — the job invokes the hook's entry
  verbatim, whether that entry is a script or a recipe.
- `ci_entry` + `ci_relation = "contains"` — the job runs `ci_entry`, and the
  `just` invocation graph over `just --dump` (declared dependencies plus
  `just <recipe>` calls in the recipe body) reaches the hook's entry recipe,
  carrying its arguments. A recipe named only in prose is not a call.
- `ci_entry` + `ci_relation = "equivalent"` + `ci_equivalent_probe` — the job
  runs a parallel whole-tree or range implementation, and the named test pins
  the two as one verdict at two populations.
- `ci_probe` — a committed-tree pytest node is the CI execution. The registry
  proves the node exists; `tests/test_gate_registry.py` proves the default
  pytest selection really runs it (under `testpaths`, without a deselected
  marker).

**The retirement-tripwire ratchet's surface is code and tests.** `docs/` is out of
scope (ADR-087's D4 amendment): a Markdown revival ban — "must not reappear", "do not
revive" — is a review-owned verdict, because the ban and a design note arguing about
the same words share one paragraph shape, and no detector separates them without
reading intent. The retained signatures are the unambiguous code/test tombstones
(absence assertions, retired-name source greps, revival-named collections asserted
empty), each with a red fixture in `tests/test_tripwire_ratchet.py`. `docs/` leaving
the surface is pinned there too: a docs-only tree has no surface and the scan fails
closed on it rather than reporting a green it never examined.

`scripts/hooks/ci-parity.sh` keeps the other half: every `ci.yml` job has a
manifest line (`scripts/hooks/ci-parity-manifest.txt`, `job|kind|notes`), so
the hook-less jobs and the jobs whose local reproduction spans several recipes
stay accounted for, and the tools those recipes need are provisioned. A hook's
own coverage is not restated there — the registry owns it.

- **Add a hook.** Append a `[[gate]]` block, grouped by stage, then run
  `just gates-regen` and write its rationale comment in `prek.toml`. The
  registry validates before it renders: a duplicate id, an unknown stage, a
  `just` recipe the justfile does not define, a script path that does not exist,
  gates out of stage order, a scope that disagrees with `pass_filenames`, a
  missing `data` path, `docs` heading or `probe` test, and a CI coverage claim
  the workflow or invocation graph does not support all fail with the reason
  named.
- **Retire a hook.** Delete the block and run `just gates-regen`; the line and
  the prose it owned go with it ([ADR-087](adr/ADR-087-deletion-is-the-retirement.md)
  — no waiver, no tombstone). A stage's `# --- <stage> ---` separator and the
  comment block under it belong to the stage, not to the first hook that follows
  them, so retiring that hook leaves the stage header and intro in place.
- **Never hand-edit a hook line.** `just gates-check` regenerates and diffs, and
  the `gate-registry` pre-commit hook runs it, so a hand-edited line cannot
  outlive its commit. The commands differ in exactly one case, deliberately: a
  hook line the registry does not declare is drift `gates-check` refuses and
  `gates-regen` retires. Prose that neither a hook nor a stage owns — after the
  last hook line, or as a stage intro whose stage declares no gate — fails both
  commands, because the renderer never guesses which gate an orphan explains.
  Every hook line is emitted on one line; the renderer guarantees that shape and
  a test pins it.

The decision, its rejected alternatives and the remaining migration phases are
[ADR-102](adr/ADR-102-gate-registry-with-generated-wiring.md).

### Repairing a red gate

Every gate's red path ends with a `fix:` line naming its repair, so a failure is
actionable without reading the detector. Where the data is derivable, that line
is a command; where the repair is an edit, it names the file and the rule.

| Gate | Repair |
| --- | --- |
| Comment hygiene | Strip the citation, the migration-work-item label, or the incident narration (docs/comments.md); there is no census and no waiver to add an exception to |
| Config-derived statics | Update `rust/crates/facade/degenbot/tests/config_derived_statics_census.txt` |
| Worker census | Register the worker at the spawn site through `degenbot-core`'s `worker_census`, or add a reviewed row to `scripts/hooks/worker-census-spawn-inventory.txt` |
| Stub drift | `just gen-stubs` |
| pytest noise gate | Fix the call site that sprays (the signatures live in `scripts/pytest_noise_gate.sh`) |
| Capability catalog | Add the crate to `docs/capabilities.md` |
| Dependency charter | Update `rust/crates/facade/degenbot/tests/dependency_charter.txt` |
| Pools root surface | Re-home the name behind a capability module, or bump `POOLS_ROOT_PUB_ITEMS` and the count in the census header in the change that reviews `tests/pools_root_surface_census.txt` |
| Pools and solve doors | Name the capability module (or the solve door item) instead of the module beneath it; then drop the allowlist row the repoint made stale |
| Publication plan check | `just bump-version <version>` for a lockstep drift; repair the named cycle, or the withheld member's dependency shape, in the manifests |
| Tool catalog | Add or repair the row in `rust/tools/README.md`, then re-run `just check-tool-catalog` |
| Environment surface | Route the read through `degenbot-config` (the schema key, or a resolver), or add an enumerated, justified entry to `PYTHON_ALLOWLIST` in `scripts/env_surface.py`; for a `DEGENBOT_*` inventory finding, declare the key in `SCHEMA` or classify it in `schema_completeness.rs`'s documented sets |
| Hex strip-then-decode | Read hex through `degenbot_core::hex_utils` (`strip_hex_prefix`, `decode_hex`, `parse_hex_body`, `parse_hex_digits`, `parse_hex_quantity`) instead of a hand-rolled strip in front of a tolerant decoder; a reader that must spell the shape gets a row, with its reason, in `scripts/hex-strip-decode-exceptions.txt` |
| Fact-minting fabricated default | Return the absence to the caller and let the registry door refuse instead of inventing a domain value; an honest default carries one `// fact-fallback: <why this is not a measurement>` line at the site, and a module at the boundary belongs in `scripts/hooks/fact-minting-zone.txt` with its reason |
| Valuation masked default | Propagate the valuation read's absence or error (Result, honored Option, typed refusal) instead of `unwrap_or*`; a saturating operation that is exact carries one `// valuation-saturating: <why>` line at the site, and a new valuation module belongs in `scripts/hooks/valuation-paths.txt` with its reason |
| Parity ledger | Reconcile `docs/architecture/rust-settlement-bot-parity.md` with the boot oracle |
| Executor release ratchet | `python3 scripts/executor_release_ratchet.py generate`, only while adding a release |
| Retirement-tripwire ratchet | Delete the artifact, or label it with the D2 marker naming the present code it watches (a Markdown revival ban is outside the scan — review owns it) |
| rustfmt / clippy / python lint | `just format`, `just lint-rust`, `just lint-python` |

### What each ratchet caught

A gate earns its place by the defect it caught that tests and review missed. A
row without a recorded catch is documentation consistency, not defect catching:
it survives by keeping its document true, or it is deleted (ADR-087).

| Ratchet | Recorded catch |
| --- | --- |
| Comment hygiene | 237 in-code tracker citations, none resolvable (2026-09-15 survey) |
| Config-derived statics | A process-once static freezing a snapshot of the config holder (the SERRGX seam audit) |
| Worker census | Two concurrent multi-thread tokio runtimes invisible to the census, the boot dump and the comm cross-check |
| Stub drift | A worker claimed a regeneration it had not run |
| pytest noise gate | Exception spray printed after the session ended while the exit code stayed 0 |
| Capability catalog | **None recorded** — keeps `docs/capabilities.md` complete; 24 of the last 200 commits touch it |
| Dependency charter | **None recorded** — keeps the charter list current; 2 of the last 200 commits touch it |
| Pools root surface | The tautological V2 reserve validator (`validate_v2_reserve` refused a value the type already bounds) left the surface in the change that retired it (census header) |
| Pools and solve doors | The stale direction caught the solve census's own seven rows — no external reference named any of them any more, because the tree reaches the door items directly — so the census retired and the solve door now reports bypasses without one |
| Tool catalog | **None recorded** — keeps `rust/tools/README.md` complete; 53 of the last 200 commits touch it |
| Fact-minting fabricated default | **None recorded** — the gate's first run found 29 sites in the zone and every one was honest (display placeholders, saturating conversions, pre-London zero base fees, poisoned-lock recovery), so each carries its reason at the site; the population is the boundary the fabricated-metadata, epoch-timestamp, default-decimals and zero-clock defects landed on |
| Valuation masked default | **None recorded** — the masked-value sweep landed the fixes before the gate; the gate's first run over the named valuation paths is clean (zero `unwrap_or` sites, one reasoned saturating operation), and its red fixtures pin the provider-read, wrapped `U256`, and pre-epoch clock defect shapes |
| Hex strip-then-decode | A test loader in `degenbot-submission` no census listed (`tests/builder_relay.rs`: a lowercase `0x` strip handed to `alloy::hex::decode`, which strips a second one), found on the gate's first run beside the eighteen census sites the same sweep closed (2026-12-08) |

The three unrecorded rows are the repository's highest-churn bookkeeping, and
the churn there is substance rather than ceremony: the last six commits touching
`rust/tools/README.md` changed one to three lines each — retiring an experiment,
recording a measurement, re-pointing a row's subject. A row states something
`cargo metadata` cannot: what the target is *for*. Generating the derived cells
(name, source link, lane) would leave the prose, which is the part a person
writes, so these rows keep their place and their gate. What a missing row costs
is one line, not a table.

---

## 1. Comment hygiene

**Failure class.** Dead work-tracker citations and gate-state narration in code
comments. The 2026-09-15 tech-debt survey found 237 in-code tracker
citations, zero resolvable. The rules live in
[comment hygiene](comments.md) and `AGENTS.md` ("Comment Hygiene").

**Gate body.** `scripts/hooks/comment-hygiene.sh`: anchored shapes are zero
tolerance (a finding is always an edit to the code, because there is no census,
no waiver and no override to add an exception to — ADR-087), and three
review-owned residue classes are ratcheted against
`scripts/hooks/comment-hygiene-ratchet.txt`. The anchored `rg` passes:

- The **citation** pass is case-sensitive, because a shape's uppercase classes
  are part of it: tracker citations (`ergo <ID>`, `ergo epic|task|slice <ID>`, a
  bare `epic|task|slice <ID>`), RED/GREEN gate narration within a short band of
  a six-character ID, migration-work-item labels (`ADR-005 slice 14j`,
  `slice 14l`, `Plan 102`, `plan-101` and the `slice-3b` hyphen form; the pattern
  requires a digit after the label word, so data-slice prose and the
  `plan(..)`/`plan[..]` call and index forms survive), and the concrete incident
  labels a change leaves behind (a retired-artifact note, the twin-collapse
  repair, a grep-compat marker, a crash ordinal, gate placeholders).
- The **label** pass runs case-insensitive, for the same classes spelled in
  lower case: `TODO-<hex>` / `TODO(<word>)` tracker IDs, `Epic <token>` /
  `slice <token>` work-item labels whose token contains a digit, `Phase
  <letter><digit>` labels, and the pre- and post-epic forms. The digit is what
  separates a work item from the word in ordinary prose ("an epic feature"). Bare `phase <N>` is deliberately OUT of scope:
  that prose is algorithm prose (the eager-vs-boundary-tail phases in
  `foundation/degenbot-pools/src/state/tick_bitmap.rs`, the pre-solve gap
  phases in the bot's `instruments.rs`, the GIL phases in `result_channel.rs`),
  so the phase shape wants a letter+digit token and the slice shape a token
  containing a digit.

The three **ratcheted residue passes** cover the review-owned defects the
anchored shapes cannot see:

- **dangling citation artifacts**: a comma or semicolon before a closing paren,
  an em/en dash before a closing paren, a word followed by spaces and a closing
  paren with no opener on the line, or a space before a terminal
  period/colon/semicolon. Code-block closers, quoted signatures and spaced math
  expressions remain valid neighbors and pass.
- **deleted-seam and deleted-API references**: the retired `revm` engine name
  (evm2 is the engine), the deleted `sim::evm::` module path, the deleted
  `BotStateDb::storage_ref` accessor (live: `get_storage`), and an affirmative
  fallback-to-`eth_abi` claim. Parity pins/comparisons to `eth_abi` and a
  negative no-fallback contract pass.
- **bare six-character tracker tokens**: the mixed letter+digit tracker shape,
  excluding standard, opcode, token-ordering and version-family spellings.

**Ratchet.** `scripts/hooks/comment-hygiene-ratchet.txt` holds one row per
existing hit in those three classes, keyed by path plus the trimmed comment
line (line numbers are absent so unrelated edits do not churn it; duplicate rows
represent duplicate occurrences). The gate fails a hit absent from the baseline
or any count above the recorded rows, and reports a stale row for deletion on a
normal tree run. The baseline burns down to zero; it never admits a new hit.
The anchored shapes have no baseline. `scripts/hooks/comment-hygiene.sh
--ratchet-rows` prints the current rows for paste-and-review.

**Scope.** The code-ish file classes — `*.py`, `*.rs`, `*.pyi`, `*.toml`,
`*.yml`, `*.yaml`, `*.sh`, `*.sol` and the extensionless `justfile` — enumerated
from git's **index**. The commit being certified contains the index, so this
commit's brand-new source file is examined while another lane's untracked
work-in-progress cannot fail it. The pre-commit trigger in `scripts/gates.toml`
names the same class list, and `tests/test_comment_hygiene_gate.py` reconciles
the two, so a class the trigger fires on is a class the scan reads. Build
recipes carry the same prose a code comment does — the 2026-09-15 survey's
follow-up sweep found citations in `justfile`, CI workflows, `prek.toml`, the
root `Cargo.toml`, crate manifests, Grafana rule comments and the tier3-oracle
build scripts once those classes were scanned, so they stay in scope. Excluded:
`tier3-oracle/src*` (their bytes are
sha256-pinned in `tier3-oracle/artifacts/manifest.json` — a comment edit there
fails the committed-artifact match tests until a solc/vyper rebuild). Markdown
stays out: docs are where tracker discussion legitimately lives.

**Review-owned classes.** The remaining classes are prose rules, not gate rules;
[comment hygiene](comments.md) names them. An **all-letter six-character token
or bare commit hash** with no anchor word is review-owned because an acronym, an
EVM opcode and an all-letter citation share one surface form — telling them
apart needs a lexicon row per legitimate identifier, which no reviewer can keep
true (the mixed letter+digit tracker shape is gate-owned above). **Unresolvable
labels** and **broad past-voice narration** are review-owned for the same
reason: a permanence assertion, the value a change replaced, slice-dated
deletion and then-future
prose, the containing change's play-by-play, the fix's history voice, past-voiced
removal and the past-habitual `used to <verb>` forms all collide with live
present-tense prose ("the mode STAYS WatchLive", "is removed when", a runtime
refusal string's "used to be" clause). Review reads those lines; the gate reads
the anchored ones.

**Run it.** `just lint-comment-hygiene` (also the `comment-hygiene` pre-commit
hook; `pass_filenames = false`, the gate derives the index population itself).
`tests/test_comment_hygiene_gate.py` is the committed probe: it runs the real
hook with `HCR` pointing the scan at a throwaway tree (the fixture-root seam;
a normal run always examines the commit's own content) and `HCR_BASELINE` as
the fixture ratchet seam (a fixture tree with HCR set and no baseline runs
against an empty baseline). It requires the red path, every retained shape and
ratcheted residue shape firing on its own source, the review-owned classes and
the legitimate prose/valid neighbors passing, the ratchet's admission and
count-increase refusal plus its missing-baseline refusal, the index-vs-untracked
population, and the trigger/class reconciliation.

---

## 2. Config-derived statics

**Failure class.** A `OnceLock`/`LazyLock`/`OnceCell`/`Once<...>` process-once
static whose initialization path reads the config holder freezes a snapshot;
the `reinstall_for_tests` seam then leaves it stale-able. Chunk SERRGX made the
holder seam safe by auditing every such static, but that audit is a **snapshot**
(chunk SERRGX's result doc — removed in the `docs/ergo-results/` cleanup;
recoverable from git history) — the next holder-derived static would land
silently stale-able. This census makes the audit durable.

**Gate body.**
`rust/crates/facade/degenbot/tests/architecture_gates.rs::config_derived_statics_are_classified`
(a cargo test on the umbrella crate, recipe alias below). The detector is a
lexical direct scan: a `static NAME: <guard> = <init>;` candidate is a hit when
its initialization path — its own `= <init>;` plus the argument of every
name-associated `NAME.get_or_init(..)` / `NAME.set(..)` / `NAME.lazy(..)` — reads
a holder accessor (`holder::config(`, `holder::config_arc(`, or the
`stance::config(` delegate). Strings and comments are masked; `#[cfg(test)]`
items and `tests/`/`benches/`/`examples/` files are skipped. Known blind spots
(transitive init through helper fns, e.g. `runtime::RUNTIME`; leak-on-publish
`RwLock<Option<&'static T>>` slots) are recorded by name in the census header.

**Census.** `rust/crates/facade/degenbot/tests/config_derived_statics_census.txt`,
one line per hit:

```
<repo-relative-path>:<STATIC_NAME>  <class>  — <one-line justification>
```

The gate is **bidirectional**: an unlisted hit fails (a new stale-able static
landed) and a listed-but-absent hit fails (a stale entry — shrink it in the same
change).

**Adding an entry.** Classify the new static as one of:

- `per-read` — re-reads the holder on each use (not actually frozen);
- `republishable` — refreshed by the test seam (leak-on-publish slot);
- `process-lifetime` — frozen at first init by design; the seam deliberately
  does not re-size/re-read it.

Then append the census line with a one-line justification. Stop deriving the
static from the holder if none of the three classes is honest.

**Run it.** The full Rust workspace suite executes it once. While diagnosing
a failure, `just check-config-derived-statics` runs only this filter:
`cargo test --locked --manifest-path rust/Cargo.toml -p degenbot --test
architecture_gates -- config_derived_statics_are_classified --exact --nocapture`.

---

## 3. Worker census

**Failure class.** An unregistered execution resource — a tokio runtime, a
worker seat pool, a semaphore capacity, a sidecar/drainer thread — is invisible
to the census gauge, the boot dump, and the `/proc` comm cross-check. The
incident: two concurrent multi-thread tokio runtimes both defaulted to
`tokio-runtime-worker`, making thread dumps unattributable.

**Gate body.** `rust/crates/foundation/degenbot-core/src/worker_census.rs`. Every
execution resource self-registers one `WorkerCensusEntry` (`resource`, `kind`,
`count`, `thread_name`, `sizing`, `binding`) into one process-wide table;
`snapshot()` returns the sorted table (the `resource` label of the
`degenbot_worker_census{resource=...}` gauge, exported by `degenbot-bot::instruments`),
and `emit_boot_table()` fires the one structured boot line. Registrations after
the boot dump each emit their own `info!` line. The unit tests in the module
(including `comm_histogram_census_matches_registry`) are the gate body.

The live-count case is
`rust/crates/foundation/degenbot-core/src/pubsub_runtime.rs`: `register` UPSERTS
by `resource`, so N owners each registering a fixed `count: 1` would leave one
row still saying `1` and undercount the fleet. `OwnedPubsubRuntime` keeps a
process-global per-resource live counter (incremented on `build`, decremented in
`Drop`) and re-publishes the current value, so the snapshot reports the true
fleet size at dump time. That is how `fork_pubsub_workers` and
`hosted_pubsub_workers` stay accurate.

**Gate body (the rule).** The registry module docs state the rule — every spawn
site registers: any `thread::Builder::new`, a bare `thread::spawn`, a
solve-executor `tokio::runtime::Builder`, or a capacity constant that bounds
concurrent execution — and `scripts/hooks/worker_census_spawn_gate.py` enforces
it over the **production** sources of `rust/crates`. The scanner deliberately
reads past the code only a test build compiles: a `tests/` or `benches/` cargo
target, an inline region a `test` cfg predicate gates (`#[cfg(test)]`,
`#[cfg(all(test, feature = ...))]`), and the files those regions declare
(`#[cfg(test)] mod tests;` → `tests.rs` / `tests/mod.rs`, and the modules those
declare in turn).

**That scope reverses the rule this gate shipped with** — that a test thread was
"as invisible to the `/proc` cross-check as a production one", so every test-only
spawn site carried an inventory row. The protected readers are production-only:
the `degenbot_worker_census{resource=...}` gauge `degenbot-bot::instruments`
exports at metrics init, the one boot dump `emit_boot_table` fires from the
drivers' boot prelude, and the `/proc/<pid>/task/*/comm` histogram an operator
compares against the gauge on a live bot. A test process exports no gauge, dumps
no boot table, and is never the process that cross-check reads — a test-only
spawn site has no reader to be invisible to. Registering one is worse than
useless: `register` UPSERTS one process-global table, so a `cfg(test)` row would
land in the table the same binary's production assertions read (the
`REGISTERED_RESOURCE_IDS` closed set, `comm_histogram_census_matches_registry`),
polluting a production contract with an id no production process can publish. A
feature-gated module is never test-only — `#[cfg(feature = "auto-initialize")]
pub mod test_gil` ships in a binary — and a mixed `cfg(any(test, feature =
"writer"))` module stays in scope because its feature branch ships.

Each `thread::Builder::new`, `thread::spawn`, `Builder::new_multi_thread` and
`Builder::new_current_thread` site in that scope must sit in a function that
registers: one that calls `worker_census::register`, or one that delegates to a
helper in the same file that does (the `OwnedPubsubRuntime::build` → `publish`
shape). A site neither path covers fails, named by file, line and function. Two
blind spots are deliberate and stated in the gate's header: the matcher is
lexical (a runtime built behind a re-spelled binding, or a std thread behind a
renamed import, is not a site; nor is a test region reached through `#[path]` or
produced by a macro), and the rule covers std threads and tokio runtimes, not
`rayon::ThreadPoolBuilder` pools or capacity constants.

**Census.** `scripts/hooks/worker-census-spawn-inventory.txt`: one
`path:function` row per production spawn site the two registering paths do not
cover, each group under a written `#` reason. It is the reviewed exception list —
production spawners whose census row is registered a frame above them, and the
shipped one-shot witness threads of the GIL diagnostic seams — and it is
reconciled in both directions and fails closed: a site with no row, a row with no
live site, a row with no reason above it, and a missing inventory each fail. The
ratchet only grows with a reviewed reason, and a row is deleted in the change
that registers, moves or removes its site. Out-of-scope test code carries no row
at all, so a row cannot excuse a production site.

The other half of the census is `REGISTERED_RESOURCE_IDS` in the module: the
closed `resource` id set, whose cardinality is the metric's contract. A
`cfg(test)`-only registration stays out of it and is named for what it is
(`census-*`, `*_test`); a new production resource adds its id in the change that
registers it.

**Adding an entry.** At the new spawn site, call
`degenbot_core::worker_census::register(WorkerCensusEntry { resource, kind,
count, thread_name, sizing, binding })` with a distinct `thread_name` pattern
(two runtimes must never share `tokio-runtime-worker`) and a stable,
low-cardinality `resource` id from `REGISTERED_RESOURCE_IDS` (reuse an id rather
than mint a near-duplicate, and add the id there when it is new). For a live
fleet, use `OwnedPubsubRuntime` so the count tracks instances rather than
freezing at first registration. If a production site cannot register where it
spawns — a one-shot command's runtime, a seat host whose role row is registered a
frame above — add its row and reason to the inventory, with `just
check-worker-census-spawn --rows` as the starting point; test-only code is out of
scope and needs no row at all.

**Run it.** `just check-worker-census-spawn` for the spawn-site gate (`--rows`
prints the inventory rows the tree does not hold yet). The registry's own unit
tests and the closed-set pin both ride the crate's suite:
`just test-rust-nextest -p degenbot-core`; the pin lives in
`rust/crates/foundation/degenbot-core/tests/worker_census_closed_set.rs` as
`every_snapshot_resource_is_in_the_closed_set`. The runtime surface is also
exercised by the full Rust suite (`just test-rust`).

---

## 4. Stub drift

**Failure class.** The committed `src/degenbot/_ffi/*.pyi` tree is generator
output (ADR-066 D2/D3); a seam change can leave it stale, and hand edits over
generated output re-enter the drift blind spot. The hook exists because a worker
claimed a regeneration it had not actually performed — the committed tree was
stale while the report said otherwise.

**Gate body.** Two faces:

- `prek.toml` `stub-drift-staged` — a pre-commit hook that fires only when a
  staged file touches the binding crate's `src/`/`Cargo.toml` or the stub
  generator, then runs `just gen-stubs --check` (non-mutating; `REGEN_STUBS`
  unset).
- `tests/ffi/test_ffi_stub_drift.py` — the pytest face:
  `test_committed_stubs_carry_generator_header` and
  `test_config_projection_stubs_are_typed` stay in the default suite (cheap,
  committed-tree-only). `test_committed_stubs_match_generator_output` (which
  shells out to `just gen-stubs --check`) is compile-coupled and carries the
  `stub_drift` marker, so the default pytest selection excludes it; it runs in
  the input-scoped CI `stub-drift` job when the binding, generator, stubs, or
  generation configuration changes. For a direct local run it probes cargo's debug build lock
  (`rust/target/debug/.cargo-build-lock`) and fails with a distinct message when
  another lane is mid-build.

**Data file.** The committed `src/degenbot/_ffi/*.pyi` tree, regenerated by
`just gen-stubs`; the generator is `rust/tools/stubgen` (`degenbot-stubgen`).

**Adding an entry.** Never hand-edit a stub. After a seam change, run
`just gen-stubs` and commit the regenerated tree. Generator gaps live only in
`tests/ffi/stubtest_allowlist.txt` (ADR-066 D3), never in a hand edit.

**Run it.** `just lint-stub-drift` (an alias of `just gen-stubs --check`) — it
cargo-builds the cdylib with the temporary `experimental-inspect` feature, so
run it with exclusive use of the build graph — a concurrent `just dev`/`cargo
build` can relink the `.so`. CI runs it when its inputs change; locally, the
staged FFI hook covers relevant commits and this recipe covers manual or
`--no-verify` workflows. The default pytest selection excludes the pytest face
via the `stub_drift` marker (run it directly with `pytest -m stub_drift`). `REGEN_STUBS=1 just gen-stubs --check` opts into
writing, mirroring the `REGEN_*` pattern of `docs/rust-config-keys.md`.

---

## 5. pytest noise gate

**Failure class.** The historical "exception spray": after the pytest session
ended, `--- Logging error ---` blocks and raw `Reconnection attempt` lines
printed to the real stdout/stderr of the test process while the exit code stayed
`0`. Post-session output never reaches pytest plugins, so the tripwire cannot
live inside the suite (see the PUI7HC and KL2EZ3 result docs — removed in
the `docs/ergo-results/` cleanup; recoverable from git history).

**Gate body.** `scripts/pytest_noise_gate.sh`. `run [pytest args...]` captures the
whole child-process output (`2>&1 | tee`), reads the suite exit from
`PIPESTATUS[0]` **separately** from the scan, then scans the capture for the
signatures. Exit codes: `0` clean, `3` a spray signature, the suite's own
nonzero code propagated unchanged otherwise, `2` usage error. `scan <logfile>`
scans an existing capture (the negative-probe entry point).

**Data file.** The `signatures` array at the top of the script
(`'--- Logging error ---'`, `'Reconnection attempt'`).

**Adding an entry.** Add the new spray signature to that `signatures` array.

**Run it.** `just test-python-noise-gate` (also the CI python job's "Run Tests"
step in `.github/workflows/ci.yml`); the
single positional is a pytest keyword filter, trailing tokens forward verbatim.
The bare `just test-python` recipe stays for callers that only want the suite's
exit code. Red probe without re-running the suite:

```bash
printf '%s\n' 'Reconnection attempt' > /tmp/spray.log
bash scripts/pytest_noise_gate.sh scan /tmp/spray.log   # exits 3, prints the line
```

---

## 6. Publication plan check

**Failure class.** `cargo publish` rewrites every path and git dependency at
packaging: the source key is stripped and what remains is a version
requirement that must resolve on crates.io, so a member whose retained
requirements cannot resolve there does not upload at all. Two shapes stop a
release before any upload: a member the manifests withhold (a version-keyed git
or off-workspace path dependency, and every member whose retained requirements
reach one), and a cycle formed by registry-retained normal and dev dependencies
among publishable members, which leaves `cargo publish --workspace` no upload
order at all. Beside them sits ADR-009's lockstep rule: every internal versioned
requirement in the root manifest's `[workspace.dependencies]` table must carry
`[workspace.package].version`, or cargo packs crates whose manifests require
sibling versions the registry does not hold. The engine family (`evm2`, `evm2-jit`, and siblings) now resolves from
crates.io at upstream 1.0.0, so it is outside the internal lockstep set.

**Gate body.** `scripts/publication_plan.py`'s `--check` mode (`check_plan`),
over the manifests `cargo metadata --no-deps --offline` reports. The plan is the
one derivation of the chain's static facts — eligibility (`publish != []`), the
withheld population and its reasons, the retained edges and their cycles, the
resolution set (eligible minus withheld) the publish oracle uploads, and the
lockstep rows — and the crates.io live audit (`scripts/crates_io_pending.sh`,
whose membership read is the plan's `--eligible` CLI), the verify oracle
(`scripts/publish_verify.py`), and the release workflow all consume it; no
consumer restates a rule or re-renders a finding. The check exits `1` with the
cycle alone (no upload order exists, so nothing else can be acted on first) or
with every stale lockstep row and the `just bump-version` repair that rewrites
the shared literal and every internal requirement together, and exits `2` when
the plan cannot certify the workspace (a `cargo metadata` failure, no
publishable member, an unreadable root manifest).

**Zero withheld.** The withheld population's destination is empty and it has
arrived: this workspace withholds no member, and there is no census to extend.
A withheld member is therefore refused rather than excused — the verify oracle's
withhold boundary names it with its reason and stops before any cargo work, so
no exclusion stands in for a member's upload path — while
`tests/test_publication_plan.py` carries the committed assertion that the real
tree withholds nothing, with a negative fixture proving the assertion can fail.

**Run it.** `just check-publication-plan` — also a dependency of
`lint-rust-check`, so `just test`, the pre-push `rust-clippy` gate and CI's
`rust-lint` job run it over a complete tree, and the release workflow's
tag/version step runs it before any packaging. The plan imports nothing outside
the standard library and drives only `cargo metadata --no-deps --offline` (the
child cargo cannot reach a registry), so a plain `python3` runs it.
`tests/test_publication_plan.py` is the committed probe: the check's cycle and
lockstep reports, its refusal exit, the zero-withheld assertion with its
negative fixture, and the plan facts behind all of them.

**The live release projection.** The static plan composes with the live
audit's conclusive output into one workflow-facing projection,
`scripts/publication_plan.py`'s `LivePublicationPlan`. The audit's
`--classify` mode prints one ``<live|pending> <member>`` line per eligible
member, and the planner's `--release-plan` CLI mode reads that stream on
stdin and emits the JSON contract the release workflow consumes — the
projection is the single machine-readable release contract, and no step
re-derives live/pending/withheld set arithmetic in shell:

```json
{"live": ["…"], "pending": ["…"], "withheld": ["…"],
 "verification_excludes": ["…"], "publish_excludes": ["…"],
 "fully_live": false}
```

Every list is sorted. `live` and `pending` carry the resolution members'
index states at the workspace version; withheld members land only in
`withheld`, whatever the index says — they have no resolution membership, so
they are never verify-built and (with the projection) never uploaded:
`publish_excludes`, the `cargo publish --workspace --exclude` flag set of
the release rounds, is withheld plus live resolution. `verification_excludes`,
the `--exclude` set the pre-publish verification forwards to
`scripts/publish_verify.py`, is the live resolution members only — an
already-live member resolves against the loopback registry but gets no verify
build — and every still-pending resolution member is verified, including an
allowlisted one, which the oracle refuses loudly before any upload.
`fully_live` is true exactly when no resolution member is pending; the
pre-publish step exits there, before any packaging.

The projection fails closed: a static cycle (no upload order exists) is the
planner's refusal, exit 2; a classification line that is not
``<live|pending> <member>``, names an unknown member, names a member twice,
or omits an eligible member is a classification mismatch, exit 3 — the
defect is named on stderr and nothing is projected. The planner performs no
network I/O: the audit remains the only index reader, and each workflow
consumer (preflight, pre-publish verification, and every publish round)
re-runs the audit at its own point of use — fresh between steps and rounds —
and pipes that exact classification through `--release-plan` once. The
classification text protocol is unchanged and stays the audit's own output;
the JSON projection is not a second protocol beside it but its one
composition with the static plan.

### The publish-verify overlay

**Failure class.** `cargo publish --dry-run` resolves every member's rewritten
manifest against crates.io before any verify build — `--no-verify` does not
skip resolution. Under ADR-009 lockstep versioning a fresh release bumps every
member to a version crates.io has never seen, so at a fresh tag the plain dry
run dies on the first member another member requires, no matter the verify
mode. The real `cargo publish --workspace` survives only because it uploads
members in dependency order; a non-uploading verification cannot borrow that
ordering.
**Gate body.** `scripts/publish_verify.py`, driven by `just publish-dry-run`
and by release.yml's pre-publish verification step. For one run it stands up
ONE Cargo-owned loopback registry under `rust/target/publish-verify-overlay/`
(untracked; a loopback HTTP server serves it because cargo rejects `file://`
sparse indexes) and lets cargo drive it exactly like crates.io through two
seams: `source.crates-io.replace-with` resolves plain version requirements
(the rewritten manifests' shape) against the loopback index, and `cargo
publish --registry <name>` — with a `[registries.<name>]` table (index plus a
fixed dummy token) inside the run-owned `CARGO_HOME` — uploads through the
loopback's Publish API. Neither seam can reach crates.io's upload endpoint:
the replacement resolves only (cargo hardcodes the upload API to
https://crates.io behind it), and the named registry names only the loopback.
The registry serves the three surfaces cargo's publish flow needs: the sparse
index (entries cargo itself generates at upload), the `.crate` download tree,
and the upload endpoint, which requires the dummy token and appends one
receipt line per upload (`uploads.jsonl`) recording the loopback endpoint and
the auth that arrived — the committed probe asserts every receipt.
A run proceeds in two cargo-owned rounds over the same registry. The
population round (`cargo publish --workspace --registry <name> --no-verify`)
uploads every covered member without building: cargo packages each member,
generates the index entry from the packaged form, and polls the loopback
index until the entry is visible before its dependents are packaged — the
ordering, the metadata, and the polling are cargo's, and this script writes
none of them. The registry maps each upload payload mechanically onto the
sparse-index spelling (`version_req` becomes `req`, a dependency renamed
through `package = ...` keeps the alias in the entry dependency's `name` and
the original package name in its `package`, `dep:`-bearing features split
into `features2` behind the `v: 2` marker, the checksum is the sha256 of
the uploaded `.crate`, and the payload's optional `rust_version` and
`links` fields are carried under the same names when cargo sends them), so a
member compiled from the registry is linked under the alias its code
imports. The verification round (`cargo publish
--workspace --registry <name> --dry-run`, omitted in the `--no-verify` form)
verify-builds the pending members against the populated registry and aborts
each upload (nothing ever leaves the loopback). The lock's crates.io-sourced
external crates are mirrored verbatim from the real crates.io sparse index
into the same registry — so the loopback can never satisfy a requirement the
real registry cannot, and a pin locked to a path, a git repository, or an
alternate registry fails the run loud instead of resolving a same-named
stranger (a retained normal+dev dependency cycle among publishable members
has no upload order; the plan's own check rejects it outright with the cycle
named before this run uploads anything). The plan check runs first, and a
member the manifests withhold ends the run at the withhold boundary — named
with its reason, before any cargo work — so nothing leaves the coverage this
run certifies. `publish = false` members are cargo-skipped and therefore
not eligible for the covered set at all, and coverage fails closed: covered
lines print only after the population round has succeeded, and the upload
receipts must name exactly the eligible covered set — a missing receipt
(certifying a member the registry never accepted) and an unexpected receipt
(an upload the run never accounted for) both fail the run. A member whose
`publish` allowlist NAMES registries fails
loud — cargo refuses to carry such a member to any other registry name, and
the one registry this run drives is the loopback (measured: `--registry
crates-io` bypasses any `[registries.crates-io]` table and uploads to the
real crates.io API, so no table spelling rescues it) —
and caller flags that would retarget the run (`--registry`, `--index`,
`--token`, `--config`, in `--x value` and `--x=value` forms) are refused
before any cargo invocation. The registry lives in a fresh per-run directory
under `rust/target/` (two runs never delete each other's served files) and is
served over loopback on an ephemeral port — no fixed port can be pre-bound by
something else, and concurrent runs cannot collide — and is removed when the
run ends. Every cargo invocation of a run executes with `CARGO_HOME` pointed
at the run's own directory inside that directory: the named-registry token
and source table live there, the loopback-registry caches and staging state
cargo writes during the rounds (the ephemeral `127.0.0.1-*` residue) land
there and are removed with it, leaving the caller's real Cargo home — and any
real token inside it — byte-for-byte unread and unchanged (the sentinel probe
runs the real script against an untouched `CARGO_HOME` and requires exactly
that), and every token environment override (`CARGO_TOKEN`, the legacy
`CARGO_REGISTRY_*` spellings, and every named-registry
`CARGO_REGISTRIES_*_TOKEN`) is stripped from the cargo child environment, so
cargo's env-over-config preference can never put a real credential ahead of
the run's fixed dummy (the receipt probe uploads under hostile token
variables and requires the dummy on every receipt). Runs sharing one workspace serialize their cargo
phases (metadata resolution, upload round, verification round — everything
touching the shared `rust/target/package` staging and the lockfile) through
an interprocess lock (`rust/target/publish-verify.lock`, an `flock` held from
the first cargo resolution to the last publish round, never deleted). Under
that lock, each publish round first removes Cargo's own temporary staging
directories from a previous round (`rust/target/package/tmp-crate` and
`tmp-registry` — residue a killed run leaves behind poisons a rerun; the
dirty-staging probe replants them and requires a clean rerun, with packaged
artifacts outside those two directories untouched). A
second same-tree run waits a bounded time — `PUBLISH_VERIFY_LOCK_WAIT_SECONDS`,
default 1800 seconds — and then fails loud with an error naming the lock file
and the recorded holder, while the lock path is derived from the tree root so
runs in different workspaces never wait on each other. The persistent mirror
cache under `rust/target/publish-verify-mirror/` (keyed by the lockfile hash)
and its atomic cache writes are unchanged. Only the sparse-index metadata is
mirrored eagerly — resolution needs it before any cargo round — while `.crate`
bytes are served lazily: the download handler of the one `LoopbackRegistry`
(start, index URL, receipts, close) validates each
`/dl/<name>/<version>/download` request against the locked external set,
reuses the persistent cache and then the caller's real crates.io cache —
resolved from the caller's real `CARGO_HOME` (falling back to `HOME/.cargo`)
at registry construction, crates.io (`index.crates.io-*`) cache directories
only, read-only, never written — and fetches misses under the same explicit
timeout, bounded retries with backoff, and crate-and-URL-naming failure,
writing the cache atomically and coalescing concurrent requests for the same
artifact onto one fetch — so a verified run touches the network only for the
artifacts its build graph requests. Every byte source is prevalidated by the
registry against the sha256 `cksum` of the already-mirrored overlay index
entry before it is served or cached: a corrupt persistent cache is discarded
and repaired from a good source, wrong-source or corrupt real-cache
candidates are ignored, and corrupt upstream bytes are rejected with a
checksum-naming error before they can poison the cache. Cargo remains the
independent checksum authority against the served index on top of that
prevalidation. A `--no-verify` run (which resolves from the index alone)
downloads nothing: its registry is built with downloads disabled, and every
`/dl` request fails loudly (503 naming the `--no-verify` mode) before any
uploaded/external resolution or upstream fetch, so no code path can ever
fetch an artifact under `--no-verify`. CLI-visible behavior is unchanged
except network timing and cache work: eager pre-materialization of every
external artifact became on-demand fetches served through the loopback
download handler.
The RESOLUTION set and the VERIFICATION set are
distinct: every publishable non-withheld member is uploaded to the loopback
(resolution), while only the pending members get a verify build. release.yml's
pre-publish step forwards cargo's own `--exclude <name>` spelling — the same
flags its upload rounds carry — for members the live-set audit reports
already live, and the oracle consumes those flags: an excluded member is
still uploaded in the population round and resolves like a live crate, but
gets no verify build of its own, because an already-live member cannot be
re-uploaded and re-verifying it is precisely what makes a resumed re-run
expensive. A fresh tag forwards nothing, so every pending member verifies,
and the release step exits before any packaging when the audit reports
nothing pending. An `--exclude` naming a non-member fails loud before any
cargo work; the withhold boundary is independent of and unchanged by
exclusions.
**Run it.** `just publish-dry-run` (verified) or `just publish-dry-run
--no-verify` (the CI PR form). `tests/test_publish_verify_oracle.py` is the
committed probe: it drives the real script with `--root` pointed at a
throwaway fresh-lockstep workspace, requires the plain publish to fail there
(the red shape, resolved against a loopback sparse index the probe serves
itself, so the default suite never queries crates.io nor depends on whether
the fixture names are registered), both dry-run modes to pass, a withheld
member to fail the withhold boundary instead of being excluded by name, the
resolution/verification set split (a fresh run verifying every
pending member, a resumed run verifying only pending members while a
pending member still resolves against a live `--exclude`d sibling, a fully
live call skipping every verification round, an unknown exclusion failing
loud before any cargo work, and the `=` exclusion form), the Cargo-generated
loopback entry to carry the uploaded crate's own checksum (and the payload's
`rust_version`/`links` fields), the upload receipts to prove the loopback-only
endpoint and dummy token (including under hostile token environment
variables), the coverage fail-closed shapes (a `publish = false` member out of
the eligible set, receipts exactly matching it, a failed population round
printing no covered lines), the dirty-staging rerun probe, the loopback
server's traversal refusal, a member that
cannot compile to fail the verified run, and
the network/lifecycle bounds above (bounded mirror fetches, the eager mirror
copying index metadata only, the lazy download handler — locked artifact
fetched once and reused, unused/unlocked artifacts never fetched, concurrent
requests coalesced, a failed miss answered loudly, real `cargo fetch` through
the handler, registry checksum prevalidation over every byte source — corrupt
persistent cache repaired, wrong-source/corrupt real-cache candidates ignored,
corrupt upstream bytes rejected before caching — downloads-disabled mode
refusing every `/dl` request with zero upstream hits, and corrupt bytes still
failing the cargo run loudly — ephemeral ports, per-run overlay directories,
and two
runs proceeding independently at once), the process-state quarantine (a
sentinel real `CARGO_HOME` byte-identical after a run, with the
`127.0.0.1-*` residue confined to the kept per-run overlay), and the
same-workspace coordination (two same-tree runs both completing serialized,
a run facing a held lock failing bounded with the lock and owner named, and a
failed run cleaning up only its own overlay directory).

---

## 7. Tool-catalog reconciliation

**Failure class.** `rust/tools/README.md` is the living catalog of the
development-tool surface: one row per public example, per lab `[[bin]]`, and
per owning-crate integration test, each naming its source path, its feature
lane, and the `just` recipe that runs it. Nothing watched it: a renamed or
deleted target, a moved source file, a changed `[[bin]]`
`required-features`, or a recipe that lost its name could leave the catalog
describing a surface that no longer exists (or missing one that does), and the
drift would surface only when a human followed a stale row.

**Gate body.** `scripts/tool_catalog_check.py`, driven by
`just check-tool-catalog`. It runs `cargo metadata --format-version 1
--no-deps --locked --offline` over `rust/Cargo.toml` and asks `just` itself
whether each referenced name resolves to an invocable recipe
(`scripts/just_recipe_index.py`: per-name `just --show` for the single-name CLI,
`--batch` uses one `just --dump` parse for ci-parity; private recipes
counted -- never a justfile text grammar, and `just --summary` runs only to
validate that the justfile parses), then reconciles the catalog in both
directions:

- every Public examples row resolves to exactly one live example target
  outside the tool packages, by source path and target name, and every such
  live target is covered by exactly one row;
- every current tool package -- discovered from the metadata, not from the
  README -- has exactly one Lab section naming it (whose manifest must live
  under `rust/tools`); its rows resolve to exactly that package's `[[bin]]`s,
  every `[[bin]]` of every current tool package is covered exactly once (a
  section present or not), and a row's documented primary Lane equals the
  target's `required-features` (an explicitly documented secondary build shape
  after the primary lane is ignored);
- the two integration tests the explicit current-source rule selects
  (`degenbot-ingestion`'s `headless_boot`, `degenbot-bot`'s
  `config_smoke_boot`) are reconciled in both directions: a live selected
  target without a row, a selected row without its live target, and an
  integration row outside the rule all fail; a target the rule once selected
  whose row and target are both gone has left the current surface and is not
  asserted (no revival tripwire);
- every `just <recipe>` a row references names a recipe in the current
  justfile;
- a source link must resolve to an existing file inside the repository, and to
  the target's own `src_path`;
- structural defects fail loudly: a row whose cell count disagrees with its
  header, a duplicate target identity, a missing or nonlocal source link, an
  ambiguous section, a missing catalog section.

The catalog's headings are section anchors and nothing more: a section heading
is exactly its name, and a lab heading is the owning package in a code span
followed by optional prose. No heading declares a row count, so adding or
retiring a row is a one-line edit to its table, and every count the gate
reports is counted from the tables themselves.

The catalog's population is not merely what the README declares. The current
tool packages are discovered from the metadata -- every package whose manifest
lives under `rust/tools` must have exactly one Lab section here, and its
`[[bin]]`s are reconciled whether or not a section exists yet, so a new tool
package joins by gaining a section and cannot pass unwatched. The two
integration targets are selected by the explicit current-source rule, not by
the README's presence. There is no fixed row arithmetic and no removed-name
list: a target that leaves the manifests together with its row simply leaves
the catalog's surface. The README's human prose (purpose, inputs, write
behavior, gate semantics) stays authored there -- metadata cannot express it
and the gate never generates it.

Exit codes: `0` reconciled, `1` findings, `2` refused to certify (unreadable
inputs, a `cargo metadata` failure, a malformed metadata payload, a missing
catalog section, a justfile that yields no recipe names, or a recipe-existence
refusal -- `just` is missing or the justfile will not parse).

**Data.** No census file: `rust/tools/README.md` is the living data, and
per-slice history lives in git history and the ADRs.

**Run it.** `just check-tool-catalog` -- also a dependency of
`lint-rust-check`, so `just test`, the pre-push `rust-clippy` gate and CI run
it over a complete tree, and the `tool-catalog` pre-commit hook runs it when a
commit touches the README, the justfile, any rust manifest (so a manifest-only
example addition triggers), a `rust/tools` manifest or source, a `rust/examples`
crate, an example source, one of the two integration-test sources, or the gate
itself.
Interpreter: a plain `python3`, standard library only -- the same uv-free
constraint as section 6.
`tests/test_tool_catalog_check.py` is the committed negative probe: it drives
the real gate over a throwaway workspace (a `--metadata` JSON dump standing in
for the cargo child) and requires the red paths for an added target, a row
whose target left the manifests, a tool package without a Lab section, a
duplicated Lab section, a duplicate row, a malformed row, a missing source
link, source drift, package drift, lane drift, an unknown recipe, nonlocal
source links, a current-source integration row deleted while its live target
remains, an integration row outside the
current-source rule, and the fail-closed exits, plus the green paths for the
secondary-build-shape lane form and the committed workspace itself.

---

## 8. The environment surface

ADR-062 D7 makes `degenbot-config` the tree's one env-reading owner, and
[ADR-110](adr/ADR-110-env-surface-scan-shared-python-ast.md) records the scanner
that enforces it on both sides of the language seam.

**One implementation.** `scripts/env_surface.py` (stdlib only) answers both
questions: `reads` reports the companion's environment reads (`os.environ`,
`os.environb`, `os.getenv`, any import alias of them), and `inventory` prints
the sorted `DEGENBOT_*` names in `rust/crates`. The read scan parses with
`ast`, so string content, comments, and f-string holes are decided by the
grammar, and an alias resolves to the name it binds — the two shapes the retired
hand-rolled lexer could not see (ADR-110's measured table).

**Silence is never an answer.** A source that does not parse, a missing or empty
scan surface, a non-UTF-8 source, and an inventory sweep that finds no name are
refusals: exit 2, reason named. Findings exit 1 as `path:line: NAME`; a clean
scan exits 0. There is no skip and no remembered population.
`python3` is a declared test-tool dependency
(`scripts/hooks/ci-recipe-tools.txt`), and the Rust adapters PANIC with a named
refusal when it is absent.

**Two Rust adapters, one pytest scan.** `degenbot-config`'s
`no_stray_env_reads` test runs `reads` over `src/degenbot`, and its
`schema_completeness` test runs `inventory`; both live in the crate's test
targets, so `rust-test-affected` and CI's `rust-test` job run them, and an edit
to the shared script selects that crate (ADR-110 D4). The default pytest suite
runs the same `reads` scan in-process (`tests/test_env_surface.py`), so a
Python-only diff — and the Python CI job — is judged by the same implementation,
and the allowlist is held to the sources by an assertion: every sanctioned path
exists, is a companion source, and reads exactly its enumerated names.

**Data.** No census. The companion's sanctions are `PYTHON_ALLOWLIST` beside the
scanner (a name the typed schema cannot own, a read the cascade cannot reach, or
tooling plumbing the cascade does not express); the key inventory is swept from
the tree, and `schema_completeness.rs`'s documented artifact, bootstrap,
driver-domain, harness, and retired sets reconcile it with `SCHEMA`.

---

## 9. The hex strip-then-decode family

**Failure class.** A hex read that spends `degenbot_core::hex_utils`'s one prefix
rule and then hands the residue to a decoder that strips a prefix of its own.
`scripts/hex_strip_decode_gate.py` watches the two shapes that do it, over
`rust/crates`.

**Shape A — strip every repeat.** `text.trim_start_matches("0x")` removes every
leading `0x`, so the malformed `0x0xdead` arrives at the parser as `dead`: the
value the text never carried.

**Shape B — strip once, then a tolerant decode.** `text.strip_prefix("0x")`
followed by `hex::decode`, `B256::from_str`, `Address::from_str`,
`U256::from_str`, `.parse::<B256>()`, `parse_checksummed`, or a family reader
that owns a prefix rule of its own accepts two prefixes for the same reason: the
level beneath strips one too. The scan covers the same statement — including the
receiver-first spelling `decode(
  fixture.strip_prefix("0x")…)` — and the
variable a `let` binds the stripped body to. Comments are blanked before the
scan, so the doc comments that explain the family never trip it.

**Not this family.** A strip followed by a RADIX parse (`from_str_radix`,
including ruint's `U256::from_str_radix`) is the strict shape: the radix loop
refuses `x`, so a second prefix refuses without a helper. The family's own
`decode_hex`, `parse_hex_body` and `parse_hex_digits` refuse a second prefix by
construction. Nor is a strip whose result only builds a string key or answers a
length, emptiness or equality test: nothing decodes.

**Repair.** Read hex through the family — `strip_hex_prefix` (at most one
`0x`/`0X`, a second refused), `decode_hex`, `parse_hex_body`, `parse_hex_digits`,
`parse_hex_quantity` — never a hand-rolled strip in front of a tolerant decoder.
A reader that must spell the shape (a recorded artifact it owns, a corpus gate
that keeps its own digest) belongs in `scripts/hex-strip-decode-exceptions.txt`
with its reason: the rows are data, one `path<TAB>needle<TAB>reason` per line,
and a row no violation matches fails the run, so the list cannot rot into a
blanket waiver. The live list is empty: every flagged site reads through the
family.

**Blind spots, stated.** The detector sees the spelled decoders, so a
type-inferred `.parse()` with no turbofish is out of its reach; its population is
`rust/crates`, so the `rust/tools` recorders and probes are their own sweep; and
the statement window it reads is bounded (a few lines above the strip, and sixty
lines of flow below it), which is why the exception row quotes the line rather
than a range.

`tests/test_hex_strip_decode_gate.py` holds the probes: the committed tree is
clean, each shape reds on a planted source, the two shapes that are NOT this
family stay green, a comment mention stays green, and a stale allowance fails.

---

## 10. The fact-minting fabricated default

**Failure class.** A fallible read whose absence becomes a plausible domain value
at a fact-minting boundary: a chain id that becomes `0`, a block timestamp that
becomes `Some(0)`, token decimals that become `18`, a liquidity clock that
becomes `0`. The invented value is indistinguishable from a measurement to every
later reader, so a failed read prices a pool, an epoch or a swap against a number
no node ever answered. `scripts/hooks/fact_minting_fallback_gate.py` watches that
boundary.

**Why the boundary and not the combinator.** The tree carries roughly 1,900
`unwrap_or` / `unwrap_or_else` / `unwrap_or_default` sites (about 1,200 outside
tests) and only a dozen of them were genuinely fabricating. The rest are honest:
a counter's first block, a config value's documented default, a lazy constructor,
a display placeholder. A blanket `clippy::disallowed_methods` ban would churn all
of them and would only launder the defect into `map_or`, so the compiled lint
contract stays as it is and this gate constrains WHERE fabrication is possible.

**The zone.** `scripts/hooks/fact-minting-zone.txt` names the modules that
register facts, mint pool keys, or price inputs: one
`path<TAB>file|tree<TAB>reason` row each, the reason stating why the defect
history puts it at the boundary — the pool builder and V4 identity resolution,
the token-registry door, replay reconstruction and fixture stamping, and the
fee/price contexts (the probe quote, the inline simulation request, the solve
hook-anchor path, the hooked-leg anchor, and the batch executor's block clock). A
module outside the zone is unrestricted, so the honest sites everywhere else stay
untouched.

**The allowance.** Inside the zone a fallback carries one reason line at the site:

```rust
// fact-fallback: a pre-London header carries no base fee, and zero is the fee it charged
base_fee_next: u128::from(header.base_fee_per_gas.unwrap_or(0)),
```

The marker annotates the nearest fallback below it in the same non-blank block — a
trailing comment annotates its own line, and a blank line or a completed statement
ends its reach — so the allowance is per SITE. A second fallback in the same
statement needs its own marker, and a marker that annotates nothing fails the run:
an annotation cannot rot into a blanket waiver and cannot be added "just in case".
There is no second list to keep in sync, because the reason lives where the
default does.

**Scope and blind spots, stated.** Comments and string literals are blanked
before a fallback is looked for, so the defect's own prose never trips the gate —
these doc comments name `unwrap_or(0)` at length. The scan is lexical: it sees the
three combinators and not `map_or`, `and_then`, a `?` with a default, or a match
arm that invents the same value, all of which are review's. A module that starts
minting facts without a zone row is invisible until the row lands, and that row
plus the site's marker are the whole review surface.

**Repair.** Return the absence to the caller and let the registry door refuse —
the `ResolvedMetadata` shape, where `None` travels and the door owns the policy —
or record the one-line reason. A module that becomes a fact-minting boundary
belongs in the zone file with its reason.

`tests/test_fact_minting_fallback_gate.py` holds the probes: a bare fallback in
a zone module reds and names its line, an annotated one is green in both
spellings, the identical source is silent outside the zone, each of the three
spellings reds on its own, a marker stops at a completed statement, a stale or
reasonless marker fails, comments and string literals stay green, the zone list
cannot be shrunk below the defect-history modules, the zone fails closed when it
is empty, unjustified or names nothing, and the committed tree is clean.

---

## 11. The valuation masked default

**Failure class.** A fallible provider, price, identity, or clock read on a
valuation path whose absence, error, or overflow becomes a plausible number:
`block_timestamp(..).unwrap_or(0)`, fee parameters folded through
`unwrap_or_default()`, a position priced by a missing oracle entry, a
wrapping `U256` product in the Aave health factor, or a clock error emitted as
the Unix epoch. The invented value is indistinguishable from a measurement and
then decides money, so the boundary that can refuse must refuse.

**Contract.** The gate body is
`scripts/hooks/valuation_masked_fallback_gate.py` and the population is
`scripts/hooks/valuation-paths.txt`, a reviewed
`path<TAB>file|tree<TAB>reason` list. Inside the named valuation paths
(`curve_dy_io.rs`, the Aave analysis and fixed-point math, the Aave position
seam, the price-oracle sources, and `walk_telemetry.rs`):

- `unwrap_or`, `unwrap_or_else`, and `unwrap_or_default` are forbidden outright.
  The repair is to propagate the absence or error to the caller as a
  `Result`, an `Option` the caller honors, or a typed refusal — never a
  default.
- `saturating_add`, `saturating_sub`, `saturating_mul`, and their siblings
  carry one reason line at the site:
  `// valuation-saturating: <why saturation is the intended bound>`. The
  marker annotates the nearest saturating operation below it in the same
  non-blank block (a trailing comment annotates its own line); a marker that
  annotates nothing or carries a token instead of a reason fails the run.
  Legitimate neighbors stay accepted: the Curve metapool expiry test
  `timestamp <= updated.saturating_add(BASE_CACHE_EXPIRES)` is exact for u64
  timestamps and carries its reason.

The contract's evidence is the masked-value family in the December 2026 audit:
the verified provider-read and valuation sites in `curve_dy_io.rs` (`block_timestamp`,
`a_precision`, the four fee fields), the wrapped `U256` products in
`degenbot-aave`'s `analysis.rs`, and `rfc3339_now` folding a pre-epoch clock to
1970 (and the `saturating_sub` classification contradiction in
`probe_report.rs`). Earlier fixes in those paths carry named regression tests:
`failing_block_timestamp_read_refuses_instead_of_timestamp_zero`,
`ramping_pool_without_provider_refuses_instead_of_assuming_timestamp_zero`,
`out_of_range_a_precision_refuses_instead_of_zeroing_the_amp`, the four
`*_missing_*_refuses` fee tests, `metapool_cache_updated_ahead_of_timestamp_is_refused`,
`price_adjusted_balance_refuses_overflow`,
`debt_price_adjusted_balance_refuses_overflow`,
`health_factor_refuses_weighted_collateral_overflow`,
`health_factor_refuses_numerator_overflow`,
`health_factor_refuses_total_debt_overflow`,
`analyze_refuses_total_collateral_overflow`,
`analyze_refuses_ltv_capacity_overflow`,
`analyze_refuses_a_missing_price_map`,
`analyze_refuses_a_partial_price_map`,
`a_clock_behind_the_epoch_answers_absent_not_epoch_zero`, and
`sort_by_risk_ranks_zero_first_and_absent_last`.

**The compiled arithmetic backstop.** `degenbot-aave`'s
`src/analysis.rs` carries
`#![cfg_attr(not(test), deny(clippy::arithmetic_side_effects))]`, so an
unchecked integer operator on the valuation path is a clippy error in every
non-test build (the unit-test module keeps raw operators for constructing
expected values). The module's valuation arithmetic already routes through
`checked_mul` / `checked_add` / `checked_div`, so the workspace gate passes
today without a baseline or a blanket exception. A future valuation operator
must be `checked_*` (or carry one reasoned, smallest-scope expect), which is
what makes the hidden-wrapping defect unrepresentable rather than merely
scanned.

**Mechanism.** The scan gate owns the lexical forbidden combinators and the
per-site saturating reason; the compiled clippy deny owns arithmetic
operators on the Aave valuation module. A blanket `unwrap_or` clippy ban would
churn the tree's honest defaults and launder the defect into `map_or`, so the
gate constrains the named valuation boundary instead. Zip/length validation
and typed errors stay with the owning modules.

**Proof and tests.** `tests/test_valuation_masked_fallback_gate.py` drives the
real gate over fixture trees: each of the three fallback spellings reds and
names the file and line; an unreasoned saturating operation reds and a reasoned
one passes in both spellings; a marker does not excuse a fallback; stale and
reasonless markers fail; an identical source outside the path list is
unrestricted; comments and string literals naming the pattern stay green; an
empty path list, a short justification, or an absent module fails closed; the
defect-history paths cannot leave the list; the registry entry, data file and
CI probe are pinned; and `test_the_committed_tree_is_clean` runs the real gate
over the real tree.

**Rollout and blind spots.** The gate denies immediately (no census baseline):
the current valuation paths carry zero `unwrap_or` sites and one reasoned
`saturating_add`. The scan is lexical, so `map_or`, an `if` branch that
returns a default, and a match arm that invents a value stay review-owned;
modules that become valuation paths must be added to
`scripts/hooks/valuation-paths.txt` with their reason.

---

## The `architecture_gates.rs` family

`rust/crates/facade/degenbot/tests/architecture_gates.rs` is the idiom the
config-statics gate follows: cargo tests on the umbrella crate, with the crate
list derived from `cargo metadata` so the scans run under every `cargo test`
track. The target's own file is the index of its tests; what is worth knowing
before you edit one is the baselines it maintains and the one walker every
source scan shares:

- the **authored door table** (`consumer_paths_cross_only_the_door`) judges
  every consumer path against one row per capability door — the solve door, the
  four pools root modules, and the engine's `bot_core`/`arb_engine`. A row is a
  `DoorRule` value (door name, owning crate, repair text, optional census, scan
  fn); the checker walks the table, so a new door is a row and the census rows
  of every door are reconciled in both directions (an unlisted bypass fails, and
  a row with no remaining reference fails as stale). The scanned surface is
  `rust/crates` and `rust/examples`; the `rust/tools` lab packages are outside
  it, so their diagnostic reads stay out of the door rows.
- the **pools root surface pin** (`pools_root_surface_is_pinned`) holds the
  module set and the exact `POOLS_ROOT_PUB_ITEMS` name count against
  `tests/pools_root_surface_census.txt`; a red run prints the per-module counts
  so the review sees what moved.
- one walker (`for_each_rust_source`) reads every `.rs` file under a directory
  for every source scan in the target; there is no second traversal.

Ten focused `check-*` aliases exist for diagnosis:
`check-no-inner-allow`, `check-no-pyo3-in-cores`, `check-cli-core-purity`,
`check-cli-shell-purity`, `check-engine-impl-blocks`,
`check-config-derived-statics`, `check-capability-catalog`,
`check-profile-policy`, `check-dependency-charter`, and
`check-cancel-safety`. The full workspace suite is their canonical gate. Each
alias selects tests by name, and libtest reports a filter that matches nothing
as a green run of zero tests, so `the_focused_aliases_filter_live_tests` reads
the justfile's invocations of this target and requires every filter — exact or
substring — to reach a test here.

---

## Adding a new ratchet

A new ratchet also ships its `fix:` line on the red path and its row in
[Repairing a red gate](#repairing-a-red-gate), so a failure names its own repair.

Two idioms cover the family. Pick the one that matches what the gate scans.

**Script + lexicon/census** (comment hygiene, pytest noise gate). A script
under `scripts/` holds the detector and the exit-code
contract — shell where the detector is one `rg` pass, Python where the parse is
more than a filter (`scripts/hooks/tripwire_ratchet.py`); a plain-text census or a
`signatures`-style array beside it holds the grandfathered entries. The script must (a) fail closed when its census is
missing, (b) run one pass (no per-token subprocesses) if it rides the
pre-commit tier, and (c) state its scope and blind spots in its header. Wire it
as a `just` recipe and, if it is instant, a hook declared in
`scripts/gates.toml` (file-scoped where possible; `pass_filenames = false` only
when it must sweep the tree) — then `just gates-regen`, never a hand-typed
`prek.toml` line. The block also states the gate's `scope`, `data`, `docs`,
`probe` and its one CI coverage form, and `just gates-check` refuses the
declaration until the tree, the docs heading, the probe tests and the workflow
all support it (see [The gate registry](#the-gate-registry)).

**Cargo architecture-gate test + census file** (config-derived statics). Add a
`#[test]` to `architecture_gates.rs` that scans the workspace (derive crates
from `cargo metadata`), and a sibling `<name>_census.txt` whose header states
the detector, the classes, the format, and the documented blind spots. Make the
gate **bidirectional** (unlisted hit fails; stale listed entry fails). A rule
that judges several authorities the same way is one parameterized test over an
authored row list — the door table is the example — rather than one test per
authority; a door with no grandfathered bypass carries no census at all, since
an empty one would reconcile clean by examining nothing. The
workspace suite runs it; add a focused `check-*` alias when that aids diagnosis,
without adding a duplicate pre-push execution. Use the `REGEN_*` opt-in pattern
for any gate that regenerates an artifact, and name the justfile recipe as the
caller (`just gen-stubs`, `just gen-config-docs`).
