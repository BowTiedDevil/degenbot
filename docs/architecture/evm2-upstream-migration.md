# evm2 upstream release audit — the 1.0.0 registry family vs `rust/vendor` at `0a8a935c`

**Status:** implemented and certified registry cutover. Companion to
[ADR-096](../adr/ADR-096-vendor-evm2-until-upstream-publishes.md), whose deletion
condition this document tests.
**Scope:** upstream primary sources only — the crates.io HTTP API, the
`alloy-rs/evm2` git repository (clone + history + tags), and the Rust project's own
release notes. No secondary write-ups, no blog posts (upstream has published none;
see E1).
**Retrieved:** 2026-12-03, from a fresh clone of `https://github.com/alloy-rs/evm2`
(`/tmp` scratch, not part of the tree) plus the crates.io API.
**Cutover:** the workspace now consumes registry `evm2` 1.0.0, `rust/vendor` is
deleted, and `AsyncAccountDb` replaces the two-file downstream patch.

---

## 1. Verdict

ADR-096's deletion condition has **fired**: upstream published the whole family,
once, as `1.0.0`, on 2026-12-03, and the release is complete and self-consistent on
the registry (section 2). Upstream HEAD is the release commit itself — the tag
`v1.0.0` and `origin/main` are the same commit, so "track HEAD" and "track the
release" are now the same promise (section 3).

The cutover required one version-policy decision and one downstream adapter:

1. **MSRV 1.100 was a hard build stop** on the former pinned toolchain
   (`rust-toolchain.toml` = 1.98.1) and workspace MSRV policy (1.97). The accepted
   cutover moves those to 1.100.1 and 1.100 respectively (section 4.1).
2. **The two-file fork patch has a downstream replacement.** Upstream at
   `v1.0.0` has no `Evm::read_account_info_async`; `AsyncAccountDb` now implements
   the behavior in `degenbot-simulation` using only public API (section 4.2).

Everything else in the range is either additive, behavior-neutral for us, or a
behavior change we must consciously accept (section 4.3–4.5).

---

## 2. Publication completeness (crates.io API)

### 2.1 Exact published versions

Ten of the ten vendored crates are published at `1.0.0`, and so is one crate the
vendored tree deliberately does not carry (`evm2-inspectors`). Confirmed per crate
via `https://crates.io/api/v1/crates/<name>` (E2):

| crate | `evm2` package in this tree | max/newest | `1.0.0` published (UTC) | `rust-version` | license | `num_versions` |
|---|---|---|---|---|---|---|
| `evm2` | `degenbot-evm2` | 1.0.0 | 2026-12-03T13:13:56Z | 1.100 | MIT OR Apache-2.0 | 2 |
| `evm2-macros` | `degenbot-evm2-macros` | 1.0.0 | 2026-12-03T13:13:54Z | 1.100 | MIT OR Apache-2.0 | 2 |
| `evm2-jit` | `degenbot-evm2-jit` | 1.0.0 | 2026-12-03T13:14:14Z | 1.100 | MIT OR Apache-2.0 | 2 |
| `evm2-jit-backend` | `degenbot-evm2-jit-backend` | 1.0.0 | 2026-12-03T13:13:50Z | 1.100 | MIT OR Apache-2.0 | 2 |
| `evm2-jit-build` | `degenbot-evm2-jit-build` | 1.0.0 | 2026-12-03T13:13:52Z | 1.100 | MIT OR Apache-2.0 | 2 |
| `evm2-jit-builtins` | `degenbot-evm2-jit-builtins` | 1.0.0 | 2026-12-03T13:14:05Z | 1.100 | MIT OR Apache-2.0 | 2 |
| `evm2-jit-codegen` | `degenbot-evm2-jit-codegen` | 1.0.0 | 2026-12-03T13:14:07Z | 1.100 | MIT OR Apache-2.0 | 2 |
| `evm2-jit-context` | `degenbot-evm2-jit-context` | 1.0.0 | 2026-12-03T13:14:03Z | 1.100 | MIT OR Apache-2.0 | 2 |
| `evm2-jit-llvm` | `degenbot-evm2-jit-llvm` | 1.0.0 | 2026-12-03T13:13:58Z | 1.100 | MIT OR Apache-2.0 | 2 |
| `evm2-jit-runtime` | `degenbot-evm2-jit-runtime` | 1.0.0 | 2026-12-03T13:14:09Z | 1.100 | MIT OR Apache-2.0 | 2 |
| `evm2-inspectors` | *(not vendored)* | 1.0.0 | 2026-12-03T13:14:01Z | 1.100 | MIT OR Apache-2.0 | 2 |

Every crate's `num_versions = 2`: the reservation `0.0.0-reserved` created
2026-10-23 (the fact ADR-096 records) plus `1.0.0`. Nothing is yanked, and there is
no `1.0.1` or later — `max_version` and `newest_version` both equal `1.0.0`.
`evm2-database`, `evm2-precompiles` and `evm2-tx` do not exist (404), so no part of
upstream's code is packaged under a name this tree would have to learn.

