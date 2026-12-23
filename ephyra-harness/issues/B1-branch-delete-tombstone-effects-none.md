**Title:** bug: a branch delete refused after its tombstone says nothing was published

### Actual result

A branch delete publishes a tombstone on the branch, then a retired row on `main`. When the second step is refused, the tombstone stays. The branch is still listed, and every read and write of it is refused `branch_deleted` until another delete finishes it.

The error still says nothing happened: `writer fenced on branch 'main': … nothing was published`, with no completion evidence. The server reports it as `409 writer_fenced` with `effects: none`, so a caller thinks the branch is untouched.

### Expected result

The answer says the delete left something behind: `effects: partial` (`CompletionEvidence::PartlyPublished` in the engine), as `E4` and the two-step note under Kinds in the contract require.

### Reproduction

With the engine's `failpoints` feature, on a local graph with `node Person { name: String @key }`:

1. Create branch `feature`.
2. Park `branch_delete("feature")` at `BRANCH_DELETE_POST_TOMBSTONE`.
3. From a second process, call `claim_branch_writer("main")`, as a successor server does.
4. Release the delete.

```
delete error: writer fenced on branch 'main': the branch is at writer epoch 1 and this process
              held no epoch there; nothing was published
completion evidence: None
branch_list: ["main", "feature"]
read of feature: branch 'feature' was deleted
```

It fails every time. Test: LINK-TO-b1-repro/tests/b1.rs. GQT cannot express this: it needs a delete paused partway and a second process.

The same answer showed up 7 times in 5 fault-injection runs of two servers on S3, both as `409 writer_fenced` and as `500 internal effects=none`. It also appears on `branch merge` with `delete_branch`, as `branch_deleted: false` with `effects: none` in `branch_delete_error_details`.

### Cause

`delete_branch_through` in `crates/omnigraph-catalog/src/lib.rs` publishes the tombstone, then returns errors from `settle_records` and the retired-row `publish_rows` with a bare `?`. Neither is marked with `after_earlier_publication()`. `failpoints.rs::branch_row_faults_leave_the_rows_as_the_truth` checks the leftover state but not the error's evidence.

### Version and environment

Upstream `main` at `5b7ab1c2`, debug build. Linux, local filesystem. The fault runs used RustFS.

Related: #1723 (the merge-and-delete precondition).
