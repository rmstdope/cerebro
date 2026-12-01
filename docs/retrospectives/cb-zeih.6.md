# cb-zeih.6 — a test inserted above another took its doc comment; a new WorkBuckets field reddened the web console

## A new test inserted above a doc-commented test stole its doc comment

**What happened.** The first full gate went red in `fleet-view/tests/item_adjacency.rs`. I had
inserted a new test in `fleet-view/src/model.rs` directly below the `///` doc comment of
`partition_beads_puts_an_agreed_bead_in_its_own_bucket`, so the comment now sat on my test. The
guard read that as the existing item losing its metadata. Fixed by moving the comment back.

**Why.** I put the insertion point at the line after the previous test's closing brace. That line
is the start of the next item's doc comment, not of the item.

**Cost.** One full gate run, about nine minutes, plus a commit (6a388eb).

**Prevent by.** Anchor an inserted test on the next item's first `///` or `#[` line, not on its
`fn` line. Or run `cargo test --locked --test item_adjacency` before the full gate whenever a
Rust diff adds items between existing ones; it takes seconds.

**Seen before.** The guard, yes: cb-wklg changed an attribute on an existing item. This cause,
no: grepped `docs/retrospectives/` for `item_adjacency` and `doc comment`.

## A new field on fleet-view's WorkBuckets reddened web-console's service test

**What happened.** I added `reviews` to `cerebro_tui`'s `WorkBuckets`. The second full gate went
red in `web-console/tests/service.rs`, which compares `/api/work` against a literal JSON string
with no `reviews` key. The web console's UI also had to fold the new bucket into a view, or those
beads would disappear from it.

**Why.** `cerebro-web` serialises `WorkBuckets` straight through `cerebro_tui::ReaderPaths`, so
any field added to the fleet view's model becomes part of the web API. The bead scoped the web
console *out*, and the plan did not name it.

**Cost.** One full gate run, and an unplanned change to the web console UI and its Playwright spec.

**Prevent by.** Planning (`produce-bead`, *Files to change*): a change to a type in
`fleet-view/src/model.rs` that `web-console/src` serialises names `web-console/tests/service.rs`
and `web-console/ui/src/work.tsx` as touched, even when the web console is out of scope.

**Seen before.** No: grepped `docs/retrospectives/` for `WorkBuckets` and `service.rs`. The one
hit, cb-3a2z, is a socket fixture flake.
