#!/usr/bin/env bash
# Authoritative compile-vs-use check for the tier-3b executor oracle artifacts.
#
# Verifies the DESIGNATED build (ADR-118 D3/D5): the artifact paths resolve
# through releases/designation.json -- the same structural rule every consumer
# uses (an alias build's artifacts are the release package's own files, any
# other build's live under its own builds/<key>/artifacts/) -- and the compile
# runs under the root toolchain, which the lane's identity gate requires to
# equal the designated build's recorded identity. The complete Vyper artifact
# set is compared, method identifiers included.
#
# A historical build record is verified under ITS OWN recorded toolchain
# through the admission tool -- never the root substitution -- e.g. the
# grandfathered b2 record:
#   uv run --no-project --with vyper==0.5.0b2 \
#     python scripts/executor_build_admission.py verify \
#       --release-dir rust/crates/foundation/degenbot-executor/releases/v2 \
#       --staging rust/crates/foundation/degenbot-executor/releases/v2/builds/764bf30ad78e1400
#
# Covered:
#   - the designated build's source (releases/v2/contract.vy)  (root vyper)   -> artifacts/executor/cmd_executor.*
#   - src-executor/ExecutorV3Harness.sol  (solc 0.7.6)  -> artifacts/executor/ExecutorV3Harness.sol/ExecutorV3Harness.json
#
# REQUIRES the toolchain: the root uv project + solc 0.7.6 (svm cache). Runs in the CI `tier3-oracle`
# job, NOT the default cargo-test path. The default cargo-test path is guarded toolchain-free by
# `rust/crates/engine/degenbot-simulation/tests/tier3_executor_artifacts.rs`.
set -euo pipefail
TD="$(cd "$(dirname "$0")" && pwd)"
cd "${TD}"
REPO_ROOT="$(cd "${TD}/.." && pwd)"

# The designated build's committed artifact directory (ADR-118 D3).
ARTIFACT_ROOT="$(
    cd "${REPO_ROOT}" && uv run --no-sync python - <<'PY'
import json
import pathlib

releases = pathlib.Path("rust/crates/foundation/degenbot-executor/releases")
designation = json.loads((releases / "designation.json").read_text())
key = designation["build_id"].rsplit("@", 1)[1]
ordinal = designation["release_id"].rsplit("/", 1)[1]
build = json.loads((releases / f"v{ordinal}" / "builds" / key / "build.json").read_text())
if build.get("grandfathered_alias"):
    base = releases / f"v{ordinal}" / "artifacts"
else:
    base = releases / f"v{ordinal}" / "builds" / key / "artifacts"
print(base.resolve())
PY
)"

SCRATCH="$(mktemp -d)"
trap 'rm -rf "${SCRATCH}"' EXIT

# Recompile into SCRATCH (PUBLISH=0 -> OUT_DIR=SCRATCH).
OUT_DIR="${SCRATCH}" PUBLISH=0 "${TD}/build-tier3-executor-harness.sh" >/dev/null

fail=0
check() {
    local rel="$1"
    local root="${2:-${ARTIFACT_ROOT}}"
    if ! cmp -s "${root}/${rel}" "${SCRATCH}/executor/${rel}"; then
        echo "  ✗ executor/${rel}: committed artifact ≠ fresh compile"
        fail=1
    else
        echo "  ✓ executor/${rel}: matches fresh compile"
    fi
}

echo "── recompiling executor + V3 topology harness via build-tier3-executor-harness.sh"
for f in cmd_executor.creation.hex cmd_executor.runtime.hex cmd_executor.abi.json \
         cmd_executor.error_map.json cmd_executor.immutables.json \
         cmd_executor.method_identifiers.json; do
    check "${f}"
done
# The solc harness is package-owned infrastructure (ADR-118 D2): outside the
# Vyper build identity, so it compares against the frozen release package.
check "ExecutorV3Harness.sol/ExecutorV3Harness.json" "${REPO_ROOT}/rust/crates/foundation/degenbot-executor/releases/v2/artifacts"

if [ "${fail}" != "0" ]; then
    echo
    echo "ERROR: the designated build's committed artifact does not match a fresh toolchain build."
    echo "Build records append through scripts/executor_build_admission.py (stage + append);"
    echo "frozen package artifacts are never rewritten."
    exit 1
fi
echo
echo "OK: the designated build's artifacts match a fresh vyper + solc 0.7.6 compile."
