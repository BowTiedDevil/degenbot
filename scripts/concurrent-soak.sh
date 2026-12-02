#!/usr/bin/env bash
# The concurrent-soak recipe's orchestration (M2.6c).
#
# The soak binary reads NO environment: its capture is argv. This script is the
# one place that resolves a default, so the recipe stays one command and no
# environment variable widens the binary's surface.
#
#   - The recipe passes its capture default with `--default-database`;
#     `DEGENBOT_SOAK_DATABASE` overrides it when the operator sets it.
#   - `--database PATH` or `--database=PATH` in the forwarded arguments
#     suppresses the injection entirely: an explicit path is the operator's, and
#     the binary refuses a duplicated flag.
#   - Everything else is forwarded verbatim to the same locked cargo command the
#     recipe has always run (`-p degenbot --features soak --bin concurrent_soak`).
set -euo pipefail

repo_root="$(cd "$(dirname "${BASH_SOURCE[0]}")/.." && pwd)"
default_database=""
args=()
while [ "$#" -gt 0 ]; do
    case "$1" in
        --default-database)
            default_database="${2:?--default-database needs a capture path}"
            shift 2
            ;;
        --)
            # `just concurrent-soak -- --flag` hands the separator through: it is
            # just's argument boundary, not the harness's.
            shift
            ;;
        *)
            args+=("$1")
            shift
            ;;
    esac
done

if [ -z "$default_database" ]; then
    echo "concurrent-soak.sh: --default-database <PATH> is required" >&2
    exit 2
fi

database_given=0
for arg in ${args[@]+"${args[@]}"}; do
    case "$arg" in
        --database | --database=*) database_given=1 ;;
    esac
done

cd "$repo_root"
cargo_command=(cargo run --locked --manifest-path rust/Cargo.toml -p degenbot --features soak --bin concurrent_soak --)
if [ "$database_given" -eq 1 ]; then
    exec "${cargo_command[@]}" ${args[@]+"${args[@]}"}
fi
exec "${cargo_command[@]}" --database "${DEGENBOT_SOAK_DATABASE:-$default_database}" ${args[@]+"${args[@]}"}
