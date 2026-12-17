# LLVM 23 on the release builders

The shipped Python extension links the evm2 JIT on Linux, and the JIT links
LLVM 23. The JIT is an **explicit opt-in feature** (`evm2-jit`) on both
consumers. Only the Linux wheel and dev-extension configurations enable it, so
an LLVM 23 toolchain is a **hard requirement of those builds** — release wheels
and the Linux dev extension included — and of none in ordinary workspace/default
builds, CI lint/MSRV/test jobs, or macOS/Windows builds. This page is the
operator side of that requirement: where it lands, the change that provisions it,
and the measurements behind the choices.

## The requirement, exactly

`degenbot-simulation`'s `evm2-jit` feature turns on `evm2-jit-llvm`, which
depends on `llvm-sys` — locked at **231.0.2**, i.e. LLVM 23.1
(`rust/Cargo.lock`). Both consumers expose it as an **explicit opt-in feature**
and keep it out of their defaults:

```toml
# rust/crates/shells/degenbot-python/Cargo.toml (the umbrella's copy forwards
# `degenbot-simulation/evm2-jit` directly, without `simulation`)
evm2-jit = ["simulation", "degenbot-simulation/evm2-jit"]
```

The Linux wheel and dev-extension configurations enable `evm2-jit` explicitly
(`scripts/build_extension.sh` on Linux; the Linux entries in the release wheel
matrix). Ordinary workspace/default builds, clippy, MSRV, CI test jobs, and
macOS/Windows builds have no `evm2-jit`, `evm2-jit-llvm`, or `llvm-sys` node in
the graph at all.

`llvm-sys`'s build script discovers a toolchain in exactly two places:

| Mechanism | Detail |
| --- | --- |
| `$LLVM_SYS_231_PREFIX` | `llvm-config` must live at `$PREFIX/bin/`. The number is the **crate's** major version (`231`), not the LLVM major — `LLVM_SYS_23_PREFIX` and `LLVM_SYS_230_PREFIX` are both ignored. |
| `PATH` | Probing order: `llvm-config-23`, `llvm-config23`, `llvm23-config`, `llvm-config-23.1`, `llvm-config231`, `llvm-config`. |

Version acceptance (non-strict mode): LLVM **>= 23.1**. When the prefix variable
is set, `PATH` is not consulted. `pkg-config`, CMake, and distro tags play no
part, so "an LLVM is installed" is not the same as "llvm-sys can find it".

The devcontainer satisfies this through Fedora 45's `llvm-devel`
(`llvm-config-23` → 23.1.x as of the Fedora 45 image in use, prefix `/usr/lib64/llvm23`, with `/usr/bin/llvm-config-23` on `PATH` — which is what the distro-first probe finds).

## Where the requirement lands

| `release.yml` job | Compiles LLVM-linked code | Provisioned by this change |
| --- | --- | --- |
| `validate-branch` | no | — |
| `ci` (`uses: ./ci.yml`) | only `python-wheel` (Linux dev wheel plus the release-equivalent feature check) — default/workspace lint, MSRV, test, publish dry-run, and Python matrix jobs stay LLVM-free | yes in `python-wheel` via `.github/actions/llvm23` |
| `build-wheels` (Linux x86_64, Linux aarch64) | yes — inside the manylinux container | yes |
| `build-wheels` (macOS universal2, Windows MSVC) | **no** — the matrix does not enable `evm2-jit`, so they are JIT-less | — |
| `build-sdist` | no — packages sources only | — |
| `test-wheels` | no — installs the already-linked wheel | — |
| `publish-crates-io` | **no** — the published umbrellas build default features, which exclude the explicit `evm2-jit` feature | — |
| `publish-to-pypi` / `publish-to-test-pypi` / `github-release` | no | — |

Two of those are easy to miss and both would have failed the next release before
any publish: the crates.io verify leg (a *dry-run* still builds) and the `ci`
gate job that the release runs first.

## The change

### `scripts/provision-llvm23.sh` (new)

One provisioning primitive, used by both kinds of consumer:

```bash
eval "$(scripts/provision-llvm23.sh --system-deps)"   # containers / before-scripts
scripts/provision-llvm23.sh --system-deps --github-env # runner steps ($GITHUB_ENV)
scripts/provision-llvm23.sh --check                    # assert discovery resolves 23.x
scripts/provision-llvm23.sh --check-static-lib PATH     # assert a zstd archive is -fPIC
```

It pins LLVM **23.1.4** and the tarball's sha256 (taken from the release's
published build attestation):