The reservation `0.0.0-reserved` is still present and unyanked on all eleven
crates; a registry swap must therefore name `1.0.0` explicitly in the family
block rather than relying on "newest non-reserved" resolution, which is what a bare
`evm2 = "1"` does but a `version = "*"` would not.

### 2.2 Contents match the tagged source

Each `1.0.0` `.crate` was downloaded from
`https://crates.io/api/v1/crates/<name>/1.0.0/download` (E3) and its file
inventory compared with `git ls-tree -r v1.0.0 -- crates/<path>`
(E4), ignoring Cargo's own `Cargo.toml.orig`, `.cargo_vcs_info.json` and
`Cargo.lock`:

| crate | git-only files | crate-only files | note |
|---|---|---|---|
| `evm2` | 0 | 0 | |
| `evm2-macros` | 0 | 0 | |
| `evm2-jit` | 111 | 0 | the 9 nested subcrate directories, each published separately |
| `evm2-jit-backend` | 0 | 0 | |
| `evm2-jit-build` | 0 | 0 | zero dependencies; a build-script helper |
| `evm2-jit-builtins` | 0 | 0 | |
| `evm2-jit-codegen` | 7 | 0 | `src/tests/*.rs`, see below |
| `evm2-jit-context` | 0 | 0 | |
| `evm2-jit-llvm` | 0 | 0 | |
| `evm2-jit-runtime` | 0 | 0 | |
| `evm2-inspectors` | 0 | 0 | |

`evm2-jit-codegen`'s seven missing files are its in-crate test modules: the
workspace `exclude = [".github/", "benches/", "fuzz/", "tests/"]` pattern
`tests/` is unanchored in gitignore semantics, so it also drops `src/tests/`.
The library builds; only the published copy's own `#[cfg(test)]` modules are
unshippable, which for us changes nothing (this tree compiles the family as a pure
dependency and its parity suites are the behavioral gate).

### 2.3 The dependency graph is registry-complete

Per-crate dependency metadata from
`https://crates.io/api/v1/crates/<name>/1.0.0/dependencies` (E5) shows every
intra-family edge as a registry requirement — `evm2-jit` depends on
`evm2 ^1.0.0`, `evm2-jit-backend ^1.0.0`, `evm2-jit-build ^1.0.0` (kind
`build`), `evm2-jit-builtins ^1.0.0` (features `ir`), `evm2-jit-codegen`,
`evm2-jit-context`, `evm2-jit-runtime`, `evm2-jit-llvm ^1.0.0` (optional) — with
no `path` and no `git` edges anywhere in the graph.

Verified end to end: a scratch manifest declaring all ten crates at `1.0.0`
resolves and fetches entirely from `index.crates.io`, and `cargo metadata`
reports **no package with a non-registry `source`** other than the scratch package
itself (E6).

**Buildability on the declared MSRV:** with Rust **1.100.1** installed via rustup,
a consumer binary that references `evm2::SpecId` and `evm2_jit_codegen::ABI_VERSION`
and links all ten crates — including `evm2-jit` with `llvm` and `asm-keccak`
(the feature set `degenbot-simulation` enables) — compiles, links, and runs,
printing `OSAKA` and `8` (E6). So the published family is not merely
resolvable but actually buildable, and LLVM 23 (`llvm-sys 231`) resolves from the
registry as it already does here.

### 2.4 Release mechanics are CI-owned and reproducible from the tag

