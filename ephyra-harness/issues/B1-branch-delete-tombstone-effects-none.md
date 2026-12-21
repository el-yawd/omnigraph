**Title:** bug: a branch delete that fails after its tombstone answers `effects: none`

A `branch delete` is two publications: a tombstone on the branch's own chain (no writer-epoch
assertion), then the retired row on `main` (asserting `main`'s writer epoch), per
`docs/dev/recovery.md`, "Graph branch controls". When the second step is refused or fails, the
tombstone stays: the branch is left retirement-pending, listed, and refusing every read and write
with `branch_deleted` until a later `branch delete` finishes it. The failure still reports that
nothing was done.

- Contract `E4`: "A failure says what it left behind: nothing, part, or unknown".
- `docs/user/operations/troubleshooting.md` disposition table: "`none`, or `partial` when an
  earlier step of the write published".

## What a caller sees

- `DELETE /branches/{name}` → `409 writer_fenced` with `disposition.effects: none` (from an owner
  another server displaced), or `500 internal` with `effects: none` (the PUT of `main`'s
  `__manifest/_transactions/*.txn` failed: "storage mutation was fenced while this request was in
  flight"). The single-server instances are inside the supported topology.
- `branch merge` with `delete_branch`: `200`, `branch_deleted: false`,
  `branch_delete_error_details` with `effects: none`.

In both, the caller is told the branch is untouched, but every later read or write of it refuses
`branch_deleted` (and its unmerged commits are unreadable, `D1`). Expected: `effects: partial`
(the tombstone published), so the caller knows to finish the delete.

## Cause

`ManifestCoordinator::delete_branch_through` (`crates/omnigraph-catalog/src/lib.rs`, around the
`BRANCH_DELETE_POST_TOMBSTONE` failpoint) publishes the tombstone, then returns errors from
`settle_records(..)?` and the retired-row `publish_rows(..)?` unchanged. Nothing marks them as
following an earlier publication, although `CompletionEvidence::Partial` exists for exactly this
("an earlier step of the owning operation published ... and a later step failed"). The existing
failpoint test (`crates/omnigraph/tests/failpoints.rs`, the `BRANCH_DELETE_POST_TOMBSTONE` block)
asserts the error and the pending state, but not the error's completion evidence.

## Reproduction

Deterministic, in-process plus one helper process, against upstream `main` `5b7ab1c2` with the
engine's `failpoints` feature (no change to Omnigraph):

1. init a graph, `branch_create("feature")`;
2. park `branch_delete("feature")` at `catalog::BRANCH_DELETE_POST_TOMBSTONE` (`seam.hold()`):
   the tombstone has published, the retired row has not;
3. a second process opens the graph and calls `claim_branch_writer("main")`, as a successor
   server does;
4. release the delete.

```
delete error: writer fenced on branch 'main': the branch is at writer epoch 1 and this process
              held no epoch there; nothing was published
completion evidence: None
branch_list (fresh handle): ["main", "feature"]
read of feature: "branch 'feature' was deleted"
```

The test (`tests/b1.rs`, about 50 lines, plus a 10-line `claim` binary) asserts
`completion_evidence()` is `Some(PartlyPublished { .. })` and fails. Through the server the same
refusal is `409 writer_fenced` with `disposition.effects: none`, since only `PartlyPublished` maps
to `partial`. The message's "nothing was published" is also false here.

Also seen 7 times in 5 Jepsen-style fault runs (two servers on an S3 store, takeovers,
partitions, clock drift), including `500 internal effects=none` from the retired-row publish and
the `branch merge` + `delete_branch` form (`branch_delete_error_details.effects: none`).

## Suggested fix

Mark every error after the tombstone publish in `delete_branch_through` with
`OmniError::after_earlier_publication()` (the `settle_records` and retired-row `publish_rows`
`?`s), as other two-step operations do, and extend
`failpoints.rs::branch_row_faults_leave_the_rows_as_the_truth` to assert the evidence of the
`BRANCH_DELETE_POST_TOMBSTONE` failure.

## Related

- `G2` admits a displaced writer "can still delete a branch"; this is about misreporting what it did.
- `D12` concerns typing failures; here the failure is typed but its disposition is wrong.
- #1723 (closed): the merge-and-delete precondition.