| Asset | sha256 |
| --- | --- |
| `LLVM-23.1.4-Linux-X64.tar.xz` | `25d814fda50d5fb0084b42be09605d8b1595d49d5e2e03a3345d7e112ff6f9f3` |
| `LLVM-23.1.4-Linux-ARM64.tar.xz` | `9b27cf263d711aa6ebfd4045ab241d947bd09b3cd19ffa5728f48a80c9eb3a91` |

Four behaviours are load-bearing:

1. **The prefix variable is derived from the lock.** It reads `llvm-sys`'s major
   from `rust/Cargo.lock` and refuses to run when that crate targets a different
   LLVM major than the pinned tarball — a crate bump cannot silently leave the
   variable stale.
2. **A subset extraction**, not the whole tarball: `bin/llvm-config`, `include/`,
   `lib/libLLVM*.a`, and `lib/libPolly*.a` (~0.57 GiB) instead of ~8 GiB.
   `libPolly*.a` matters: `llvm-config --libs` names Polly outside the `LLVM*`
   component set, and the link fails with `could not find native static library
   'Polly'` without it.
3. **`--system-deps`** installs the archives the static link pulls in
   (`zlib, libzstd, ncurses, libxml2, libffi`). The zstd *static* archive is the
   one no package manager reliably supplies: a Debian layout ships it in
   `libzstd-dev`, while EL9 — the manylinux floor these wheels ship on — carries
   it in no enabled repository (`libzstd-devel` installs only the shared object,
   and no `libzstd-static` package exists; checked against the AlmaLinux 9
   AppStream file lists). So the script builds the pinned zstd release from
   source when the image ships no archive — 9 s measured — and the manylinux
   legs could not link without it. That build passes `-fPIC`, and whichever
   archive the script settles on — shipped or built — is proved
   position-independent before the linker sees it: the archive is linked into
   the extension's *shared object*, and zstd's own `libzstd.a` target builds
   non-PIC objects. See the PIC measurement below.
4. **Recorded-path repair.** `llvm-config --system-libs` from the prebuilt prints
   its own build host's absolute path — `/usr/lib/x86_64-linux-gnu/libzstd.a` —
   and `llvm-sys` panics unless that path is a file where the build runs:

   ```
   thread 'main' panicked at llvm-sys-231.0.2/build.rs:383:
   Unable to parse result of llvm-config --system-libs: /usr/lib/x86_64-linux-gnu/libzstd.a
   ```

   The script links each such recorded path at the archive the machine actually
   ships. Without it, *every* Linux build with the prebuilt fails, on any distro
   layout that is not the tarball's own.

### `release.yml` (modified)

- `build-wheels` matrix: `manylinux: 2_28` → **`2_34`** for both Linux entries,
  because the prebuilt cannot run or link on glibc 2.28 (measurements below).
  **Ratified by the operator 2026-10-31**: the glibc-2.34 install floor ships;
  if a real user on an older distro appears, the dual-wheel fallback (a
  JIT-less `2_28` wheel — the interpreter fail-soft makes it functional) is the
  response, not a revert.
- The aarch64 entry moves to the **`ubuntu-24.04-arm`** runner (the platform
  `test-wheels` already uses) so the manylinux container runs natively; linking
  the LLVM archives is minutes of linker work that QEMU emulation would multiply.
  maturin-action maps `2_34` only for x86_64/i686, so the image is named
  explicitly (`quay.io/pypa/manylinux_2_34_aarch64`). The now-unused
  `Set up QEMU` step is removed.
- The maturin step gains `before-script-linux`, which maturin-action splices into
  the same shell as the `maturin` invocation, so the script's exports reach the
  build:

  ```yaml
  before-script-linux: |
    set -eo pipefail
    eval "$(bash scripts/provision-llvm23.sh --system-deps)"
    bash scripts/provision-llvm23.sh --check
  ```

- `publish-crates-io` needs **no** LLVM provisioning now: `evm2-jit` is excluded
  from the default features of the published umbrellas, so the crates.io verify
  build stays interpreter-only and LLVM-free.
- The macOS and Windows legs carry **no LLVM provisioning and build no LLVM**:
  with `evm2-jit` not enabled on those entries (decision below), their wheels are
  interpreter-only.

### `ci.yml` (applied) and `.github/actions/llvm23`

Only the Linux wheel job needs the toolchain, so the provisioning steps live in
one composite action (`.github/actions/llvm23`) used by `python-wheel`, which
builds the extension wheel and runs `check-rust-extension-release`. `rust-lint`,
`rust-test`, `msrv`, `stub-drift`, `rust-artifacts`, and the Python matrix
`python` job all compile default/workspace features without `evm2-jit` and
provision no LLVM. `rust-release-tests` and `rust-policy-lanes` remain JIT-free
as well.

