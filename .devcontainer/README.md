# degenbot devcontainer

VSCode auto-discovers `devcontainer.json` in this directory.

**Container runtime: Podman** (not Docker). Mounts are plain `type=bind` (no
`consistency=cached`, which is Docker-Desktop-only). VSCode and the devcontainer
CLI both need to be pointed at `podman` (see setup below).

**Base image: `fedora:45`** (pinned major — `latest` drifts silently; F45 is the first Fedora with LLVM 23, which the evm2-jit pilot requires, ADR-089). Everything
dnf-installable is baked into a minimal `Dockerfile` — there are **zero
devcontainer features**. Only one tool is still curl-installed, because it has
no Fedora package: `foundry`. (uv, unlike on Ubuntu, IS packaged by Fedora.)

## Why Fedora

`fedora:latest` over the prior `mcr.microsoft.com/devcontainers/base:ubuntu` for
three reasons:

1. **More tools packaged, newer versions** — Fedora 44 ships uv directly
   (Ubuntu has no package) and nodejs24 Active LTS as a clean metapackage.
   The full Rust toolchain stack is dnf-packaged too (see the tool table).
2. **Host parity** — the development host runs Fedora, so the container mirrors
   the host's toolchain versions and behavior.
3. **No features needed** — on the prior Ubuntu base we relied on the `node`
   devcontainer feature; on Fedora, `dnf install nodejs24` gives node + npm in
   one package, so all features disappear.

## First-time setup

1. Tell VSCode to use Podman (one-time, in `~/.config/Code/User/settings.json`):

   ```jsonc
   "dev.containers.dockerPath": "podman"
   ```

2. Ensure the host directories pi bind-mounts exist (create empty if absent —
   Podman refuses bind mounts whose source is missing):

   ```bash
   mkdir -p ~/.pi ~/.agents ~/code/shared
   ```

3. Build the container once (choose one):
  - **VSCode:** open this repo → Command Palette → `Dev Containers: Reopen in Container`.
  - **CLI:** `devcontainer up --workspace-folder <path-to-degenbot> --docker-path podman` (requires `npm i -g @devcontainers/cli`).

  First build is slow (dnf layer in the Dockerfile + `post-create.sh`). Both
  paths produce a container named `vsc-degenbot-<hash>` and are interchangeable —
  a container built by one is found and reused by the other.

## Entering the container

### A. terminal (your default)

```bash
.devcontainer/attach.sh
```

This script finds the `vsc-degenbot-*` container, starts it if stopped, and
drops into a tmux session named `pi`. No flags to remember.

Equivalent manual commands:

```bash
podman ps -a --filter name=vsc-degenbot --format '{{.Names}}'   # find container name
podman start <name>
podman exec -it <name> tmux new -As pi
```

To rebuild from scratch:
```bash
.devcontainer/rebuild.sh    # needs devcontainer CLI
```

### B. VSCode

Open the repo → `Dev Containers: Reopen in Container`, or if the container is
already running (from either path), `Dev Containers: Attach to Running
Container...` → pick `vsc-degenbot-*`. Same filesystem as the tmux/pi session —
no state fork.

## What's inside

All of the following come from Fedora's dnf repos via the Dockerfile (so they
are `dnf upgrade`-able and pinned to whatever the `fedora:45` repos ship at build
time):