`.github/workflows/release.yml` at `v1.0.0` (E7) runs on a `v*` tag push,
asserts the tagged commit is on `main`, installs LLVM (because "the dry run builds
every crate, and `evm2-jit` builds against LLVM by default"), runs a
`cargo publish --dry-run` over every package, then publishes from a `release`
environment that requires reviewers, via trusted publishing (`id-token: write`,
no registry token). `release.toml` sets `shared-version = true`, `tag-prefix = ""`
and `publish = false` (publishing is CI's job), and the commit that introduced that
workflow is `72cfdb76` "ci: publish crates with trusted publishing (#1175)".

The dry-run leg is the reason publication completeness can be asserted at all: the
tag itself proves every crate in the family packaged.

---

## 3. Revision map

| what | revision | date | subject |
|---|---|---|---|
| vendored source (`rust/Cargo.toml` family block, `rust/vendor/README.md`) | `0a8a935c4ffe274a23cf8480f7a3a07015f3030e` | 2026-11-20 14:04:54 +0100 | perf(evm): reuse boxed inspectors and precompile providers (#1098) |
| upstream `v1.0.0` tag | `6ebb43443d0c93853dd94d1b9cfd6a5ee6a97e69` | 2026-12-03 13:05:26 +0000 | chore: release 1.0.0 (#1191) |
| upstream `origin/main` HEAD | `6ebb43443d0c93853dd94d1b9cfd6a5ee6a97e69` | same commit | — |

- `git rev-list --count 0a8a935c..v1.0.0` = **49 commits**.
- `git rev-list --count v1.0.0..origin/main` = **0** commits, and `v1.0.0` is an
  ancestor of `main`. **There is no unreleased work sitting above the release** —
  there is no additional upstream source beyond the release to assess.
- `v1.0.0` is the repository's **only** tag.
- The GitHub release body is one line — "First evm2 release. Pending blogpost." plus
  the contributor roll and a `commits/v1.0.0` changelog link (E1). There is no
  curated changelog in the tree (`CHANGELOG.md` does not exist at `v1.0.0`), so the
  commit list is the authoritative change record.
- In-range the project moved to `alloy-rs` (workspace `repository` field went
  `danipopes/evm2` → `alloy-rs/evm2`) and gained a Sigma Prime audit report:
  `audits/2026-10-sigma-prime-evm2-v1.0.pdf`, added by `5ee1db67`
  "docs(audits): add Sigma Prime EVM2 audit report (#1123)" (E4).

Sources: clone of `https://github.com/alloy-rs/evm2` (E4); `git log`,
`git tag`, `git rev-list`, `git cat-file` on that clone.

---

## 4. What changed between `0a8a935c` and `v1.0.0`

### 4.1 MSRV: 1.96 → 1.100 (the one hard blocker)

The workspace package table went `rust-version = "1.96"` → `"1.100"`
(`git diff 0a8a935c..v1.0.0 -- Cargo.toml`, E8). The reason is a single
commit, `9f3af840` "fix(evm): restore the inspector when a system call unwinds
(#1120)" (E9), whose message states it plainly:

> Also raises the MSRV to 1.100 and replaces the hand-written scope guards (system
> call inspector restore, EIP-7702 refund scope, fiber reset, JS tracer scopes, JIT
> timing and object capture) with `core::mem::DropGuard`.

`core::mem::DropGuard` was stabilized in **Rust 1.100.0 (2026-11-12)**, listed
under that release's stabilizations in the Rust project's own `RELEASES.md`
(E10); its tracking issue `rust-lang/rust#144426` was closed
2026-09-13 with the `S-tracking-ready-to-stabilize` label (E11). The
requirement is therefore genuine and forward-looking, not a typo or a placeholder.

Measured locally against this workspace's toolchain:

- `rust-toolchain.toml` pins `channel = "1.98.1"`; `rustc --version` =
  `1.98.1 (48a229cea 2026-09-01)`; `rust/Cargo.toml` declares
  `rust-version = "1.97"`.
- A scratch consumer of `evm2 = "1.0.0"` fails resolution-time with
  `error: rustc 1.98.1 is not supported by the following packages: evm2@1.0.0
  requires rustc 1.100` (cargo hard-errors on `rust-version`).
- Forcing past the check with `--ignore-rust-version` fails to compile: **8 ×
  `error[E0658]: use of unstable library feature drop_guard`** in
  `evm2-1.0.0/src/evm/mod.rs:1318`, `src/evm/system.rs:131`,
  `src/ethereum/eip7702.rs:114` (and five more). The floor is real, not advisory.
- With **1.100.1** (`rustc 1.100.1 (20ddd0171 2026-11-25)`, installed from
  `static.rust-lang.org`; the stable channel manifest dated 2026-11-27 reports
  `cargo 0.101.0`, E12) the whole family builds and runs.

Consequences for this repository, and the decision they force:

- The toolchain pin must move to ≥ 1.100, and the workspace MSRV (`1.97`,
  certified by CI's "MSRV (Rust 1.97)" job and asserted by the policy in
  `AGENTS.md`: "Do not raise the MSRV without an explicit
  dependency-compatibility decision") must move to 1.100 in the same change. That
  decision is the ADR-sized part of this migration; it is not a manifest edit.
- `ADR-089`'s recorded risk — "evm2's moving MSRV (every `cargo update` …)" —
  materialized exactly as written; the vendored pin was the thing holding the
  workspace at 1.97.
- Alternatives, for the record: stay vendored and re-vendor at `0a8a935c`'s
  successor minus `9f3af840` (re-introduces the unwind bug that commit fixes);
  or fork the two `DropGuard` call sites back into hand-written guards (same
  trade); or take the toolchain bump. Only the third keeps us on upstream source.

### 4.2 The downstream patch can move into our crate using only public API

Upstream still has no `Evm::read_account_info_async` at `v1.0.0` (E9), but the
method is not intrinsically an upstream patch. Its behavior decomposes into public
API operations that `degenbot-simulation` can own:

1. Check `overlay_db().bal_context.get_bal_account` so strict BAL coverage refuses
   before database I/O.
2. If `overlay_db().cache.accounts` has no entry, await the cold account read through
   `AsyncDb::inner_mut()` and the public `AsyncDatabase::get_account` method.
3. Insert the raw answer with `overlay_db_mut().insert_account_info` (or insert the
   cached absence), matching the cache population performed by upstream's
   `CacheDB::get_account`.
4. Finish through the official synchronous `Evm::read_account_info`, which applies
   the transaction overlay, normal cache handling, and BAL projection.

The only missing ingredient is concrete-type recovery after the EVM erases its
initial database. A downstream `AsyncAccountDb` can be non-generic at that seam by
boxing an internal object-safe async-database trait. Its methods still delegate to
upstream's unmodified `AsyncDb`. The async read helper recovers the adapter through
`NonStaticAny`: compare `type_id()` with `typeid::of::<AsyncAccountDb>()`, then use
the public `downcast_mut_unchecked` inside that checked invariant. A second small
borrowed adapter preserves the same capability for `sequence_evm`, which otherwise
changes the concrete database type to `&mut dyn DynDatabase`. The cost is one boxed
future per async database operation; no private evm2 item, dummy transaction, or
upstream patch is involved.

A throwaway consumer at `/tmp/evm2-downstream-adapter-proto` compiled and ran
against registry `evm2 = "=1.0.0"` on Rust 1.100.1 (E16). It proved the cold read
suspends and populates the cache, a second read does not hit the database, accepted
overlay writes take precedence, strict uncovered BAL reads fail without database
I/O, and the borrowed-EVM form reads successfully. The original two-file patch can
therefore be deleted rather than relocated into a fork.

### 4.3 Public API: one added item, one removed item, nothing else

Diffing every public item declaration in `crates/evm2/src` between the two revs
(`pub fn|struct|enum|trait|type|const|static|union|mod|use`, 954 items on each side,
E13) yields exactly:

| change | item | reachability | disposition here |
|---|---|---|---|
| **added** | `Evm::gas_params_mut(&mut self) -> &mut GasParams` | `evm2::Evm` | additive; panics if a frame is active or suspended; invalidates cached runner compatibility |
| **removed** | `evm2::utils::left_pad<const LEN>` | `pub mod utils` (`lib.rs:22`) | no caller in this tree — a grep of `rust/crates` finds only alloy's `B256::left_padding_from`, an unrelated method |

- **The JIT crates' public API is byte-for-byte unchanged**: diffing every
  `crates/jit` source file between the two revs for added or removed `pub` items
  returns nothing, and
  `evm2_jit_codegen::ABI_VERSION` is still `8` (`crates/jit/codegen/src/lib.rs:23`)
  on both sides — so existing AOT artifacts keep their key and are not invalidated
  by the *format* (codegen output may still differ; see 4.5).
- `Version` gained no fields in this range (`tx_total_gas_cap` predates
  `0a8a935c`); `BlockExecutionContext`, `Host`, inspector hooks,
  `MessageResult`, `InstrStop`, database traits and async database traits are
  untouched in the range.
- One consumer-facing **build knob** widened: `EVM2_DISPATCH_BACKEND` now accepts
  `match` alongside `auto|tco|packed|unpacked`, and `auto` on 64-bit non-wasm
  targets with `OPT_LEVEL != 0` resolves to `match` (was `packed`) on
  `x86_64`/`aarch64` (`crates/evm2/build.rs`, `65b6f7ef` "perf(interpreter): add
  match dispatch backend (#1016)", E14). Nightly builds still prefer `tco`;
  this workspace is stable, so post-swap the interpreter default changes from
  `packed` to `match`. That is a perf/behavior surface our parity and gas-decomposition
  suites are the gate for, and it is settable if we want to hold it still.

### 4.4 Behavior changes a consumer can observe

In dependency order of how likely we are to notice them:

1. **Default memory limit drops from `2^32-1` to 100 MiB per call frame**
   (`f5770bb8` "feat(evm): lower default memory limit to 100 MiB (#1126)";
   `const DEFAULT_MEMORY_LIMIT: u64 = 100 * 1024 * 1024`,
   `crates/evm2/src/version/mod.rs`; doc now says "for each call frame, not for the
   whole transaction"). Note this workspace **sets no memory limit anywhere** — a
   grep of `rust/crates` for `memory_limit` hits nothing outside the vendored tree —
   so after the swap production sequences inherit 100 MiB and a memory-hungry
   candidate would fail with `MemoryLimitOOG` where it previously succeeded.
2. **Memory expansion charges gas before the limit check, and `MemoryOOG` outranks
   `MemoryLimitOOG`** (`c62ba80c` "fix(evm): report the memory limit only for an
   affordable expansion (#1131)"; `Memory::resize_evm` now spends
   `gas_params.memory_cost` first, then checks `limit_reached`). Previously the
   limit was reported even when the frame could not afford the expansion. The
   failure halt reason can therefore change, while both halts still consume all frame gas.
3. **A borrowed inspector is now restored while unwinding**, and **moving the EVM
   out of `transact_with_inspector` aborts the process** (`9f3af840`,
   `9a9096f4` "fix(evm): abort when the EVM is moved out of
   transact_with_inspector (#1119)"). The abort is deliberate and reaches through
   `ScopedInspector::drop` via a `DropGuard` + `panic!` pair so it survives a
   caught unwind. Our composite inspector never moves the host, so this is
   defensive — but it converts a former memory-safety corner into a hard abort,
   which is the behavior we want if our hooks ever regress.
4. **EIP-3607 exempts EIP-7702 delegation designators only from Prague**
   (`a333991a`, `crates/evm2/src/ethereum/mod.rs`). Production sequences run at
   Osaka, where the exemption applies on both sides of the change; only pre-Prague
   fixtures could observe a difference.
5. **`MessageResultExt::final_refund` returns 0 when `max_refund_quotient == 0`**
   (`ef2fe947` "feat(evm): expose mutable gas parameters (#1130)", which also
   documents `gas_params_mut`). A quotient of 0 means "refunds disabled" and now
   returns before the division; no local caller passes zero.
6. **EIP-7928 (BAL) corrections** — an account removed by an earlier transaction in
   the block now reads as absent (`0b079aae` "fix(bal): read an account removed by
   an earlier tx as absent (#1124)"), and code-change hashes are reused from alloy
   (`3c8ad208`). We do not drive block-level BAL accounting, so this is upstream
   correctness we inherit cheaply.
7. **Perf/allocations, no API change:** the next transaction's log buffer is sized
   from the previous one (`b05b295d`), MODEXP skips padding when the modulus lies
   past the input (`69b05973`), and the `left_pad`/`right_pad`/arkworks padding
   helpers were rewritten onto `alloy_primitives::FixedBytes` (`e80df9c4`
   "refactor: remove roundabout idioms (#1133)").

### 4.5 JIT: no wire change, one codegen-budget fix

- `aa35de6b` "fix(jit): charge memory words to the fixpoint budget (#1173)" touches
  only `crates/jit/codegen/src/bytecode/passes/block_analysis.rs` (+97/−). It
  changes how the memory analysis accounts words against its fixpoint budget, i.e.
  which programs the JIT decides it can compile — a coverage/timing effect, not a
  semantic one. Our `jit_spine` / `frame_replay_jit` fail-soft and verdict-parity
  gates are exactly the right net for it.
- The rest of the JIT range is mechanical `DropGuard` conversion
  (`crates/jit/codegen/src/compiler/mod.rs`, `crates/jit/llvm/src/lib.rs`), an
  inlined helper removal in `crates/jit/runtime/src/runtime/out_of_process.rs`, and
  `checked_div/checked_rem` in `crates/jit/builtins/src/lib.rs`. `ABI_VERSION`
  stays 8, the artifact store keys unchanged, and `RuntimeConfig`/`Tuning` shapes are
  untouched.

### 4.6 Dependency floors, features, and packaging deltas

- **Feature sets are identical between the two revs**: the manifests of
  `crates/evm2`, `crates/macros` and every `crates/jit/**` crate are byte-identical
  at `0a8a935c` and `v1.0.0` (E8), so `1.0.0`'s published defaults
  are upstream's, unchanged: `evm2` defaults include the native
  precompile backends `gmp`, `bn254-mcl`, `p256-aws-lc-rs`, which this repository's
  build contract forbids — the family block's existing `default-features = false`
  plus each member's explicit `asm-keccak/blst/secp256k1/serde/c-kzg/…` list is what
  keeps parity, and it must stay.
- **Dependency requirements barely moved**; nothing new is pulled in relative to the
  vendored manifest. Workspace-level in-range bumps: `alloy-eip7928` 0.4.11 → 0.4.12,
  `alloy-rpc-types-trace` 2.0.4 → 2.7.0 (inspectors only), `serde_json`
  1.0 → 1.0.151, plus an arkworks update (`2c97a1ea` "chore(deps): update arkworks
  and drop the algebra patch (#1179)") that **removed** the repo's
  `[patch.crates-io]` git pins on `ark-*`. Our tree never carried that patch (the
  vendored manifests materialized registry requirements) and `rust/Cargo.lock`
  already resolves `ark-*` 0.6.0 from the registry with **zero `git+` sources in
  the lockfile** (E15).
- **Manifest deltas worth naming:** the family's workspace version moved
  `0.1.0` → `1.0.0` (our vendored rewrite pins the family at the workspace's
  lockstep `0.6.0-alpha.21`, so the registry swap's `version` key becomes
  `"1.0.0"`), and the `repository` field moved to `alloy-rs/evm2`.
- **Release profile note:** `3f0d6592` adds `debug = "line-tables-only"` to the
  workspace's `[profile.dev]` — upstream's own workspace profile, not shipped in any
  published manifest, so it does not reach us.
- **Packaging note:** our vendored manifests carry the *resolved* version floors
  (e.g. `alloy-primitives = "1.7.3"`, `object = "0.41"`) whereas the published
  manifests carry upstream's declared floors (`"1.5.7"`, `"0.40"`). Both are caret
  requirements and the local lock already resolves above both
  (`alloy-primitives 1.7.3`, `alloy-consensus 2.6.1`, `alloy-eips 2.6.1`,
  `alloy-eip7928 0.4.13`, `syn 3.0.10`, `k256 0.14.0`, `sha2 0.11.2`,
  `llvm-sys 231.0.2` — E15), so the swap changes the family's lock entries
  and nothing else.

### 4.7 The thirteen commits that matter, and the 36 that do not

Of the 49 commits, these touch `crates/evm2`, `crates/macros` or `crates/jit`
(or their manifests) in a way a consumer can meet:

| commit | subject | where |
|---|---|---|
| `9a9096f4` | fix(evm): abort when the EVM is moved out of `transact_with_inspector` (#1119) | `evm/mod.rs` |
| `9f3af840` | fix(evm): restore the inspector when a system call unwinds (#1120) + MSRV 1.100 | `evm/mod.rs`, `evm/system.rs`, `ethereum/eip7702.rs`, `evm/async.rs`, jit |
| `f5770bb8` | feat(evm): lower default memory limit to 100 MiB (#1126) | `version/mod.rs` |
| `c62ba80c` | fix(evm): report the memory limit only for an affordable expansion (#1131) | `interpreter/memory.rs` |
| `ef2fe947` | feat(evm): expose mutable gas parameters (#1130) | `evm/mod.rs`, `interpreter/host.rs`, `memory.rs` |
| `a333991a` | fix(evm): exempt EIP-7702 designators from EIP-3607 only from Prague (#1107) | `ethereum/mod.rs` |
| `65b6f7ef` | perf(interpreter): add match dispatch backend (#1016) | `build.rs`, `interpreter/dispatch/**`, `version/opcode_config.rs`, `evm/config.rs` |
| `b05b295d` | perf(state): size the next log buffer from the previous transaction (#1057) | `evm/state/mod.rs` |
| `0b079aae` | fix(bal): read an account removed by an earlier tx as absent (#1124) | `evm/bal`, `evm/db/cache.rs` |
| `3c8ad208` | perf(bal): reuse alloy code change hashes (#1113) | `bytecode/mod.rs`, `evm/bal/changes.rs` |
| `e80df9c4` | refactor: remove roundabout idioms (#1133) | precompiles, `utils.rs`, `gas_params.rs` |
| `69b05973` | perf(precompiles): skip modexp padding when the modulus is past the input (#1127) | `precompiles/modexp.rs` |
| `aa35de6b` | fix(jit): charge memory words to the fixpoint budget (#1173) | `jit/codegen/.../block_analysis.rs` |

The remaining 36 are: ~20 `evm2-inspectors` tracing/tracer commits (`af2a4029`,
`b183a2fa`, `7c9f3b6d`, `863edf14`, `e96fa029`, `c6de31d0`, `39e30c25`,
`6bfc9174`, `fb224d98`, `53d7f512`, `01e66c7d`, `d731eecf`, `07ec08a8`,
`7ae1fa91`, `7efa8bf5`, `1c76bd15`, `91e3cb1a`, `177792de`, `576019c7`,
`c982e60b`, `1db9c9fb`, `b7349bac`, `17d6fa62`, `bed4d2eb`, `b263a5cb` —
all in `crates/inspectors`, which this tree does not vendor and does not use);
CI/dependency/CI-machinery commits (`bb84d01b`, `58ec43ab` — a `url 2.5.9`
lockfile bump for RUSTSEC-2026-0592, `167016d2`, `632ed98d`, `72cfdb76`,
`97d287bc`, `2c97a1ea`); the CLI/fuzzer fix `e3d5ec1c`; the audit doc
`5ee1db67`; the dev-profile tweak `3f0d6592`; and the release commit
`6ebb4344`.

---

## 5. Migration blockers, ranked

**B1 — Toolchain and MSRV (resolved by the accepted 1.100 migration).** `evm2 1.0.0` requires
rustc ≥ 1.100 because of `core::mem::DropGuard`; the tree formerly pinned 1.98.1
and declared MSRV 1.97. The completed cutover changed `rust-toolchain.toml` to
`1.100.1`, workspace `rust-version` to `1.100`, the CI MSRV job to 1.100, and the
explicit dependency-compatibility decision that `AGENTS.md` requires for an MSRV
raise. Proven: 1.98.1 refuses at resolution and fails `E0658` past it; 1.100.1 builds
the entire family.

**B2 — Downstream `AsyncAccountDb` (implemented).** The adapter uses the public-API
decomposition in section 4.2. Async sequences construct it directly, while the
borrowed `SequenceDatabase` wrapper preserves throwaway EVM support. Cold-read,
accepted-overlay, strict-BAL, and in-place/throwaway parity tests pass. The registry
package needs no patch and `rust/vendor` is deleted completely.

**B3 — 100 MiB per-frame memory limit accepted deliberately.** Nothing in
`rust/crates` overrides the new upstream default, so the cutover inherits it as an
intentional behavior change rather than pinning the former approximately 4 GiB
allowance. Offline simulation and parity suites plus the live evm2 fork-truth
leg exercise this configuration.

**B4 — Feature parity must be preserved by declaration, not by luck.** Published
defaults pull GMP/MCL/aws-lc natives. The family block's `default-features = false`
plus explicit per-member feature lists is the contract; the swap must not "simplify"
those entries.

**B5 — Lockfile churn is limited to the family and `object`.** The ten renamed
family entries become upstream 1.0.0 registry packages. Upstream `evm2-jit-llvm`
requires `object ^0.40`, so the lock moves `object` 0.41.0 → 0.40.0 rather than
retaining the vendored manifest's materialized 0.41. No git sources or forbidden
GMP/MCL precompile backends entered the graph; `aws-lc-rs` remains only through the
existing TLS path, not evm2.

**B6 — Bookkeeping completed.** (ADR-096 "The switch",
`rust/vendor/README.md`): the family block uses `version = "1.0.0"` with
`package =`/`path =` dropped; `rust/vendor/` is deleted; the ten names are removed from `EXPECTED_NAMES` in
`rust/crates/facade/degenbot/tests/architecture_gates.rs`; the `docs/capabilities.md`
row, the `scripts/hooks/comment-hygiene.sh` and `prek.toml` exclusions, the
`scripts/vendor_members.sh` call sites, and `scripts/rust_analyzer_check.sh` with its
`.vscode/settings.json` wiring. `ADR-009`'s lockstep set no longer includes the
registry family, so publication planning reports no drift.

**B7 — No source-drift risk at the selected release.** HEAD == tag and zero commits above the
release. Moving the pin to `v1.0.0` and tracking `main` are the same act until
upstream lands the first post-1.0.0 commit.

---

## 6. Certification boundary

The source audit cannot prove the absence of every behavioral divergence, so the
repository gates remain the behavioral authority. Offline certification is complete:
`just test` passed 8,532 Rust tests and 4,305 Python tests; the canonical Cargo and
doc-test lane, the 1.100.0 MSRV check, 8,542 feature-lane tests, and 44 no-domain
binding tests also passed. Live certification passed 152 live-RPC tests and all
15 evm2 fork-truth tests against reth.

---

## Evidence

- **E1** — GitHub release `v1.0.0`: `https://api.github.com/repos/alloy-rs/evm2/releases`
  (`tag_name: v1.0.0`, `published_at: 2026-12-03T13:14:33Z`, body "First evm2 release.
  Pending blogpost."). ✓ retrieved 2026-12-03.
- **E2** — crates.io crate metadata, one request per crate:
  `https://crates.io/api/v1/crates/{evm2,evm2-macros,evm2-jit,evm2-jit-backend,evm2-jit-build,evm2-jit-builtins,evm2-jit-codegen,evm2-jit-context,evm2-jit-llvm,evm2-jit-runtime,evm2-inspectors}`.
  Fields used: `max_version`, `newest_version`, `num_versions`, `versions[].num`,
  `versions[].created_at`, `versions[].yanked`, `versions[].rust_version`,
  `versions[].license`, `versions[].features.default`. `evm2-database`,
  `evm2-precompiles`, `evm2-tx` → HTTP 404. ✓
- **E3** — `.crate` tarballs:
  `https://crates.io/api/v1/crates/<crate>/1.0.0/download` (11 downloads; sizes
  1.9 kB `evm2-jit-build` … 491 kB `evm2`). ✓
- **E4** — Repository clone: `git clone https://github.com/alloy-rs/evm2`
  → HEAD `6ebb43443d0c93853dd94d1b9cfd6a5ee6a97e69`; `git tag --list` → `v1.0.0`;
  `git for-each-ref refs/tags` → `v1.0.0 2026-12-03 13:05:26 +0000 6ebb4344`;
  `git ls-tree -r --name-only v1.0.0` (file inventories, `audits/2026-10-sigma-prime-evm2-v1.0.pdf`). ✓
- **E5** — crates.io dependency metadata:
  `https://crates.io/api/v1/crates/<crate>/1.0.0/dependencies` (11 requests). Every
  intra-family edge `^1.0.0`, kind `normal` or `build`, no path/git. ✓
- **E6** — Local consumer experiment (scratch manifest outside the tree,
  `/tmp`): (a) with the pinned `rustc 1.98.1`, `cargo build` →
  `error: rustc 1.98.1 is not supported by the following packages: evm2@1.0.0
  requires rustc 1.100`; (b) `cargo build --ignore-rust-version` →
  `error[E0658]: use of unstable library feature 'drop_guard'` ×8; (c) with
  `rustc 1.100.1 (20ddd0171 2026-11-25)`, a binary linking all ten crates
  (`evm2-jit` with `llvm`+`asm-keccak`) builds and runs, printing
  `OSAKA` and `8`; (d) `cargo metadata` shows no non-registry `source` in the
  resolved graph. ✓
- **E7** — `.github/workflows/release.yml` and `release.toml` at
  `v1.0.0` (`git show v1.0.0:...`); introduced by `72cfdb76`.
- **E8** — Manifest diffs in the clone:
  `git diff 0a8a935c..v1.0.0 -- Cargo.toml` (version, `rust-version`, repository,
  `[patch.crates-io]` removal, `[profile.dev] debug`, dependency floors), and
  `git diff 0a8a935c..v1.0.0` restricted to the ten vendored crate manifests,
  which prints nothing at all → the feature and dependency tables are unchanged.
- **E9** — `git show 9f3af840` (commit message, MSRV hunk, `DropGuard`
  hunks); `git show 9a9096f4`; `git grep -n read_account_info_async v1.0.0 -- crates/`
  → no hits; `git grep -n 'fn transact_async' v1.0.0` → `crates/evm2/src/evm/mod.rs:1481`;
  `git grep -n 'fn account_info_untracked' v1.0.0` → `crates/evm2/src/evm/state/mod.rs:708`;
  `git diff 0a8a935c..v1.0.0 -- crates/evm2/src/evm/async.rs` (10 lines, `ResetCurrentFiber` → `DropGuard`).
- **E10** — Rust release notes:
  `https://raw.githubusercontent.com/rust-lang/rust/1.100.0/RELEASES.md` — header
  "Version 1.100.0 (2026-11-12)"; stabilizations list includes
  "`core::mem::DropGuard`".
- **E11** — `https://api.github.com/repos/rust-lang/rust/issues/144426`
  — "Tracking Issue for `core::mem::DropGuard`", `state: closed`, `closed_at:
  2026-09-13T08:49:41Z`, labels `C-tracking-issue`, `T-libs`,
  `S-tracking-ready-to-stabilize`.
- **E12** — `https://static.rust-lang.org/dist/channel-rust-stable.toml`
  — `date = "2026-11-27"`, `pkg.cargo.version = "0.101.0 (3acc79c0c 2026-11-05)"`,
  artifact URLs under `/dist/2026-11-27/cargo-1.100.1-…`; rustup install of
  `1.100.1` reports `rustc 1.100.1 (20ddd0171 2026-11-25)`.
- **E13** — Public-item inventory diff, `crates/evm2/src` at
  `0a8a935c` vs `v1.0.0` (`git archive` of each rev, then a `pub fn|struct|enum|trait|type|const|static|union|mod|use`
  extraction; 954 items each side): removed `pub fn left_pad`; added
  `pub fn gas_params_mut`. `pub mod utils;` at `crates/evm2/src/lib.rs:22`.
- **E14** — `git show v1.0.0:crates/evm2/build.rs` and
  `git diff 0a8a935c..v1.0.0 -- crates/evm2/build.rs` (`DispatchBackend::Match`,
  `EVM2_DISPATCH_BACKEND=match`, `target_prefers_match`); `git grep -n dispatch_match v1.0.0`.
- **E16** — Downstream public-API adapter prototype:
  `/tmp/evm2-downstream-adapter-proto`, with `evm2 = "=1.0.0"` and no path/git/patch
  dependency. `just run` builds on Rust 1.100.1 and exercises cold cache population,
  cache hits, accepted overlay precedence, strict BAL refusal without I/O, and a
  borrowed sequence EVM. The prototype uses only public evm2 items.
- **E17** — Cutover integration: Cargo metadata reports 40 workspace members and
  all ten evm2 family packages at registry 1.0.0. `just test` passed 8,532 Rust
  tests (49 skipped) and 4,305 Python tests (67 skipped), plus executor-offline and
  consumer probes. `just test-rust` passed the Cargo workspace, doc-test, and
  release-profile legs; `just check-msrv` passed on exact Rust 1.100.0. The feature
  matrix passed 8,542 tests, and the no-domain binding lane passed 44.
  `just test-fork` passed 152 live-RPC tests (one skipped) and all 15 live evm2
  fork-truth tests against reth. `just lint-rust-check` reports 32 publishable
  members with no cycle or lockstep drift. `cargo tree -i gmp-mpfr-sys` and
  `cargo tree -i mcl_rust` report no matching packages.
- **E15** — `rust/Cargo.lock` (local): resolved
  `alloy-primitives 1.7.3`, `alloy-consensus 2.6.1`, `alloy-eips 2.6.1`,
  `alloy-eip7928 0.4.13`, `ark-* 0.6.0` (registry sources), `k256 0.14.0`,
  `p256 0.14.0`, `sha2 0.11.2`, `syn 3.0.10`, `ruint 1.21.1`, `llvm-sys 231.0.2`;
  `grep -c 'source = "git+' Cargo.lock` → 0; the former ten `degenbot-evm2*`
  entries at `0.6.0-alpha.21` are absent, and the upstream family resolves at 1.0.0.

Commit hashes above are abbreviated forms of commits reachable in the E4 clone;
`git log --oneline 0a8a935c..v1.0.0` is the authoritative full list.
