#!/usr/bin/env bash
#
# CI-parity brake: every ci.yml job declares how it is reproduced locally.
#
# The CI job matrix is compared here against a MANIFEST of local entrypoints
# (scripts/hooks/ci-parity-manifest.txt): a job without one is drift, and a
# manifest entry naming a `just` recipe that no longer exists is drift too.
# The manifest keeps JOB completeness -- the hook-less jobs and the jobs whose
# local reproduction spans several recipes. A hook's own CI coverage is not here:
# scripts/gates.toml owns it (ci_job/ci_entry/ci_relation, or ci_probe), and
# `just gates-check` validates it against the workflow and the just invocation
# graph (ADR-102), so the two cannot disagree in silence.
#
# Exit codes:
#   0   parity
#   1   drift (prints the offending entries)
#   2   an extraction produced nothing -- fails closed, so a broken read can
#       never report a green that examined nothing -- or a refusal: `just` is
#       missing or the justfile will not parse, so recipe existence cannot be
#       answered at all
#
# Scope and blind spots:
#   - release.yml is not covered (tag lifecycle; its steps are the publish
#     recipes named in the manifest).
#   - It checks NAMES, not semantics: a job's `run:` body changing under an
#     unchanged step name is invisible here.
#   - Only `run: just <recipe>` lines are machine-checked against the
#     justfile. Raw `run:` commands are the manifest's prose.
#   - `just` (and a plain python3) must be on PATH: recipe existence is asked
#     of `just` itself through scripts/just_recipe_index.py, never read from
#     justfile text.
#
# Override the sources for the negative probes (tests/test_ci_parity.py):
#   MANIFEST=... CI_WORKFLOW=... JF=... TOOLS=...
#
# live-invariant gate (ADR-087 D2): watches the live ci-parity manifest against the live ci.yml job set; not tripwire precedent.
set -euo pipefail

# The `just` executable is a declared dependency of this gate: recipe
# existence is answered by `just` itself, never by grepping justfile text.
# Fail closed before touching anything else when it is missing.
if ! command -v just >/dev/null 2>&1; then
    echo "ci-parity: 'just' is required on PATH (recipe existence is asked of just itself) -- refusing to pass" >&2
    exit 2
fi

repo_root="$(cd "$(dirname "${BASH_SOURCE[0]}")/../.." && pwd)"
cd "$repo_root"

# CI_WORKFLOW, not CI: GitHub Actions exports CI=true for every job.
ci="${CI_WORKFLOW:-.github/workflows/ci.yml}"
jf="${JF:-justfile}"
manifest_file="${MANIFEST:-scripts/hooks/ci-parity-manifest.txt}"

# The manifest: job id | kind | local entrypoint notes -- exactly three fields.
#   local    -- a named local entrypoint exists (named in the notes)
#   ci-only  -- nothing to run locally; the notes must say WHY
# A legacy four-field line fails closed rather than folding its old push_gates
# column into the notes, where the recipe-existence scan would read it as prose.
if [ ! -s "$manifest_file" ]; then
    echo "ci-parity: manifest ${manifest_file} is missing or empty -- refusing to pass" >&2
    exit 2
fi