The action is **distro-first**: it probes for a `llvm-config-23` already on
`PATH` and, when one answers LLVM 23, exports that directory and skips the
prebuilt cache entirely. Otherwise it restores the cache and the script falls
back to the pinned tarball. That keeps the Ubuntu runner path unchanged while
making a Fedora-based job work with no tarball at all.

### Why not a newer runner image

The hosted Ubuntu images do not carry LLVM 23, so a `runs-on` bump cannot
replace the prebuilt. Measured from `actions/runner-images`' image manifests
(2026-11-16):

| Image label | Clang/LLVM shipped | Satisfies `llvm-sys` 231 (LLVM >= 23.1)? |
| --- | --- | --- |
| `ubuntu-24.04` (`ubuntu-latest`) | 16.0.6, 17.0.6, 18.1.3 | no |
| `ubuntu-26.04` | 20.1.8, 21.1.8, 22.1.2 | no |

Fedora 45's `llvm-devel` does (`llvm-config-23` → 23.1.x), which is why the
devcontainer uses it and why a Fedora container is the supported route to
dropping the prebuilt from a job. The distro-first probe above means such a
container needs no action or script change, only its own prerequisites (git,
curl, tar, a C toolchain) installed.

## Evidence (measured on the devcontainer, 2026-10-31)

**The prebuilt cannot run on manylinux_2_28.** From the extracted 23.1.4 tarball:

| Measurement | Result |
| --- | --- |
| `bin/llvm-config` max required glibc symbol version | `GLIBC_2.34` |
| `__libc_single_threaded` (glibc 2.32+) references in `libLLVM*.a` | 250 undefined references |
| manylinux_2_28 glibc | 2.28 → cannot run `llvm-config`, cannot link the archives |
| manylinux_2_34 glibc | 2.34 → satisfies both |

**Discovery through the prefix variable works end to end.** With the official
tarball extracted to `/tmp/llvm23/prefix`:

```
$ LLVM_SYS_231_PREFIX=/tmp/llvm23/prefix just build-rust-extension
...
   Compiling llvm-sys v231.0.2
   Compiling evm2-jit-llvm v0.1.0 (https://github.com/alloy-rs/evm2?branch=main#86fa2648)
   Compiling degenbot_rs v0.6.0-alpha.19 (/workspaces/degenbot/rust/crates/shells/degenbot-python)
    Finished `dev` profile [optimized + debuginfo] target(s) in 58.69s
```

The extension links LLVM statically: `rust/target/debug/libdegenbot_rs.so` grows
to 311 MB unstripped (a pre-flip build of the same profile is 250 MB). Wheel size
is worth a look on the first release run — that growth lands in the shipped
artifact.

**The whole provisioning path works as CI will run it.** From an empty
`LLVM23_ROOT`, `scripts/provision-llvm23.sh --system-deps` installed the dev
packages, downloaded the .tar.xz, verified its sha256, extracted the subset, and
printed the exports; `eval` then put the script's `llvm-config` (23.1.4) first on
PATH, and the same tree built and linked:

| Command (under the script's exports) | Result |
| --- | --- |
| `just build-rust-extension` | `Finished dev profile … in 14.13s` (warm; 58.69s cold) |
| `just check-rust-extension-release` | `Finished release profile [optimized] … in 27.79s` |
| `just check-rust-consumer` | `Finished dev profile … in 6.03s` — measured before the explicit feature change; the umbrella now builds without `evm2-jit`, matching the crates.io verify shape |

`--check` reports `discovered /tmp/…/bin/llvm-config (LLVM 23.1.4)`, and stdout
carries the two `export` lines and nothing else, so `eval "$(…)"` cannot trip
over a package manager's chatter.

The failure mode without provisioning, for calibration (both reproduced here):

```
Unable to parse result of llvm-config --system-libs: /usr/lib/x86_64-linux-gnu/libzstd.a   # recorded-path repair missing
could not find native static library 'Polly'                                              # subset missing libPolly*.a
```

**The PIC requirement, measured on the `v0.6.0a19` wheel build.** The first
x86_64 manylinux leg to link LLVM died 19 minutes in, while the aarch64 leg of
the same matrix linked the same LLVM archives successfully:

```
rust-lld: error: relocation R_X86_64_32S cannot be used against local symbol; recompile with -fPIC
>>> defined in /usr/lib/x86_64-linux-gnu/libzstd.a(zstd_decompress_block.o)
```

That path is the symlink `--system-deps` had just created at the archive it
built, and the archive was `make libzstd.a` with no `-fPIC`: x86_64 `-fno-pic`
code addresses data absolutely, which no shared object may contain. aarch64
escapes the same flag because its default code generation addresses data
PC-relatively, so the same archive carries no text relocation there. Counting
relocations is the direct check — 1.5.7's default build carries 1161
`R_X86_64_32/32S`, `CFLAGS="-O3 -fPIC"` carries none — and
`--check-static-lib PATH` is that count, run over both candidate archives.

**Why not another source.** `apt.llvm.org` ships Debian/Ubuntu packages only
(the manylinux images are RPM-based) and its binaries carry the same glibc 2.35+
floor. EL repos carry no LLVM 23 (`llvm-toolset` is 17.x). pypa publishes no
`manylinux_2_39_x86_64` (only aarch64/riscv64), so 2.34 is the newest tag a
prebuilt LLVM 23 can live under. A source build is 45–90+ minutes of the
120-minute job budget on a 4-core runner, versus a ~2-minute download.

## The decision: the JIT ships on Linux only — DECIDED 2026-10-31

Both legs compiled the JIT before the decision, and neither can be provisioned as
things stand:

- **macOS universal2** needs LLVM 23 for *both* slices. The LLVM project publishes
  `LLVM-23.1.4-macOS-ARM64.tar.xz` and no x86_64 macOS build at all, and
  Homebrew's `llvm` bottles are single-architecture, so a universal2 link has no
  x86_64 toolchain to consume.
- **Windows MSVC** has a published tarball
  (`clang+llvm-23.1.4-x86_64-pc-windows-msvc.tar.xz`), but the JIT's compiled
  artifact loader is ELF-only (`object` is pulled with `features = ["read_core",
  "elf"]` in `evm2-jit-llvm/Cargo.toml`), so a Windows wheel would carry a JIT
  that cannot load a program.

**The operator decided on 2026-10-31: the JIT ships on Linux only.** It is now
an explicit opt-in feature in both consumers (amended 2026-12-17: the earlier
target-scoped default was removed), so the Linux wheel/dev extension enables it
explicitly and default/workspace builds stay LLVM-free. The runner code needs no
separate `cfg` because it is already gated on the `evm2-jit` feature — the
interpreter is the feature-off path, unchanged.

What that means for the wheels:

- **Linux (x86_64, aarch64)** — the release matrix adds `evm2-jit` explicitly,
  the manylinux container provisions LLVM 23, and the wheel carries the JIT.
- **macOS universal2 / Windows MSVC** — the matrix passes only
  `pyo3/extension-module`, so no `evm2-jit`, `evm2-jit-llvm`, or `llvm-sys` node
  exists, no LLVM provisioning, interpreter-only wheels. The schema key keeps its
  default (`sim_jit = true`) and the fail-soft semantics already handle a build
  with no runner: every frame interprets, no verdict moves.
- Ordinary Linux workspace/default builds (clippy, MSRV, tests, CI lint/test
  jobs) also stay LLVM-free because `evm2-jit` is not in the default feature set.

Rejected, in ascending cost, for the record:

1. **macOS: drop universal2** for per-arch wheels, and build an x86_64 LLVM 23
   from source for the Intel slice (or drop Intel). Cheapest is arm64-only, at
   the cost of Intel users on the previous wheel.
2. **Build LLVM 23 from source on both platforms** and cache it. Correct, and
   hours per cold build.

Both bought a JIT on platforms where its compiled-artifact loader (ELF-only)
cannot run a program; the Linux-only ship matches the JIT's actual reach.

## Operator steps

1. **Merge** `scripts/provision-llvm23.sh` and the `release.yml` change as one
   tree (no partial staging — the pre-commit formatter owns the diff).
2. **Land the `ci.yml` provisioning** (snippet above). The release's first job
   calls it; without it the pipeline stops at the CI gate.
3. **The macOS/Windows question is decided** (above): those legs build JIT-less,
   so no operator action and no provisioning is owed for them.
4. **No new secrets or permissions.** Provisioning is a shell step over public
   release assets; no action pins change, and `permissions: contents: read`
   still suffices.
5. **Tag after the merge.** `workflow_dispatch` resume of an *older* tag keeps
   working for the crates leg (it takes the script from `origin/main`) but not
   for the wheel legs, whose tree predates the script.
6. **Watch on the first run**: Linux wheel size (statically linked LLVM), the
   Linux `build-wheels` job duration (download ~2 min + a many-minute static
   link), and runner disk (the subset extraction is ~0.6 GiB; the tarball itself
   ~1.9 GiB).
