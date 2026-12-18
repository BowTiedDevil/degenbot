#!/usr/bin/env bash
# Comment-hygiene gate — docs/comments.md, docs/gates.md section 1, AGENTS.md.
#
# Anchored tracker shapes are zero tolerance: a code comment never restates
# work-tracker state, so a finding is always an edit to the code. Three
# review-owned residue shapes are ratcheted against
# scripts/hooks/comment-hygiene-ratchet.txt while the sweep burns existing hits
# down: a fresh hit (or one more occurrence than the baseline records) fails,
# and a stale row is reported for deletion. The anchored shapes carry no census
# and no waiver.
#
# Retained anchored shapes (each is anchored by a label word next to the band,
# which is what separates a citation from prose):
#   - tracker citations: "er[g]o <six-character ID>", "er[g]o epic|task|slice
#     <ID>", a bare "epic|task|slice <ID>", and RED / GREEN gate narration within
#     a short band of a six-character ID
#   - migration-work-item labels: a digit immediately after the label word
#     ("sli[ce] <NN>", "Plan <NNN>", and their hyphen forms). A slice is an
#     ephemeral work item exactly like a tracker ID: the rule it introduced
#     belongs in the comment, the history in the ADR.
#   - tracker IDs: a hex-suffixed or parenthesised TODO band
#   - work-item labels, case-insensitive: "Epic <token>" and "sli[ce] <token>"
#     whose token contains a digit, "Phase <letter><digit>", and the pre- and
#     post-[e]pic forms. The digit requirement is what separates a work item
#     from the word in ordinary prose ("an epic feature", "the two-slice
#     intake"). A bare phase number stays out: that prose carries live
#     algorithm semantics (the eager-vs-boundary-tail tick-bitmap phases, the
#     pre-solve gap phases, the GIL phases).
#   - project work-item labels: the pipeline rounds (SIMP[I]PE, SIMP[I]PE<n>),
#     the probe rounds (VERIF[Y]<n>), a spik[e] finding citation, the
#     PR[G]-<n> / F[F]-T<n> / L[W]-T<n> plan-and-step labels, and the [D]IAG
#     pump-investigation tag. Each is a project label with no ordinary-prose
#     reading, so the token itself is the anchor: a line that names one is
#     citing the work item that introduced the rule. The tag's runtime form (the
#     log prefix a string literal prints) is out of scope by the line test
#     below, not by a different pattern.
#   - concrete incident labels: a retired gr[a]b, the twin-colla[p]se repair, a
#     gr[e]p compat marker, a cr[a]sh ordinal, and R[E]D placeholders
#
# Ratcheted review-owned residue shapes:
#   - dangling citation artifacts: punctuation stranded where a citation or
#     label was stripped before the scan: a comma or semicolon immediately
#     before a closing paren, an em/en dash before a closing paren, a word
#     followed by spaces and a closing paren with no opener on the line, or a
#     space before a terminal period/colon/semicolon. Code-block closing lines
#     and spaced math expressions stay out.
#   - deleted-seam and deleted-API references: the retired re[v]m engine name
#     (no such engine exists in the tree; evm2 is the engine), the deleted
#     sim::ev[m] module path, the deleted BotStateDb::storage_[r]ef accessor
#     (live: get_storage), and an affirmative fallback-to-eth_[a]bi claim.
#     Parity pins and comparisons to eth_[a]bi pass; negative no-fallback
#     contracts pass.
#   - bare six-character tracker tokens: a six-character uppercase alphanumeric
#     token carrying both a letter and a digit, excluding standard, opcode,
#     token-ordering and version-family spellings. All-letter six-character
#     tokens and commit hashes stay review-owned because words and acronyms
#     collide with that shape.
#
# Review-owned, deliberately NOT scanned (docs/comments.md names the classes):
#   - all-letter six-character tokens and bare commit hashes with no anchor
#     word: an acronym, an EVM opcode and an all-letter citation share one
#     surface form.
#   - broad past-voice narration: a permanence assertion, the value a change
#     replaced, slice-dated deletion and then-future prose, the containing
#     change's play-by-play, the fix's history voice (pre-fix / post-fix / before
#     the fix), past-voiced removal, and the past-habitual "used to <verb>"
#     forms. Live present-tense prose shares every one of those surface forms
#     ("the mode STAYS WatchLive", "is removed when", a runtime refusal
#     string's "used to be" clause), so a lexical matcher would have to misfire
#     on the present to catch the past.
#
# Line scope: a comment line is examined, anchored by its first non-space
# character (//, /*, a block-comment continuation, or # outside Rust and
# Solidity). A code line is not, so a label inside a single-line string literal —
# a log message, a metric description, an exception sentence — does not fail the
# gate: docs/comments.md governs comments, and a string is behavior. The test is
# line-based, not a lexer: a multiline string's content line that itself begins
# with a comment opener IS read as a comment (the fixture pins that limit). The
# classes a lexer would need to split a trailing comment off a code line are
# review's, as is every band whose mere presence is not a citation.
#
# Scope: git's INDEX decides the population, but the scanner reads each listed
# path's WORKTREE bytes. A brand-new staged source file is examined; an
# untracked file is not listed. prek's stash hides tracked dirt, but running
# this gate directly on a dirty tree certifies worktree bytes that are not in
# the commit. A path it lists whose worktree file is gone — another lane's
# retirement, a commit that only deletes — is dropped before either pass,
# because a scanner handed an absent path reports a scan failure, not an empty
# file; a path that is no longer a regular file is dropped for the same reason,
# since a directory there would turn the scan into a recursive walk. An index
# with no surviving path refuses rather than falling back to a directory walk,
# which would put untracked files back in scope. The scanned classes are the code-ish ones (*.py, *.rs, *.pyi,
# *.toml, *.yml, *.yaml, *.sh, *.sol) plus the
# extensionless justfile; the trigger in scripts/gates.toml names the same set and
# tests/test_comment_hygiene_gate.py reconciles the two. Build recipes (justfile,
# CI workflows, prek.toml, the root Cargo.toml) carry the same prose a code
# comment does, so they are in scope. Excluded: tier3-oracle/src* (their bytes
# are sha256-pinned in
# tier3-oracle/artifacts/manifest.json, so a comment edit there fails the
# committed-artifact match tests until a solc/vyper rebuild). Markdown is out:
# docs/ is where tracker discussion legitimately lives.
#
# HCR roots the scan at another tree — the fixture override in
# tests/test_comment_hygiene_gate.py. A fixture root is not a git checkout, so it
# is walked by class instead of enumerated from the index; a normal run
# certifies worktree bytes for index-listed paths against the checked-in
# ratchet baseline. HCR_BASELINE overrides that baseline (the fixture seam; unset
# with HCR set, a fixture tree runs against an empty baseline).
#
# live-invariant gate (ADR-087 D2): watches the live comment surface; not tripwire precedent.