| Tool        | dnf package(s)                            | Notes                                            |
|-------------|-------------------------------------------|--------------------------------------------------|
| Python 3.14 | `python3`, `python3-devel`, `python3-pip` | `python3-devel` ships `libpython3.14.so` in `/usr/lib64` — required by PyO3. |
| Rust (Fedora 45's; 1.100.0 today) | `rust`, `cargo`, `clippy`, `rustfmt`, `rust-src`, `rust-analyzer` | Un-pinned dnf stack (ADR-116) replacing the rustup stream — it bumps with the distro. The editor's LSP is the same stack's `rust-analyzer`, named by `rust-analyzer.server.path` so it never depends on the extension's VSIX carrying a server. `rust-toolchain.toml` keeps pinning the reference channel (1.100.1) for rustup hosts; CI/release install it. The gates fail closed below the MSRV floor; `just check-msrv` compiles at exactly it. |
| Node 24 LTS | `nodejs24`                                | Active LTS (EOL 2028-04). Provides node + npm in one package; npm installs the global `agent-browser` in the Dockerfile. |
| `just`      | `just`                                    |                                                  |
| `direnv`    | `direnv`                                  | Hooked into `/etc/bashrc` at build time. The repo `.envrc` is a deliberate no-op inside the container (guarded on `/run/.containerenv`; `containerEnv` owns those vars) — it exists for the host side of the bind mount. |
| `uv`        | `uv`                                      | Fedora packages uv directly (unlike Ubuntu).     |
| LLVM 23 | `llvm-devel` | llvm-config + headers + libs for evm2-jit's LLVM backend. ADR-089. |
| lld         | `lld`                                     | The cargo linker inside the devcontainer, selected by the user-level `~/.cargo/config.toml` baked in the Dockerfile. Scoped to the devcontainer (NOT committed as `rust/.cargo/config.toml`) so CI and non-devcontainer cloners keep using the default system linker. |
| `patchelf`  | `patchelf`                                | maturin's rpath tool for the `degenbot_rs` cdylib. Without it `just dev` warns "Failed to set rpath" and installs a rpath-less `.so` that only loads with the venv's `LD_LIBRARY_PATH` shim. |
| `tmux`      | `tmux`                                    | baked in (was runtime-installed before)          |
| git / curl  | `git`, `curl`, `ca-certificates`, ...     |                                                  |

Two tools have no dnf package and are curl-installed **in the Dockerfile**
(baked into the image, NOT post-create.sh — the entry point `attach.sh`
does `podman start`+`exec`, which does not run `postCreateCommand`, so
post-create-installed tools went missing after any container recreate):

| Tool    | Source               | Notes                                                                                                          |
|---------|----------------------|----------------------------------------------------------------------------------------------------------------|
| Foundry | `foundryup` (latest) | Blockchain toolchain; no dnf path. `forge`, `cast`, `anvil` in `~/.foundry/bin`. Rebuilds pick up newer Foundry — pin (`foundryup -v <tag>`) if reproducibility matters. |
| `pi`    | `curl -fsSL https://pi.dev/install.sh \| sh` | Standalone installer targets `~/.local/bin` (already on PATH; no sudo). Matches host version era. |
| `cargo-edit` | `cargo install --locked cargo-edit` | Provides `cargo upgrade`, used by `just update-deps` to bump Cargo.toml version requirements across semver-major boundaries (e.g. revm 41 -> 42), which `cargo update` cannot do alone. Lands in `~/.cargo/bin`; dev-only. |

## Bind mounts (host → container)

| Host                          | Container            | Purpose                                              |
|-------------------------------|----------------------|------------------------------------------------------|
| `${HOME}/.pi`                 | `/home/dev/.pi`      | pi settings, auth, sessions, skill caches, agents    |
| `${HOME}/.agents`             | `/home/dev/.agents`  | external skills (`cast` etc.)                        |
| `${HOME}/code/shared`         | `/shared`            | read-write scratch for copying files across boundary |
| (repo)                        | `/workspaces/degenbot` | the repo (default workspace mount)                 |

`${localEnv:HOME}` substitution makes the mounts portable across machines. Host
uid (1000) matches the `dev` container user, so ownership is consistent on all
bind mounts.

## Cross-boundary file copy

`/shared` (host: `~/code/shared`) is read-write from both sides. Drop artifacts
there from the container, pick them up on the host, and vice versa. Useful for
exporting coverage HTML, wheel builds, etc.

## Files in this directory

| File                | Purpose                                                |
|---------------------|--------------------------------------------------------|
| `Dockerfile`        | `fedora:latest` + dnf layer + `dev` user (uid 1000)  |
| `devcontainer.json` | build/dockerfile, mounts, env vars, `postCreateCommand` |
| `post-create.sh`    | `uv sync` (venv + PyO3 extension build), git hooks — non-fatal: names failed steps, never blocks the create            |
| `attach.sh`         | CLI helper: find + start container, tmux attach  |
| `tmux.conf`         | truecolor pass-through + extended-keys for pi in tmux |
| `README.md`         | this file                                            |

(There is no `devcontainer-lock.json` — it only exists to pin devcontainer
*features*, and this setup uses none.)

## Terminal colors (grey-text / red-accent fix)

If pi launched inside tmux via `attach.sh` looks dim (grey text nearly
invisible, highlights collapsed to red), the cause is a dropped color
capability across the container/tmux boundary — not pi's theme itself. Three
things have to line up, all handled by this setup:

1. **`COLORTERM` propagation**: pi reads `$COLORTERM` to decide whether to
   emit 24-bit RGB (see pi's themes doc). `podman exec` only forwards env vars
   you name explicitly, so `attach.sh` passes `--env COLORTERM` (and
   `TERM`) through from your host terminal. Without it pi falls back to a
   16-color palette.
2. **Truecolor pass-through in tmux**: even with COLORTERM set, tmux defaults
   to quantizing RGB escapes to 256-color. `tmux.conf` (baked to `/etc/tmux.conf`
   by the Dockerfile) sets `terminal-overrides ",*:Tc"` so tmux forwards 24-bit
   RGB unmodified to the outer terminal.
3. **Inner TERM**: tmux already defaults `default-terminal` to `tmux-256color`
   (256-color), so the inner shell pi runs in advertises at least 256-color.

The `tmux.conf` also enables `extended-keys`/`extended-keys-format csi-u`
(recommended by pi's `tmux.md`) so `Shift+Enter` / `Ctrl+Enter` / `Alt+Enter`
forward distinctly instead of collapsing to plain Enter.

If colors are still off, verify the chain inside the container tmux session:

```bash
echo "TERM=$TERM COLORTERM=$COLORTERM"   # expect tmux-256color + truecolor
tmux show -gv terminal-overrides         # expect *:Tc present
```

## Notes / caveats

- **No devcontainer features**: python, node, just, uv, and tmux are all in
  the Dockerfile via dnf (Rust too; Foundry/pi via their installers). If you want to re-add the `python` feature, do NOT
  do so without also ensuring a shared `libpython.so` is on the link path —
  the feature installs a static-only build that breaks PyO3. dnf's
  `python3-devel` is the safe shared-lib variant.
- **Rust is the dnf stack, un-pinned** (changed 2026-12-06, ADR-116; the
  rustup era ran 2026-10-14 → 2026-12-06): the rustup stream (a pinned 1.100.1
  default plus a 1.100.0 MSRV toolchain) gives way to Fedora's rust — 1.100.0
  today, at the MSRV floor — installed without version pins so it bumps with
  the distro like every other dnf tool here. The rustup era existed to escape
  drift from the Fedora 44 base (1.97-era rust moving to a 1.98.1 rebuild
  under the docs); what guards the toolchain now is the contract, not a pin:
  `scripts/toolchain_tier.sh` fails closed below the MSRV floor and
  `just check-msrv` compiles at exactly the floor. The reference channel is
  untouched — rust-toolchain.toml pins 1.100.1 and CI/release install it — so
  this container certifies the portable tier and the strict lint/format layer
  stays CI's verdict. A distro rebuild is not the binary CI installs; ADR-072
  governs any CI-only codegen failure.
- **lld is the one devcontainer linker** via the user-level
  `~/.cargo/config.toml` baked into the image (NOT a committed
  `rust/.cargo/config.toml`). This is deliberate: a repo-local config would
  force lld on CI and non-devcontainer cloners, which may not provide lld.
  Scoping it to the image keeps the repo buildable anywhere with the default
  linker. lld avoids mold 2.41.0's undefined-symbol / invalid-PC32 failures
  on valid objects. To disable lld locally, delete or edit
  `~/.cargo/config.toml`.
- **Python follows `fedora:latest`** (currently 3.14). The project declares
  `requires-python >= 3.12`, so this is in-spec. `tool.ty.environment
  python-version = "3.12"` is the type-checker's analysis target only — it
  does not constrain the runtime.
- **Node follows `fedora:latest`** via `nodejs24` (Active LTS, EOL 2028-04). Still
  needed for the npm-installed global `agent-browser` (Dockerfile) and the host-side
  `devcontainer` CLI (`npm i -g @devcontainers/cli`). pi itself is a standalone
  binary from pi.dev's install script and no longer depends on node.
- **pi sessions are shared**: the bind-mounted `~/.pi` means in-container pi and
  host pi see the same sessions/auth. Don't run both against the same session
  simultaneously — they'd race on the VCC state. Typical workflow: host pi
  retreats while container pi works, or vice versa.
- **Container-local venv (`UV_PROJECT_ENVIRONMENT`)**: the container's venv
  lives at `/home/dev/.venvs/degenbot` (container writable layer, NOT the
  bind-mounted repo), so its `pyvenv.cfg` and script shebangs bake
  `/home/dev/...` paths that are never read by the host. The host keeps its own
  in-repo `.venv` with `/home/btd/...` paths. The two venvs never poison each
  other. A `--remove-existing-container` rebuild wipes the container venv;
  `post-create.sh` recreates it via `just bootstrap`.
- **PyO3 needs `libpython.so`**: provided by dnf's `python3-devel`. Don't remove
  `python3-devel` from the Dockerfile or the extension build will fail.
- **Canonical extension build**: `post-create.sh` runs `just bootstrap`, which
  installs locked Python dependencies without a duplicate project build and
  then selects the explicit `dev-features` alias. Run `just dev` for a
  one-shot rebuild after changing Rust sources. If the tree does not compile
  at create time, `post-create.sh` reports `POST-CREATE INCOMPLETE` and the
  container still comes up — re-run `just bootstrap` inside it once the tree
  builds.
- **Foundry is "latest"**: `foundryup` runs without a pin, so rebuilds may pick
  up newer Foundry releases.
- **Podman, not Docker**: mounts are plain `type=bind` (no `consistency=cached`,
  which is Docker-Desktop-only). VSCode's `dev.containers.dockerPath: "podman"`
  setting is required because the devcontainer runtime defaults to Docker.