# Job ids: the two-space keys of the `jobs:` section (nested keys are deeper).
mapfile -t jobs < <(awk '
    /^jobs:$/ { in_jobs=1; next }
    in_jobs && /^[^ ]/ { in_jobs=0 }
    in_jobs && /^  [A-Za-z0-9_-]+:$/ { line=$0; sub(/^  /, "", line); sub(/:$/, "", line); print line }
' "$ci")

if [ "${#jobs[@]}" -eq 0 ]; then
    echo "ci-parity: extracted 0 jobs from ${ci} -- refusing to pass" >&2
    exit 2
fi

fail=0

# Every `just <recipe>` the manifest or ci.yml names is collected and checked
# in ONE recipe-index call. Asking per name would spawn one Python interpreter
# AND one `just --show` parse per reference (~80 processes on this tree), which
# made each ci-parity probe take seconds.
declare -a needed_recipes=()
declare -A needed_seen=()
declare -A recipe_context=()

need_recipe() {
    local name="$1" context="$2"
    if [ -z "${needed_seen[$name]+present}" ]; then
        needed_seen["$name"]=1
        needed_recipes+=("$name")
    fi
    if [ -n "$context" ] && [ -z "${recipe_context[$name]:-}" ]; then
        recipe_context["$name"]="$context"
    fi
}

check_needed_recipes() {
    ((${#needed_recipes[@]} == 0)) && return 0
    local rc=0 output unknown
    output="$(python3 "${repo_root}/scripts/just_recipe_index.py" --justfile "$jf" --batch "${needed_recipes[@]}")" || rc=$?
    case "$rc" in
        0) return 0 ;;
        1)
            while IFS= read -r unknown; do
                [ -n "$unknown" ] || continue
                echo "ci-parity: ${recipe_context[$unknown]:-just recipe '$unknown' does not exist in ${jf}}" >&2
                fail=1
            done <<< "$output"
            ;;
        *)
            echo "ci-parity: refusing to pass: ${jf} cannot be asked about recipes (recipe index exit ${rc})" >&2
            exit 2
            ;;
    esac
}

declare -A in_manifest=()

while IFS='|' read -r job kind notes extra; do
    [ -n "${job}" ] || continue
    if [ -n "${extra}" ]; then
        echo "ci-parity: manifest line for '${job}' has more than three fields (job|kind|notes)" >&2
        fail=1
        continue
    fi
    if [ -z "${kind}" ] || [ -z "${notes}" ]; then
        echo "ci-parity: manifest line for '${job}' needs kind AND notes" >&2
        fail=1
        continue
    fi
    case "${kind}" in
        local|ci-only) ;;
        *)
            echo "ci-parity: manifest line for '${job}' has unknown kind '${kind}'" >&2
            fail=1
            ;;
    esac
    if [ "${kind}" = "ci-only" ] && ! printf '%s' "${notes}" | grep -qE '[a-z]{3,}'; then
        echo "ci-parity: ci-only job '${job}' must say why (notes)" >&2
        fail=1
    fi
    in_manifest["${job}"]=1
    # Every `just <recipe>` the notes name must exist ...
    for name in $(printf '%s' "${notes}" | grep -oE 'just [a-z0-9_-]+' | awk '{print $2}' | sort -u || true); do
        need_recipe "${name}" "job '${job}' names just recipe '${name}' which does not exist in ${jf}"
    done
done < "$manifest_file"

if [ "${#in_manifest[@]}" -eq 0 ]; then
    echo "ci-parity: the manifest produced 0 entries -- refusing to pass" >&2
    exit 2
fi

# Structural floor: a job without `runs-on:` is an invalid workflow -- it
# fails at schedule time on the runner, where nothing local can see it.
mapfile -t jobs_with_runner < <(awk '
    /^jobs:$/ { in_jobs=1; next }
    in_jobs && /^[^ ]/ { in_jobs=0 }
    in_jobs && /^  [A-Za-z0-9_-]+:$/ { line=$0; sub(/^  /, "", line); sub(/:$/, "", line); job=line }
    in_jobs && /^    runs-on:/ { print job }
' "${ci}")
for job in "${jobs[@]}"; do
    found=0
    for j in "${jobs_with_runner[@]}"; do
        [ "${j}" = "${job}" ] && found=1
    done
    if [ "${found}" -eq 0 ]; then
        echo "ci-parity: ci.yml job '${job}' has no runs-on: line (the workflow would not schedule)" >&2
        fail=1
    fi
done

# Direction 1: every ci.yml job has a manifest line.
for job in "${jobs[@]}"; do
    if [ -z "${in_manifest[${job}]:-}" ]; then
        echo "ci-parity: ci.yml job '${job}' has no manifest line in ${manifest_file}" >&2
        fail=1
    fi
done

# Direction 2: no stale manifest lines.
for job in "${!in_manifest[@]}"; do
    found=0
    for j in "${jobs[@]}"; do
        [ "${j}" = "${job}" ] && found=1
    done
    if [ "${found}" -eq 0 ]; then
        echo "ci-parity: manifest line for '${job}' but no such job in ${ci}" >&2
        fail=1
    fi
done

# Every recipe CI invokes by name must exist locally.
mapfile -t ci_just < <(grep -oE 'run: just [a-z0-9_-]+' "${ci}" | awk '{print $3}' | sort -u)

if [ "${#ci_just[@]}" -eq 0 ]; then
    echo "ci-parity: extracted 0 'run: just' calls from ${ci} -- refusing to pass" >&2
    exit 2
fi
for name in "${ci_just[@]}"; do
    need_recipe "${name}" "${ci} runs 'just ${name}' which does not exist in ${jf}"
done
check_needed_recipes

# --- Toolchain parity -------------------------------------------------------
# A `just` recipe whose tool the running job never installs fails at shell level
# -- `no such command: nextest`, `Failed to spawn: vyper`, `uv: command not
# found` -- while every local gate stays green, because a developer environment
# has the tool. The requirement table names, per recipe ci.yml invokes, the
# tools the recipe needs and the ones it provisions itself:
#
#   recipe|requires|provides
#
# Reconciled in both directions like the manifest above: a recipe a job runs
# with no row is drift, and a row no job runs is a stale claim.
tools_file="${TOOLS:-scripts/hooks/ci-recipe-tools.txt}"

if [ ! -s "${tools_file}" ]; then
    echo "ci-parity: toolchain table ${tools_file} is missing or empty -- refusing to pass" >&2
    exit 2
fi

# The job's own YAML text, comments stripped: prose never provisions a tool,
# and a comment mentioning `cargo nextest` must not read as an install. One
# pass over the workflow fills every job's block; the per-job toolchain
# reconciliation below never rescans ci.yml. Pure bash on purpose -- a runner
# whose awk handles a construct differently than the development host's is a
# portability trap this gate cannot afford.
declare -A job_steps_by_job=()
load_job_steps() {
    local cur="" in_jobs=0 line
    while IFS= read -r line; do
        if [ "${line}" = "jobs:" ]; then
            in_jobs=1
            continue
        fi
        [ "${in_jobs}" -eq 1 ] || continue
        if [ -n "${line}" ] && [ "${line# }" = "${line}" ]; then
            in_jobs=0
            continue
        fi
        case "${line}" in
            "  "*":")
                if [[ "${line#  }" =~ ^([A-Za-z0-9_-]+):$ ]]; then
                    cur="${BASH_REMATCH[1]}"
                    job_steps_by_job["${cur}"]=""
                    continue
                fi
                ;;
        esac
        # A comment is blanks then `#`, in regex terms: a glob `[[:blank:]]*`
        # is one blank followed by any string, which would strip every line
        # carrying a trailing `# v1`-style comment -- including the `uses:`
        # lines this check exists to read.
        if [[ "${line}" =~ ^[[:space:]]*# ]]; then
            continue
        fi
        if [ -n "${cur}" ]; then
            job_steps_by_job["${cur}"]+="${line}"$'\n'
        fi
    done < "${ci}"
}

# The recipes a job invokes, read from its `run:` bodies only (single-line and
# `run: |` blocks), so a recipe named in a comment or a step name is not a call.
job_recipes() {
    local block="$1" line indent run_indent=-1
    while IFS= read -r line; do
        indent="${line%%[! ]*}"
        indent="${#indent}"
        if [ "${run_indent}" -ge 0 ] && [ "${indent}" -gt "${run_indent}" ]; then
            printf '%s\n' "${line}"
            continue
        fi
        run_indent=-1
        case "${line}" in
            *"run: |"|*"run: |-"|*"run: >"|*"run: >-") run_indent="${indent}" ;;
            *"run: "*) printf '%s\n' "${line}" ;;
        esac
    done <<< "${block}" | grep -oE 'just [a-z0-9_-]+' | cut -d' ' -f2 | sort -u || true
    return 0
}

