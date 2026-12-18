#!/usr/bin/env bash
# The one tracked-Python population for the whole-tree format recipes
# (executor/ excluded). Prints NUL-delimited paths for xargs.
set -euo pipefail
repo_root="$(cd "$(dirname "${BASH_SOURCE[0]}")/.." && pwd)"
cd "$repo_root"
git ls-files -z '*.py' \
  | xargs -0 -r sh -c 'for path do [ ! -f "$path" ] || printf "%s\0" "$path"; done' sh \
  | { grep -zv '^executor/' || true; }
