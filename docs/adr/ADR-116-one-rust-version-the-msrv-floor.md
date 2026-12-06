# ADR-116: One Rust version runs the repo — the MSRV floor, from the distro stack

**Status: accepted (implemented).** The repo consolidates on Rust **1.100.0** —
the workspace MSRV floor — as its single toolchain version: Fedora 45's dnf
stack in the devcontainer, the same upstream version in CI and release.
Supersedes the 2026-10-14 rustup provisioning decision (recorded in the
devcontainer README) and retires the second toolchain behind
`just check-msrv`.

## Context

The repo ran two Rust versions under rustup: the pinned channel **1.100.1** for
development and release builds, and **1.100.0** behind `just check-msrv` — the
floor `rust/Cargo.toml` declares as `rust-version = "1.100"`.

The 2026-10-14 move from dnf to rustup recorded three reasons (devcontainer
README): distro cargo ignores `rust-toolchain.toml`, so the channel pin was
inert and the toolchain drifted underneath it — the README documented 1.96
while `rustc --version` had moved to Fedora's 1.98.1 rebuild; a distro rebuild
is not the binary CI installs, one more local/CI codegen divergence (the
ADR-071 D3 identity-gate failure of that day was a codegen-layout sensitivity);
and rustup provided the MSRV toolchain behind `just check-msrv`.

Two facts changed the balance:

1. **The codegen hazard motivating binary identity was fixed at its root.**
   ADR-071 D3's remedy (same day) makes the identity check compare fn-item
   names — `NamedFn` — never code, so codegen-unit layout can no longer flip
   it. ADR-072's reproducer policy governs any future CI-only failure.
2. **Fedora 45 ships the whole rust stack at 1.100.0** — `rust`, `cargo`,
   `clippy`, `rustfmt`, `rust-src` — which is exactly the MSRV floor. The
   two-toolchain rustup setup has no remaining work: the dev toolchain and the
   floor are the same compiler, and `check-msrv`'s "never compile above the
   floor" guard becomes an identity check instead of a toolchain selection.

Against that, rustup carries its own costs here: a second toolchain manager in
the image (a `curl | sh` install), two toolchains plus components kept in sync
with the policy files by hand, and a local toolchain that is not the distro's
the host parity bullet of the devcontainer promises.

## Decision

### D1 — One Rust version: the MSRV floor

**1.100.0 runs everything** — dev builds, lint/format gates, CI jobs, release
wheels. It is the `rust-version` floor, so every local build is an MSRV build
and the floor cannot rot between CI runs. Every surface that names a toolchain
carries it: `rust-toolchain.toml`'s channel, the CI and release workflow pins,
and the devcontainer's dnf pins — cross-checked against `rust/Cargo.toml` by
`tests/test_toolchain_policy.py`, so a version move is one reviewable diff.

### D2 — The distro stack provisions local Rust, version-pinned

The devcontainer installs `rust-1.100.0 cargo-1.100.0 clippy-1.100.0
rustfmt-1.100.0 rust-src-1.100.0` from dnf. The version pins close the 2026-10-14
drift failure mode by construction: a distro version move breaks the image
build until the pins — and the policy surfaces with them — move in one diff.
`~/.cargo/bin` stays on PATH for cargo-installed tools (`cargo-edit`,
`cargo-nextest`); llvm-cov/llvm-profdata come from the `llvm-devel` layer.

### D3 — The tier contract is unchanged; the reference channel is the floor

`rust-toolchain.toml` records channel 1.100.0 for rustup hosts, and
`scripts/toolchain_tier.sh` certifies it strict. A contributor on any other
compliant toolchain keeps the portable tier exactly as before — gates never
fail on lint/format vintage. The strict layer (clippy `--deny warnings`, exact
fmt) is now the one version's verdict on the local and CI sides alike, so the
pre-commit formatter and CI's format check can no longer disagree on vintage.

### D4 — `just check-msrv` certifies the floor without rustup

Where a rustup proxy can select the floor (`cargo +1.100.0`, CI) that is the
check; a rustup-free host certifies the floor only when its active toolchain IS
the floor. Both branches refuse a newer toolchain — compiling above the floor
and calling it the MSRV would report a false green.

## Consequences

- The devcontainer no longer shares CI's exact toolchain *binary* — a distro
  rebuild of the same version is a different build. Accepted: the known
  codegen sensitivity is fixed at its root (ADR-071 D3) and ADR-072 governs
  the remainder. Local and CI remain version-identical, which is what the
  lint/format surfaces key on.
- CI and release move 1.100.1 → 1.100.0. Release output stays pinned (never
  floating); it now builds at the floor.
- The `MSRV (Rust 1.100)` CI job stays as the floor's guard. If the pins ever
  move above the floor, `just check-msrv` goes back to needing a selectable
  floor toolchain and says so.