set -euo pipefail
# HCR points the scan at a fixture tree; unset, it roots at the git top level.
script_dir="$(cd "$(dirname "${BASH_SOURCE[0]}")" && pwd)"
rows_mode=0
if [ "$#" -gt 1 ]; then
  echo "comment-hygiene: expected at most one argument (--ratchet-rows)" >&2
  exit 1
fi
case "${1:-}" in
  "") : ;;
  --ratchet-rows) rows_mode=1 ;;
  *)
    echo "comment-hygiene: unknown argument: $1" >&2
    exit 1
    ;;
esac
cd "${HCR:-$(git rev-parse --show-toplevel)}"
if [ -n "${HCR_BASELINE:-}" ]; then
  baseline="$HCR_BASELINE"
elif [ -n "${HCR:-}" ]; then
  baseline=/dev/null
else
  baseline="$script_dir/comment-hygiene-ratchet.txt"
fi

command -v rg >/dev/null 2>&1 || {
  echo "comment-hygiene: rg not found; refusing to certify a tree it cannot scan" >&2
  exit 1
}

# --- Scope ------------------------------------------------------------------
# One class list builds both enumerations: the fixture walk's globs and the
# index's pathspecs. tests/test_comment_hygiene_gate.py reads this line and
# reconciles it with the registry trigger.
exts=(py rs pyi toml yml yaml sh sol)
globs=()
pathspecs=()
for ext in "${exts[@]}"; do
  globs+=(-g "*.${ext}")
  pathspecs+=("*.${ext}")
