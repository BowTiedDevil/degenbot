# ADR-116: The devcontainer runs the distro's Rust instead of a rustup-managed stream

**Status: accepted (implemented).** Scope: devcontainer toolchain
provisioning. The devcontainer's rustup stream — a pinned 1.100.1 default plus
a 1.100.0 MSRV toolchain — is replaced by Fedora 45's dnf stack at the MSRV
floor. The reference channel (`rust-toolchain.toml` = 1.100.1) and the CI and
release workflow pins are unchanged.

## Context

The 2026-10-14 move from dnf to rustup recorded three reasons (devcontainer
README): distro cargo ignores `rust-toolchain.toml`, so the channel pin was
inert and the toolchain drifted underneath it; a distro rebuild is not the
binary CI installs, one more local/CI codegen divergence (the ADR-071 D3
identity-gate failure of that day was a codegen-layout sensitivity); and
rustup provided the MSRV toolchain behind `just check-msrv`.

The drift that motivated it came from the base image of the day: **Fedora 44's
dnf rust was 1.97-era** and moved to a 1.98.1 rebuild while the docs still
carried an older pin — the distro toolchain differed from the pin and moved
under it. That mismatch is the "differing path" the rustup stream exists to
escape.

Fedora 45 removes it. The base ships the whole rust stack — `rust`, `cargo`,
`clippy`, `rustfmt`, `rust-src` — at **1.100.0**, exactly the workspace MSRV
floor (`rust-version = "1.100"`). The stream has no remaining work here: its
second toolchain (the MSRV one behind `just check-msrv`) is what the distro
already is. What remains is its cost: a second toolchain manager in the image
(a `curl | sh` install), two toolchains plus components kept in sync with the
policy files by hand, and a local toolchain that is not the distro's the
devcontainer's host-parity bullet promises.

## Decision

### D1 — The devcontainer's Rust is the dnf stack, un-pinned

The Dockerfile installs `rust cargo clippy rustfmt rust-src`
from dnf with no
version pins: the toolchain tracks Fedora 45's updates the way every other dnf
tool in the image does, and a bump arrives with a routine rebuild instead of a
build break. What is pinned is the contract, not the binary: the gates fail
closed below `rust/Cargo.toml`'s `rust-version`, and `just check-msrv`
compiles at exactly the floor.

The editor's language server is deliberately not this stack's: it rides the
extension's own VSIX as a matched pair (D4).

### D2 — `just check-msrv` certifies the floor without rustup

Where a rustup proxy can select the floor (`cargo +1.100.0`, CI) that is the
check; a rustup-free host certifies the floor only when its active toolchain
IS the floor — which this devcontainer's single toolchain does. Both branches
refuse a newer toolchain: compiling above the floor and calling it the MSRV
would report a false green.

### D3 — The reference channel and CI/release are out of scope

`rust-toolchain.toml` keeps pinning 1.100.1 for rustup hosts; CI and release
keep installing it (the `msrv` job at the floor). The devcontainer therefore
certifies the **portable** tier (`scripts/toolchain_tier.sh`) and the strict
lint/format layer (clippy `--deny warnings`, exact fmt) stays the reference
channel's verdict, run by CI — the tier model's existing division of labor.

### D4 — The editor's language server is the extension's bundled binary (2026-12-09)

The extension spawns the server its own VSIX carries
(`server/rust-analyzer`, `0.3.3146-standalone`) — a matched pair, one home —
and the install is version-pinned (`rust-lang.rust-analyzer@0.3.3146`). An
earlier revision of this day pointed the extension at a distro
`rust-analyzer` RPM for compiler parity; within hours the seam showed: the
un-pinned extension and the distro server disagree on config schema
(`inlayHints.implicitDrops.enable` is an "always"/"never" enum in one, a
boolean in the other — a `WARN` per drifted key). The marketplace seam is the
other half: it can serve a platform-neutral VSIX carrying no server at all
(the 2026-12-07 update did; "we don't ship binaries for your platform yet" is
that hole). The pair moves together and the pin closes the auto-update race;
the distro `rust-analyzer` package is deliberately not installed, so the LSP
has exactly one home.

## Consequences

- Local clippy and rustfmt are 1.100.0's, so the strict lint/format surfaces
  can disagree with CI's 1.100.1 verdicts. Accepted and already accounted for:
  gates never fail a compliant contributor on lint/format vintage, and
  `just fmt-check`'s failure message names the pinned channel's rustfmt as
  the reference formatter when the two disagree.
- Every local build now compiles at the MSRV floor — the sharpest place to
  catch a dependency that silently needs newer than `rust-version` declares.
- Extension and server must move as a pair (D4). Three days carried both
  failure modes: the 2026-12-07 server-less platform-neutral VSIX, and the
  2026-12-09 schema drift of pairing the un-pinned extension with a distro
  server. The matched pair plus the version pin removes both, and
  `tests/test_toolchain_policy.py` pins the pin.
- A Fedora rust bump moves the local toolchain with a routine rebuild —
  accepted. Below the MSRV floor the gates fail closed (`just
  check-toolchain`); once the distro toolchain rises above the floor, `just
  check-msrv` stops being runnable here (no rustup to select the floor, and
  compiling above it would be a false green) and CI's msrv job is the floor's
  check.
- The devcontainer no longer shares CI's toolchain binary. Accepted: ADR-071
  D3's `NamedFn` fix removed the known codegen sensitivity at its root, and
  ADR-072 governs any CI-only failure that survives it.
