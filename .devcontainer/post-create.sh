#!/usr/bin/env bash
# degenbot devcontainer post-create install script.
# Idempotent: safe to re-run (devcontainer rebuild / --force-rebuild, or by
# hand once a failed step's cause is fixed).
#
# OS-level tools (python3, rustc/cargo/rustfmt/clippy, nodejs24/npm, just, uv,
# tmux, git) AND the curl-installed tools (foundry, pi) are all baked into the
# Dockerfile image. This script handles only the workspace-dependent wiring
# that CANNOT be baked into the image (it needs the bind-mounted repo):
#   - venv + `just bootstrap` (installs dependencies and the dev extension)
#   - commitlint git hooks
# foundry/pi are image-baked rather than wired here because the
# entry point (attach.sh) does `podman start`+`exec`, which does NOT
# run postCreateCommand — image-baking them guarantees availability.
#
# NEVER FATAL: container creation must come up in ANY repository state. Every
# step below reads the bind-mounted tree, and a tree under edit routinely fails
# to compile — that must block the venv build, never the container. Failures
# are collected and named in the closing summary with the rerun command, and
# this script exits 0 whatever the repo does. The report itself is the loud
# half of the contract: silence here would leave a half-provisioned container
# indistinguishable from a healthy one.
set -o pipefail

WORKSPACE="$(cd "$(dirname "${BASH_SOURCE[0]}")/.." && pwd)"
UV_PROJECT_ENVIRONMENT="${UV_PROJECT_ENVIRONMENT:-/home/dev/.venvs/degenbot}"
HOME="${HOME:-/home/dev}"

# The rebuild watchdog's "post-create began" signal (see the cli#1236 block in
# rebuild.sh). Down BEFORE any repo-dependent step: the hang it detects strikes
# before this script execs at all, so "marker absent" is the hang's signature —
# a repo failure must never look like one.
: > "${TMPDIR:-/tmp}/degenbot-post-create-started"

export PATH="$HOME/.foundry/bin:$HOME/.local/bin:$PATH"

failed_steps=()
run_step() {
	local label="$1"
	shift
	if "$@"; then
		echo ">>> ok: $label"
	else
		echo ">>> FAILED: $label" >&2
		failed_steps+=("$label")
	fi
}

cd "$WORKSPACE"

echo ">>> creating container-local venv (UV_PROJECT_ENVIRONMENT) and syncing project"
# dnf python (3.14 on fedora:latest) ships libpython.so via python3-devel, so
# the PyO3 extension links fine. Use the system python — no uv-managed python
# install step needed. The venv lives at $UV_PROJECT_ENVIRONMENT (container-
# local, NOT under the bind-mounted /workspaces) so its pyvenv.cfg and script
# shebangs bake /home/dev/.venvs/... paths that are never read by the host —
# eliminating the shared-venv poisoning between differing container/host paths.
# `--allow-existing` makes `uv venv` idempotent: a no-op if the venv is already
# there (warm venv survives a podman stop/start), creates it fresh otherwise
# (a --remove-existing-container rebuild wipes it). `just bootstrap` then
# installs locked Python dependencies and builds the explicitly featured
# development extension into whichever state it finds.
run_step "venv creation (uv venv)" \
	uv venv --allow-existing "$UV_PROJECT_ENVIRONMENT"
run_step "locked deps + dev extension (just bootstrap)" just bootstrap

# Self-heal the VS Code Server persisted install. The `vscode` podman volume
# is auto-mounted at /vscode by the Dev Containers extension (NOT declared in
# devcontainer.json — it injects it at `devcontainer up`). On a fresh volume the
# server tree is seeded root:root by the bootstrap; per-reconnect install steps
# then run as `dev` (uid 1000), which can't write into a root:root 0o755 parent.
# The result is an empty <commit>_<timestamp>/ staging dir per reconnect — VS
# Code treats its own commit as never-installed and re-downloads on every
# attach. Normalize ownership to `dev` so the install completes once and sticks.
sudo chown -R dev:dev /vscode/vscode-server 2>/dev/null || true
# Self-heal the ~/.config parent: podman auto-creates missing bind-mount
# parents as root:root, which blocks sibling dotfile dirs (chromium/crashpad
# hit EACCES here and every Chrome launch in the container dies).
sudo chown dev:dev /home/dev/.config 2>/dev/null || true

# Self-heal a poisoned editable install. uv's rebuild-on-`uv run` (driven by
# [tool.uv] cache-keys watching the .rs sources) only fires when the editable
# install's `.pth` points at the LIVE repo — it keys staleness off that path.
# A venv snapshotted on another machine (e.g. repo at /home/btd/code/degenbot
# there but /workspaces/degenbot here) carries a `.pth` whose path is dead in
# this container, so uv's "is it fresh?" check silently short-circuits and
# `uv run` loads whatever stale .so sits in the source tree. Detect that drift
# and force the canonical development rebuild so the `.pth` is re-pointed
# correctly.
LIVE_SRC="/workspaces/degenbot/src"
while read -r pth; do
	if ! grep -qxF "$LIVE_SRC" "$pth"; then
		echo ">>> editable .pth is stale/mispointed; repairing editable install"
		echo "    offending: $pth -> $(cat "$pth")"
		run_step "editable install repair (just dev)" just dev
		break
	fi
done < <(find "$UV_PROJECT_ENVIRONMENT" -name degenbot.pth -type f 2>/dev/null)

run_step "git hooks (just setup-git-hooks)" just setup-git-hooks

if [ "${#failed_steps[@]}" -gt 0 ]; then
	{
		echo ""
		echo "!!!!!!!!!!!!!!!!!!!!!!!!!!!!!!!!!!!!!!!!!!!!!!!!!!!!!!!!!!!!!!!!!!!!!!"
		echo "!!! POST-CREATE INCOMPLETE — the container is up, but ${#failed_steps[@]} workspace"
		echo "!!! step(s) failed against the CURRENT REPOSITORY STATE:"
		for step in "${failed_steps[@]}"; do echo "!!!   - $step"; done
		echo "!!!"
		echo "!!! The container itself is fine (tools are image-baked). Fix the tree,"
		echo "!!! then re-run inside the container:"
		echo "!!!   just bootstrap && just setup-git-hooks"
		echo "!!!!!!!!!!!!!!!!!!!!!!!!!!!!!!!!!!!!!!!!!!!!!!!!!!!!!!!!!!!!!!!!!!!!!!"
	} >&2
else
	echo ">>> post-create complete: venv, locked deps, dev extension, git hooks"
fi
exit 0
