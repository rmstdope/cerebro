# Evidence page

Run `.cerebro/cerebro/scripts/evidence-page <bead-id>` and open the printed loopback URL.
The command serves only that bead until stopped with Ctrl-C. It reads
`.cerebro/evidence/<bead-id>.json` from this consumer's worktree, including changes made while
the page is open. The page keeps its snapshot until the reader chooses to reload.

`--at <commit>` serves the evidence as committed at that commit instead of the working tree; it is
how the fleet view's *Needs your review* (`o`) shows the navigator exactly the version they would
approve. `--since <commit>`, with `--at`, adds a *Changes since approval* block listing the code
files the builder changed between the two, for a head pushed after an earlier approval (what a
catch-up with the default branch brought in is left out); a commit that cannot be
read there shows an error in that block rather than an empty list.

Evidence is UTF-8 JSON, version 1. Producers of evidence must supply the title, both attention
arrays and the sections object. A missing section key means no evidence was supplied; malformed
data makes the whole page unreadable rather than hiding part of the report.

```json
{
  "version": 1,
  "title": "A change",
  "decisions": [
    {
      "question": "Should the team take this path?",
      "reason": "It changes the recovery procedure.",
      "source": "producer",
      "link": { "label": "Open the change summary ↗", "url": "https://example.org/change" }
    }
  ],
  "unverified": [
    {
      "check": "Large installation",
      "reason": "No representative installation was available.",
      "source": "producer",
      "link": { "label": "Open the test run ↗", "url": "https://example.org/run" }
    }
  ],
  "sections": {
    "security": [
      {
        "text": "The review found no new exposure.",
        "source": "reviewer",
        "link": { "label": "Open the review note ↗", "url": "https://example.org/review" },
        "visuals": [
          { "type": "image", "title": "Architecture", "alt": "A service reads a store", "url": "https://example.org/map.png" },
          { "type": "table", "title": "Checks", "columns": ["Check", "Result"], "rows": [["Login", "Pass"]] },
          { "type": "chart", "title": "Cases", "columns": ["Kind", "Count"], "rows": [["Pass", 12], ["Fail", 0]] }
        ]
      }
    ]
  }
}
```

The section keys are `outcome`, `abstraction`, `architecture`, `behavior`, `base-tests`,
`security`, `assumptions`, `errors`, `concerns`, `acceptance`, `requirements`, `departures`,
`blast-radius`, `reversibility`, and `review`. Each holds an array of claims; all claims remain
visible. `source` is `script`, `reviewer`, or `producer`; the renderer displays the full source
label but does not attest authorship. Evidence collection and the rule that script-checked facts
must come from scripts belong to the producers of the file.

Every item needs a nonempty descriptive link label and an HTTP(S) URL. Relative URLs resolve
against the page URL; the server does not serve arbitrary project files, so use a separately
accessible destination for proof or images. Links open in a new tab. Text is plain text, never
HTML. `visuals` is optional: images require a title, alt text and URL; tables and charts require
a title, nonempty column labels and rows of strings or numbers with one cell per column. Charts
also show their data in a table. An empty attention array is not an unverified check.

## Checked results

The facts a machine can check are not typed by anybody. `.cerebro/cerebro/scripts/evidence-collect
<bead-id>` runs at the reviewed code head and writes them into the file's top-level `checked`
block, with each fact's proof under `.cerebro/evidence/<bead-id>/`:

```json
"checked": {
  "version": 1, "commit": "<40 hex>", "patch": "<git patch-id>", "base": "<40 hex>",
  "facts": {
    "gate": { "passed": true, "proof": "proof/gate.log" },
    "tests": { "items": [{ "file": "tests/x.sh", "base": "failed", "head": "passed" }], "proof": "proof/tests.log" },
    "components": { "items": [".", "scripts"], "proof": "proof/components.txt" },
    "ratio": { "test": 40, "production": 20, "proof": "proof/ratio.txt" },
    "dependencies": { "items": ["serde"], "proof": "proof/dependencies.txt" },
    "requirements": { "items": [{ "id": "SET-1", "tests": ["tests/install.sh"] }], "proof": "proof/requirements.txt" }
  }
}
```

- `gate`: `gate_fast` run in the tree at HEAD.
- `tests`: each test file (`test_code_paths`) that the change adds or modifies, run with
  `test_file_command` (`{}` is its path) in two fresh exports. The first is the base with all of
  the change's test files laid over it, and the second is the head. Exit 125 on the head means
  "not a test file", and the file is left out. Without `test_file_command`, `gate_fast`,
  `test_code_paths` or `production_code_paths` declared, the collector refuses with exit 3.
- `components`: the directories of the changed files.
- `ratio`: non-blank added lines in test and in production paths.
- `dependencies`: names new in a changed `Cargo.toml` or `package.json`.
- `requirements`: `.cerebro/requirements.md` items whose `Proven by:` line names a changed test file.

The server answers `/reviewed` with `{commit, patch}` from `scripts/evidence-version`, and serves
`/proof/<name>.log|txt` from the bead's proof directory. The page shows the "Checked results"
section above the other evidence, stamped with the commit the scripts ran at. When the block's `patch` differs from the reviewed one, the
results are hidden as another version's. Evidence-only and retrospective commits, a catch-up
merge and the squash merge keep the patch, and a code commit changes it. A missing block reads as
no checked results, and a malformed one, or no answer from `/reviewed`, reads as results that
could not be opened. The rest of the page stays readable in both cases.

For a producer or bugfix bead, the builder commits this file in the bead's pull request after the
independent review. The builder's account and the reviewer's judgments are attributed separately;
the review packet excludes evidence itself. The bugfixer's `base-tests` section records the
reproduction failing on the base commit. An unavailable check is stated, not filled in as a pass.
The detailed collection and handover contract is in `skills/produce-bead`, *Evidence*.

## Epic review

Where `impl_review` covers epics (`review-needed epic <epic>`), the close walk in
`scripts/epic-family.sh` does not close an epic whose pieces have all closed: it labels it
`epic:review` and leaves it open, so it is in no release window until the navigator approves it.
The fleet view lists it under *Needs your review*, and `o` runs
`.cerebro/cerebro/scripts/epic-review-page <epic>`, which serves one page on a loopback port behind
a per-run token and prints its URL.

The page rolls up `scripts/epic-evidence <epic>`: the epic's outcome, one picture of every
component the pieces' checked results name, the components more than one piece changed, then each
piece's committed evidence in full, every claim labelled by its source. Approval is offered only
while every piece is closed with evidence (or none, or is a child epic approved in its own review)
and the rollup's version is still the one shown; `scripts/epic-review approve` closes the epic and
continues the walk upward. A send-back names the pieces to reopen and one finding; `scripts/epic-review
send-back` reopens each through `reopen-failed`, as a failed verification does, and the epic waits
again once they close. A child epic is never sent back: it has its own review. Nothing is written
until one of those succeeds. Approval records `epic_approved` on the epic before it closes, so a
failed close is retried by approving again. A send-back that reopens some pieces and then fails
exits 6 and prints `reopened <piece>` for each one it reopened; the page names them and offers no
retry. A decision the page stopped waiting for (60 seconds, after which the whole process group is
killed) is answered 504, and the page says it cannot tell whether anything was saved.