done
globs+=(-g 'justfile' -g '!tier3-oracle/src*/**')
pathspecs+=('justfile' ':(exclude)tier3-oracle/src*/**')

paths=()
if [ -z "${HCR:-}" ]; then
  indexed=()
  mapfile -d '' -t indexed < <(git ls-files -z --cached -- "${pathspecs[@]}")
  if [ "${#indexed[@]}" -eq 0 ]; then
    echo "comment-hygiene: git's index lists no scannable file; refusing to certify an empty scope" >&2
    exit 1
  fi
  for path in "${indexed[@]}"; do
    if [ -f "$path" ]; then
      paths+=("$path")
    fi
  done
  if [ "${#paths[@]}" -eq 0 ]; then
    echo "comment-hygiene: every indexed file is deleted from the worktree; refusing to certify an empty scope" >&2
    exit 1
  fi
fi

# --- Shapes -----------------------------------------------------------------
# Anchored citation shapes, case-sensitive: the uppercase classes are part of the
# shape (a lowercase six-letter word is prose, not an ID). Spelling a band with a
# character class keeps this header from citing itself; the hook is scanned like
# any other file.
cite='([Ee]rgo[^a-zA-Z0-9]{0,3}[A-Z0-9]{6}\b)'
cite+='|([Ee]rgo[^a-zA-Z0-9]{0,3}(epic|task|slice)[^a-zA-Z0-9]{0,3}[A-Z0-9]{6}\b)'
cite+='|((epic|task|slice)[^a-zA-Z0-9]{0,3}[A-Z0-9]*[0-9][A-Z0-9]{5}\b)'
cite+='|((^|[^a-zA-Z])((RED)|(GREEN))[^a-zA-Z0-9]{0,24}[A-Z0-9]{6}([^A-Z0-9]|$))'
cite+='|([A-Z0-9]{6}([^A-Z0-9]|$)[^a-zA-Z0-9]{0,24}((RED)|(GREEN))([^a-zA-Z0-9]|$))'
cite+='|(\b[Ss]lices?([[:space:]]+|-)[0-9]+[a-z]?\b)'
cite+='|(\b[Pp]lan([[:space:]]+|-)[0-9]+\b)'
cite+='|(retired[[:space:]]+grab)'
cite+='|(twin-colla[p]se)'
cite+='|(grep[[:space:]]+compat)'
cite+='|(crash[[:space:]]+#[0-9]+)'
cite+='|(RED[[:space:]]+placeholders)'

# Work-item labels, case-insensitive: a tracker ID can be spelled in lower case.
# The epic and slice shapes want a token containing a digit, so ordinary prose
# ("an epic feature", "the two-slice intake") survives; the phase shape wants
# letter+digit, so a bare algorithm phase number survives.
label='(\btodo[ \t]*[-_][ \t]*[0-9a-f]{4,}\b)'
label+='|(\btodo\([a-z][a-z0-9_-]*\))'
label+='|(\bepic\b[ \t]+[a-z0-9_-]*[0-9][a-z0-9_-]*)'
label+='|(\bslice\b[ \t-]+[a-z0-9_-]*[0-9][a-z0-9_-]*)'
label+='|(\bphase\b[ \t]+[a-z][0-9]\b)'
label+='|(\b(?:pre|post)-epic\b)'
# Project work-item labels. The token IS the anchor: none of these has an
# ordinary-prose reading, so no band digit rule is needed beside it. Character
# classes keep this detector from citing itself.
label+='|(\bsimp[i]pe[0-9]*\b)'
label+='|(\bverif[y][0-9]+\b)'
label+='|(\bspik[e][ ,]+findings?\b)'
label+='|(\bpr[g]-[0-9]+\b)'
label+='|(\bf[f]-t[0-9]+\b)'
label+='|(\bl[w]-t[0-9]+\b)'
label+='|(\[[d]iag\])'

