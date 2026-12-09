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
`clippy`, `rustfmt`, `rust-src`, `rust-analyzer` — at **1.100.0**, exactly the workspace MSRV
floor (`rust-version = "1.100"`). The stream has no remaining work here: its
second toolchain (the MSRV one behind `just check-msrv`) is what the distro
already is. What remains is its cost: a second toolchain manager in the image
(a `curl | sh` install), two toolchains plus components kept in sync with the
policy files by hand, and a local toolchain that is not the distro's the
devcontainer's host-parity bullet promises.

## Decision

### D1 — The devcontainer's Rust is the dnf stack, un-pinned

The Dockerfile installs `rust cargo clippy rustfmt rust-src rust-analyzer`
from dnf with no
version pins: the toolchain tracks Fedora 45's updates the way every other dnf
tool in the image does, and a bump arrives with a routine rebuild instead of a
build break. What is pinned is the contract, not the binary: the gates fail
closed below `rust/Cargo.toml`'s `rust-version`, and `just check-msrv`
compiles at exactly the floor.

The language server is provisioned the same way as the compiler: the
`rust-analyzer` RPM, with the extension pointed at `/usr/bin/rust-analyzer`
through `rust-analyzer.server.path`. The extension's bundled-server path
rides the marketplace VSIX, and a platform-neutral VSIX carries no server —
the 2026-12-07 update to 0.3.3146 served exactly that, and the extension fell
through to its misleading "we don't ship binaries for your platform yet"
error. Naming the distro binary keeps the marketplace out of the editor's
critical path.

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

## Consequences

- Local clippy and rustfmt are 1.100.0's, so the strict lint/format surfaces
  can disagree with CI's 1.100.1 verdicts. Accepted and already accounted for:
  gates never fail a compliant contributor on lint/format vintage, and
  `just fmt-check`'s failure message names the pinned channel's rustfmt as
  the reference formatter when the two disagree.
- Every local build now compiles at the MSRV floor — the sharpest place to
  catch a dependency that silently needs newer than `rust-version` declares.
- Extension and server can disagree on config schema: the extension is
  un-pinned and tracks latest, the server tracks the distro. First drift
  (2026-12-09): `inlayHints.implicitDrops.enable` became an "always"/"never"
  enum in the extension while the 1.100.0 server still deserializes a
  boolean. Non-fatal — a `WARN`, and the field keeps its default — so the
  devcontainer shims the key to `false`, the old-boolean equivalent of
  "never", with the shim pinned by `tests/test_toolchain_policy.py`.
- A Fedora rust bump moves the local toolchain with a routine rebuild —
  accepted. Below the MSRV floor the gates fail closed (`just
  check-toolchain`); once the distro toolchain rises above the floor, `just
  check-msrv` stops being runnable here (no rustup to select the floor, and
  compiling above it would be a false green) and CI's msrv job is the floor's
  check.
- The devcontainer no longer shares CI's toolchain binary. Accepted: ADR-071
  D3's `NamedFn` fix removed the known codegen sensitivity at its root, and
  ADR-072 governs any CI-only failure that survives it.