# One predicate per tool name: does this job's step text provision it?
provisions_tool() {
    local block="$1" tool="$2"
    case "${tool}" in
        uv) grep -qE 'uses:[[:space:]]*astral-sh/setup-uv@' <<< "${block}" ;;
        cargo-nextest) grep -qE 'tool:[[:space:]]*nextest|cargo install[^|]*cargo-nextest' <<< "${block}" ;;
        dev-venv) grep -qE 'uv sync[^|]*--dev' <<< "${block}" ;;
        llvm23) grep -qE 'uses:[[:space:]]*\./\.github/actions/llvm23' <<< "${block}" ;;
        foundry) grep -qE 'uses:[[:space:]]*foundry-rs/foundry-toolchain@' <<< "${block}" ;;
        tier3-libs) grep -qE 'tier3-oracle/bootstrap-libs\.sh' <<< "${block}" ;;
        python3) grep -qE 'python3 --version|command -v python3' <<< "${block}" ;;
        *)
            echo "ci-parity: unknown tool '${tool}' in ${tools_file}" >&2
            return 2
            ;;
    esac
}

declare -A requires_of=()
declare -A provides_of=()
declare -A declared=()

while IFS='|' read -r recipe requires provides; do
    [ -n "${recipe}" ] || continue
    case "${recipe}" in \#*) continue ;; esac
    declared["${recipe}"]=1
    requires_of["${recipe}"]="${requires}"
    provides_of["${recipe}"]="${provides}"
done < "${tools_file}"

if [ "${#declared[@]}" -eq 0 ]; then
    echo "ci-parity: ${tools_file} produced 0 rows -- refusing to pass" >&2
    exit 2
fi

tool_list() { printf '%s' "$1" | tr ',' ' '; }

declare -A ci_recipes=()
declare -A reachable_of=()
declare -A job_direct=()
declare -a closure_seeds=()
declare -A closure_seen=()

load_job_steps