# Review-owned residue shapes, ratcheted by comment-hygiene-ratchet.txt.
# Character classes keep this detector from citing itself in its own header.
dangling='([,;][[:space:]]*\))'
dangling+='|([—–][[:space:]]*\))'
dangling+='|([^[:space:]][[:space:]]+[.;:][[:space:]]*$)'
dangling+='|(^[^()\n]*[A-Za-z0-9_`][[:space:]]+\)([[:space:]]|[.,;:]|$))'
retired='(\brevm\b)'
retired+='|(\bsim::evm::)'
retired+='|(\bBotStateDb(::|\.)storage_ref\b)'
retired+='|(\bfall[ \t]+back\b[^\n]*(?:\n[ \t]*(?://+|#|\*)[^\n]*)?\bto[ \t]+`?eth_abi\b)'
trace='\b(?!PUSH[0-9]{1,2}\b|(?:DUP|SWAP|LOG)[0-9]{1,2}\b|(?:V[0-9]){2,3}\b|TOKEN[0-9]+\b|(?:EIP|ERC|BIP|PEP|SHA|BASE)[0-9]{1,4}\b|U?INT[0-9]{1,3}\b)(?=[A-Z0-9]{6}\b)(?=[A-Z0-9]*[0-9])(?=[A-Z0-9]*[A-Z])[A-Z0-9]{6}\b'

# --- Run --------------------------------------------------------------------
# Anchored shape pass + review-residue passes. The label pass runs with -i, the
# citation pass without; the retired pass is multiline because a wrapped claim
# can put "fall back" and its eth_[a]bi target on adjacent comment lines. rg
# exits 1 for "no match" and 2 for "could not scan", so a pass that fails to
# examine the tree is a refusal, never a green over nothing.
tmp="$(mktemp -d)"
trap 'rm -rf "$tmp"' EXIT
set +e
rg -n -P --no-heading -e "$cite" "${globs[@]}" "${paths[@]}" >"$tmp/cite" 2>"$tmp/cite.err"
cite_status=$?
rg -n -P --no-heading -i -e "$label" "${globs[@]}" "${paths[@]}" >"$tmp/label" 2>"$tmp/label.err"
label_status=$?
rg -n -P --no-heading -e "$dangling" "${globs[@]}" "${paths[@]}" >"$tmp/dangling" 2>"$tmp/dangling.err"
dangling_status=$?
rg -U -n -P --no-heading -e "$retired" "${globs[@]}" "${paths[@]}" >"$tmp/retired" 2>"$tmp/retired.err"
retired_status=$?
rg -n -P --no-heading -e "$trace" "${globs[@]}" "${paths[@]}" >"$tmp/trace" 2>"$tmp/trace.err"
trace_status=$?
set -e
for status in "$cite_status" "$label_status" "$dangling_status" "$retired_status" "$trace_status"; do
  if [ "$status" -gt 1 ]; then
    echo "comment-hygiene: rg exited $status; refusing to certify a tree it could not scan" >&2
    cat "$tmp"/*.err >&2
    exit 1
  fi
done

# Comment lines ONLY (the header defines the line-scope rule).
comment_lines() {
  local cls="$1"; shift
  awk -v cls="$cls" '
    {
      i = index($0, ":"); path = substr($0, 1, i - 1); rest = substr($0, i + 1)
      j = index(rest, ":"); body = substr(rest, j + 1)
      c = body; sub(/^[ \t]+/, "", c)
      if (c ~ /^\/\// || c ~ /^\/\*/ || c ~ /^\*/ || (c ~ /^#/ && path !~ /\.(rs|sol)$/)) {
        if (cls == "") print $0
        else print cls "\t" $0
      }
    }' "$@"
}

hits="$( { comment_lines "" "$tmp/cite"; comment_lines "" "$tmp/label"; } | awk '!seen[$0]++')"

if [ -n "$hits" ]; then
  {
    echo "comment-hygiene: a work-tracker citation, a migration-work-item label, or"
    echo "  a change-narration label is banned in code (AGENTS.md 'Comment Hygiene',"
    echo "  docs/comments.md). Code describes the present: state the rule the change"
    echo "  introduced in prose, point at the test that pins it, or delete the sentence."
    echo "  There is no census and no waiver; the repair is always an edit."
    echo "  fix: strip the band from the line above (docs/comments.md)."
    printf '%s\n' "$hits"
  } >&2
  exit 1
fi

