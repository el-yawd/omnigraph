# Ephyra change-feed campaign: notes and triage log

Tested at `b0f5a758` (main), Lance 15.0.0. Crate: `ephyra-harness/changes/` (standalone, own
`[workspace]`). Build with `CARGO_TARGET_DIR=/home/yawd/Projects/omnigraph/target`; runs use
`RUST_MIN_STACK=268435456`. Labels: `OG_CHANGES_LABELS=<file>`.

## Property: `feed_folds_to_every_head` (`tests/feed_model.rs`)

Contract: `read:5`, `read:7`, `reclaim:1`. API: `Session::poll_change_feed`
(`ChangeFeedRequest`: branch, position `Start(Now|AfterCommit|Beginning)` / `Cursor` /
`PageToken`, `max_changes`, `max_commits`) and `Omnigraph::capture_change_baseline` (a branch
head only; there is no baseline at an arbitrary commit). A debug build runs `change_lineage =
verify` by default (both comparisons, page fails where they disagree).

A case: 3–18 steps over `main`, `b1`, `b2` (optionally not forked, so `schema apply` is
admitted, `D6`): graph operations (loads in every mode, insert/upsert/update/delete, edge
insert/delete, branch create/delete, merge, optimize, index build, cleanup keep-all or keep-one,
schema apply adding/dropping an optional property), consumer subscriptions (baseline, after the
n-th newest commit, beginning, now), polls with random `max_changes` 1–4 and `max_commits` 1–3,
and repolls of a saved cursor. At the end, a fresh baseline and beginning consumer per branch,
and every consumer polled to its head.

Oracle: after every operation, the export of every branch head is recorded under its commit id
(a commit seen again must export the same). Per delivered block: first parent equals the
consumer's last applied commit; each change is well formed against the folded state (insert of
an absent key with only `after`; update with `before` equal to the folded image, `after`, and
before != after; delete with only `before` equal to the folded image; one change per entity per
block); the folded state then equals the recorded state of that commit. Partial blocks across
`MidBlock` pages are joined by cause. `caught_up` must be at the head. A baseline must be at the
head and equal its export. A repoll from a saved cursor must deliver identical complete blocks
(serialized). A refusal is allowed only for: the branch deleted, the branch recreated since the
cursor, history reclaimed (an aggressive cleanup ran after the consumer's position was a head),
or a schema commit in range.

## Triage log

1. **Model mistake: a feed behind the keep rule.** Seeds 1 and 2, shrunk to `[Upsert(main),
   Subscribe(main, Now), Cleanup(keep one)]`: the end-of-case consumer from `beginning`,
   subscribed after the cleanup, gets "change feed gap at commit …". `reclaim:1`: "A change-feed
   cursor retains nothing: a consumer behind the keep rule is refused and installs a new
   baseline." The oracle allowed a gap only for a cleanup after the subscription; it now allows
   it when a cleanup ran after the consumer's position was first a head.

2. **Model mistake: `now` resolves at the poll.** Seeds 1 and 2, the same shrunk case: a `now`
   consumer created early and first polled at the end caught up at a head newer than its model
   position. `ChangeFeedStart::Now`: "Capture the current head and position the cursor after
   it", when polled. The harness now polls `now` at subscription and keeps the cursor.