# Every recipe a job invokes DIRECTLY, plus the union used for the one batched
# transitive-closure query below.
for job in "${jobs[@]}"; do
    steps="${job_steps_by_job[${job}]:-}"
    mapfile -t recipes_of_job < <(job_recipes "${steps}")
    [ "${#recipes_of_job[@]}" -gt 0 ] || continue
    job_direct["${job}"]="${recipes_of_job[*]}"
    for recipe in "${recipes_of_job[@]}"; do
        if [ -z "${closure_seen[${recipe}]:-}" ]; then
            closure_seen["${recipe}"]=1
            closure_seeds+=("${recipe}")
        fi
    done
done

if ((${#closure_seeds[@]} > 0)); then
    closure_rc=0
    closure_output="$(python3 "${repo_root}/scripts/just_recipe_index.py" --justfile "${jf}" --closure "${closure_seeds[@]}")" || closure_rc=$?
    if [ "${closure_rc}" -ne 0 ]; then
        echo "ci-parity: refusing to pass: ${jf} cannot be asked for recipe closures (recipe index exit ${closure_rc})" >&2
        exit 2
    fi
    while IFS='|' read -r seed deps; do
        [ -n "${seed}" ] || continue
        reachable_of["${seed}"]="${deps}"
    done <<< "${closure_output}"
fi

for job in "${jobs[@]}"; do
    steps="${job_steps_by_job[${job}]:-}"
    [ -n "${job_direct[${job}]:-}" ] || continue
    read -r -a recipes_of_job <<< "${job_direct[${job}]}"
    declare -A closure_recipes=()
    for recipe in "${recipes_of_job[@]}"; do
        closure_recipes["${recipe}"]=1
        if [ -n "${reachable_of[${recipe}]:-}" ]; then
            IFS=',' read -r -a reached <<< "${reachable_of[${recipe}]}"
            for reachable in "${reached[@]}"; do
                [ -n "${reachable}" ] || continue
                closure_recipes["${reachable}"]=1
            done
        fi
    done
    for recipe in "${recipes_of_job[@]}"; do
        ci_recipes["${recipe}"]=1
        if [ -z "${declared[${recipe}]:-}" ]; then
            echo "ci-parity: job '${job}' runs 'just ${recipe}', which has no row in ${tools_file}" >&2
            fail=1
        fi
    done
    for reachable in "${!closure_recipes[@]}"; do
        if [ -z "${declared[${reachable}]:-}" ] && ! printf '%s\n' "${recipes_of_job[@]}" | grep -qxF "${reachable}"; then
            echo "ci-parity: job '${job}' reaches 'just ${reachable}', which has no row in ${tools_file}" >&2
            fail=1
        fi
        ci_recipes["${reachable}"]=1
        [ -n "${declared[${reachable}]:-}" ] || continue
        for tool in $(tool_list "${requires_of[${reachable}]}"); do
            if provisions_tool "${steps}" "${tool}"; then
                continue
            fi
            provided=0
            for other in "${!closure_recipes[@]}"; do
                for given in $(tool_list "${provides_of[${other}]}"); do
                    [ "${given}" = "${tool}" ] && provided=1
                done
            done
            if [ "${provided}" -eq 0 ]; then
                if printf '%s\n' "${recipes_of_job[@]}" | grep -qxF "${reachable}"; then
                    echo "ci-parity: job '${job}' runs 'just ${reachable}', which needs '${tool}', and nothing in that job provisions it" >&2
                else
                    echo "ci-parity: job '${job}' reaches 'just ${reachable}', which needs '${tool}', and nothing in that job provisions it" >&2
                fi
                printf '%s\n' "${steps}" | grep -E '^[[:space:]]*(- )?(name|uses|run):' | sed 's/^[[:space:]]*/    | /' >&2 || true
                fail=1
            fi
        done
    done
done

if [ "${#ci_recipes[@]}" -eq 0 ]; then
    echo "ci-parity: extracted 0 'just <recipe>' calls from ${ci} -- refusing to pass" >&2
    exit 2
fi

for recipe in "${!declared[@]}"; do
    if [ -z "${ci_recipes[${recipe}]:-}" ]; then
        echo "ci-parity: ${tools_file} declares '${recipe}', which no ci.yml job runs" >&2
        fail=1
    fi
done

if [ "${fail}" -ne 0 ]; then
    echo
    echo "ci-parity FAILED: give each ci.yml job a local entrypoint (or record why it is CI-only), keep the named just recipes alive, and provision the tools those recipes need."
    echo "A hook's own CI coverage lives in scripts/gates.toml; run `just gates-check` for that half."
    exit 1
fi

echo "ci-parity: ${#jobs[@]} ci.yml jobs covered; ${#ci_just[@]} CI-named just recipes resolve; ${#ci_recipes[@]} recipe toolchains provisioned."
