# Comment hygiene

Rules for comments in code (Rust and Python). They exist because the
2026-09-15 tech-debt survey found the dominant failure modes: dead
task-tracker citations, gate-state narration, sequencing rules written
in prose, and acceptance criteria summarized as IDs.

## The first-home test

Every comment makes a claim. Put it in the FIRST home that can carry it,
and stop there:

1. **The code.** A name, type, enum, state machine, or function boundary.
   Temporal rules fit here: "call invalidate after any mutation" is a
   setter that does it; "must be called before the solve lane runs" is a
   phase type. If the comment can be made unenforceable-by-comment
   (compiled into the signature or a typestate), that is home 1.
2. **The comment.** The **why**: the invariant, the constraint imposed
   from outside the call site, the alternative that looks correct but
   is not, the external source of truth. Test: the comment survives a
   rename and still teaches something the signature cannot.
3. **The test.** Acceptance criteria live as a test name and assertion.
   A comment may point at the test (name it, or reference the fixture);
   it may never summarize the verdict ("per ergo DLSKD7 this must fire").
4. **The docs.** Ship history, measurements, decision rationale, and
   terminology live in `docs/adr/`, `docs/architecture/`, and
   `GLOSSARY.md` respectively — never in the code file's changelog voice.

## Banned in code

Anything that must be resolved outside the file AND is not permanent:

- **Task-system IDs** (ergo epic/task IDs, any 6-character tracker
  reference). Git commit messages carry them. Measured 2026-09-15:
  237 in-code citations, zero resolvable. Task IDs are "planning"
  artifacts, not "explanation" artifacts.
- **Migration work-item labels**: `ADR-005 slice 14j`, `Plan 102`, `slice-3b`.
  A slice is an ephemeral work item exactly like a tracker ID: the rule it
  introduced belongs in the comment, the sequencing history in the ADR. A
  sentence describing a then-future ("the pump lands in slice 5") that has
  since landed is stale on arrival — rewrite it in the present tense or delete
  it.
- **Gate narration**: "RED pin", "RED→GREEN", "post-fix", "until X
  merges". Code describes the present. Once a gate passes, the comment
  is sediment — delete it in the same change that proves it.
- **Provenance narration**: "split out of former monolith", "moved
  from py_binding.rs". `git log --follow` owns history.
- **Restating the code**: a comment the reader can skip without loss
  is deleted, not trimmed. If a comment's info became visible in the
  signature, the comment goes.

## Deleting with the change

When a change invalidates a comment's claim (fixes the bug it explains,
upgrades the sequencing it guards, closes the gap it describes), remove
or rewrite it in the same commit. Stale comments are defects, not
documentation debt; treat them like failing tests.

## Naming and language

Use the ubiquitous language (GLOSSARY.md); if you coin a term in a
comment, add it there instead. Docstrings on the Python public API are
not optional and are not the target of these rules — they follow their
existing conventions.

## Mechanical check