: >"$tmp/new_tagged"
comment_lines dangling "$tmp/dangling" >>"$tmp/new_tagged"
comment_lines retired "$tmp/retired" >>"$tmp/new_tagged"
comment_lines trace "$tmp/trace" >>"$tmp/new_tagged"
awk -F'\t' '!seen[substr($0, index($0, "\t") + 1)]++' "$tmp/new_tagged" >"$tmp/new_unique"

ratchet_row() {
  awk -F'\t' '
    {
      raw = substr($0, index($0, "\t") + 1)
      i = index(raw, ":"); path = substr(raw, 1, i - 1); rest = substr(raw, i + 1)
      j = index(rest, ":"); body = substr(rest, j + 1)
      sub(/^[ \t]+/, "", body); sub(/[ \t]+$/, "", body); gsub(/\t/, " ", body)
      print path "\t" body
    }' "$@"
}

if [ "$rows_mode" -eq 1 ]; then
  ratchet_row "$tmp/new_unique" | LC_ALL=C sort
  exit 0
fi

if [ "$baseline" != /dev/null ] && [ ! -f "$baseline" ]; then
  echo "comment-hygiene: ratchet baseline missing: $baseline (an absent ratchet cannot certify the review-class surface)" >&2
  exit 1
fi

set +e
awk '
  /^[ \t]*$/ || /^[ \t]*#/ { next }
  {
    i = index($0, "\t")
    if (i == 0) {
      print "comment-hygiene: malformed ratchet row (no tab): " $0 > "/dev/stderr"
      bad = 1
      next
    }
    path = substr($0, 1, i - 1)
    body = substr($0, i + 1)
    sub(/^[ \t]+/, "", body); sub(/[ \t]+$/, "", body); gsub(/\t/, " ", body)
    print path "\t" body
  }
  END { if (bad) exit 2 }
' "$baseline" >"$tmp/base_keys" 2>"$tmp/base.err"
base_status=$?
set -e
if [ "$base_status" -ne 0 ]; then
  cat "$tmp/base.err" >&2
  exit 1
fi

root="$(pwd -P)"
report_stale=0
case "$baseline" in
  "$root"/*) report_stale=1 ;;
esac

set +e
awk -v basefile="$tmp/base_keys" -v report_stale="$report_stale" '
  BEGIN {
    while ((getline row < basefile) > 0) base[row]++
    close(basefile)
  }
  {
    i = index($0, "\t"); cls = substr($0, 1, i - 1); raw = substr($0, i + 1)
    i = index(raw, ":"); path = substr(raw, 1, i - 1); rest = substr(raw, i + 1)
    j = index(rest, ":"); line = substr(rest, 1, j - 1); body = substr(rest, j + 1)
    norm = body; sub(/^[ \t]+/, "", norm); sub(/[ \t]+$/, "", norm); gsub(/\t/, " ", norm)
    key = path "\t" norm
    actual[key]++
    if (actual[key] > base[key]) {
      print "  fresh [" cls "] " path ":" line ": " body
      fresh = 1
    }
  }
  END {
    if (report_stale) {
      for (k in base) {
        if (base[k] > actual[k]) {
          sep = index(k, "\t")
          print "  stale baseline row (no live hit; delete when burning down): " substr(k, 1, sep - 1) ": " substr(k, sep + 1) > "/dev/stderr"
        }
      }
    }
    if (fresh) exit 1
  }
' "$tmp/new_unique" >"$tmp/fresh_report" 2>"$tmp/stale_report"
ratchet_status=$?
set -e
if [ "$ratchet_status" -gt 1 ]; then
  cat "$tmp/stale_report" >&2
  echo "comment-hygiene: ratchet comparison failed" >&2
  exit 1
fi

if [ -s "$tmp/fresh_report" ]; then
  {
    echo "comment-hygiene: new dangling-citation, deleted-seam/API, or bare-tracker"
    echo "  hit(s) outside the review-class ratchet baseline (docs/comments.md)."
    echo "  Code describes the present: delete the stranded punctuation or retired"
    echo "  name and state the live contract, or replace a tracker token with the"
    echo "  rule it introduced and the test that pins it. The baseline burns down; it"
    echo "  never admits a new hit."
    echo "  baseline: $baseline"
    cat "$tmp/fresh_report"
  } >&2
  exit 1
fi

if [ -s "$tmp/stale_report" ]; then
  cat "$tmp/stale_report" >&2
fi
exit 0
