# Evidence page

Run `.cerebro/cerebro/scripts/evidence-page <bead-id>` and open the printed loopback URL.
The command serves only that bead until stopped with Ctrl-C. It reads
`.cerebro/evidence/<bead-id>.json` from this consumer's worktree, including changes made while
the page is open. The page keeps its snapshot until the reader chooses to reload.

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

For a producer or bugfix bead, the builder commits this file in the bead's pull request after the
independent review. The builder's account and the reviewer's judgments are attributed separately;
the review packet excludes evidence itself. The bugfixer's `base-tests` section records the
reproduction failing on the base commit. An unavailable check is stated, not filled in as a pass.
The detailed collection and handover contract is in `skills/produce-bead`, *Evidence*.