The enforced gate is `just lint-comment-hygiene`: anchored shapes are zero
tolerance, and three review-owned residue classes are ratcheted against a
checked-in baseline, over the code-ish file classes in git's index. The
anchored passes catch tracker citations (`ergo <ID>`, `ergo epic|task|slice <ID>`, a bare
`epic|task|slice <ID>`, RED/GREEN gate narration next to an ID),
migration-work-item labels (`slice 14j`, `slice-3b`, `Plan 102`, `plan-101`),
`TODO-<hex>` / `TODO(<word>)` tracker IDs, `Epic <token>` / `slice <token>` /
`Phase <letter><digit>` labels (the epic and slice shapes require a digit in
the token, so "an epic feature" and "the two-slice intake" are prose), the pre-
and post-epic forms, the project round-and-step labels (`SIMPIPE` / `SIMPIPE<n>`,
`VERIFY<n>`, a `spike finding` citation, `PRG-<n>`, `FF-T<n>`, `LW-T<n>` — an
`<n>` is one or more digits, so `SIMPIPE10` and `VERIFY10` are labels too),
and the concrete incident labels a change leaves behind (a retired-artifact note, the
repair's name, a grep-compat marker, a crash ordinal, gate placeholders).
The three **ratcheted residue classes** make the review-owned defects mechanical
without a per-token waiver list:

- **dangling citation artifacts**: punctuation stranded where a citation or
  label was stripped before the scan — a comma or semicolon before a closing
  paren, an em/en dash before a closing paren, a word followed by spaces and a
  closing paren with no opener on the line, and a space before a terminal
  period/colon/semicolon. Code-block closers, quoted signatures and spaced math
  are valid neighbors and pass.
- **deleted-seam and deleted-API references**: the retired `revm` engine name
  (evm2 is the engine; no `revm` exists in the tree), the deleted
  `sim::evm::` module path, the deleted `BotStateDb::storage_ref` accessor
  (live: `get_storage`), and an affirmative fallback-to-`eth_abi` claim.
  Parity pins and comparisons to `eth_abi` pass, and a negative no-fallback
  contract passes.
- **bare six-character tracker tokens**: a six-character uppercase alphanumeric
  token carrying both a letter and a digit, excluding standard, opcode,
  token-ordering and version-family spellings (for example `PUSH20`, `TOKEN0`,
  `PEP440`, `V2V4V3`).

The baseline lives at `scripts/hooks/comment-hygiene-ratchet.txt`, one row per
existing hit (`path<TAB>trimmed comment line`). A hit outside the baseline, or
any occurrence count above its baseline rows, fails the gate; a stale row is
reported for deletion on a normal tree run. The baseline burns down to zero —
it never admits a new hit. Anchored shapes have no baseline and no waiver.
It reads **comment lines only** — a line whose first non-space characters open a
comment (`//`, `/*`, a block-comment continuation, or `#` outside Rust and
Solidity). A code line is out of scope, so a label inside a single-line string
literal — a log message, a metric description, an exception sentence — is
behavior, not a comment, and does not fail the gate; the reviewer still reads it
for a citation that should have gone to the ADR. The test is line-based, not a
lexer: a **multiline string's content line** that itself begins with a comment
opener is read as a comment, and a label on it fails the gate (the fixture
`test_a_multiline_string_content_line_opening_like_a_comment_is_a_comment` pins
that). Keep bands out of such lines.
There is no census and no waiver: a red gate is repaired by editing the code.
See [gate ratchets](gates.md) for the shapes, the scope, and the entry recipe.

Classes still **review-owned**, not gate-owned, because their surface forms
remain indistinguishable from live prose:

- an **all-letter bare token or commit hash with no anchor word**: a
six-character word or a bare commit hash such as `9e8db621e` in a comment.
An acronym, an EVM opcode and an all-letter citation share one shape; the
mixed letter+digit tracker shape is gate-owned above.
- an **unresolvable label**: a tag that names no work item a reader can look up
(`Q6`, `S12`, `unit 1316`, `decision (a)`). There is no prefix to anchor on:
the same three characters are an ordinary identifier somewhere else.
- the bracketed `[DIAG]` tag in COMMENTS is gate-caught (card IWWWIW; the
detector matches the bracketed form). The pump's runtime log prefix is a
string, not a comment: runtime strings printing it are outside the gate's
comment scan, and comments referencing those logs name the prefix unbracketed
(`DIAG`).
- **broad past-voice narration**: a permanence assertion (`must STAY`, `the
guard STAYS`), the value a change replaced (`the prior constant`), slice-dated
deletion and then-future prose (`deleted in slice …`, `a later slice's …`),
the containing change's play-by-play (`this chunk's change`, `… surfaces
fixed`), the fix's history voice (`pre-fix`, `post-fix`, `before the fix`),
past-voiced removal (`was removed`), and the unambiguous past-habitual `used
to` verbs (`used to live/exist/die/own`). Present-tense emphasis (`is
UNCHANGED`, `the mode STAYS`), present passive mechanism (`is removed when`,
`lands its own spans later`) and the present-purpose `used to <verb>`
ellipses plus one runtime refusal string's `used to be` clause are live prose,
and they are why a lexical matcher cannot be trusted on this class.

Reviewers read for every class above. A swept site states its claim in the
present ("the failure this pins: …", "without the cache, …").

The two-question test a reviewer applies to one candidate line:

1. Does the token resolve to a work item, a plan step, a round, or a tracker ID —
   something a reader would have to look up?
2. Does the sentence still say something true about the code once the token and
   the date are deleted?

`yes` then `no` is the repair: delete the token (or the sentence). Anything
else is a legitimate identifier or live prose, and it stays.

The optional grep below is a quick manual check for the worst offender
(tracker IDs):

```bash
git grep -nE '\berg(o)?[ :]*[A-Z0-9]{6}\b|-- .*\b[A-Z0-9]{6}\b' -- src rust/crates tests
```

Escape hatches: a TODO is allowed with an owner and a deadline, never a
tracker ID; binary-data hygiene ignores hex/base64 tokens that only
look like IDs.
