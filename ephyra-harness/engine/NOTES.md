# Ephyra harness for the Omnigraph engine and catalog

Standalone crate (own `[workspace]`). Build with `CARGO_TARGET_DIR=/home/yawd/Projects/omnigraph/target`.
Schema under test: `Person { name @key, age: I32? }`, `Knows: Person -> Person { @key(@src, @dst), w: I32? }`.
Key space of four names, so collisions, conflicts and orphans are common.

Already covered upstream (not duplicated): `proptest_equivalence.rs` (Expand-mode query
equivalence), `merge_truth_table.rs` (one op per side, every pair).

## Properties

1. **Branch model** (`tests/branch_model.rs`). Sequences of loads (append, upsert, replace,
   overwrite), mutations (insert, upsert, update, delete with cascade, edge insert/delete),
   branch create/delete and merges in both directions, against a reference model of rows per
   branch plus the commit DAG. After every op the export of the touched branches equals the model;
   a refused op changes nothing.
   Sources (`docs/dev/contract.md`): E2 "publishes one commit or none"; E3; write:2 ("An `insert`
   only creates ... `upsert` changes only the properties supplied ... `replace` writes the entire
   row"); write:5 (load modes, "Duplicate declared keys in one input are refused", "`overwrite`
   makes each supplied type exactly the batch's rows"); write:6 (endpoints, delete cascades both
   directions, a load leaving an edge without an endpoint is refused); merge:1-3 (keyed three-way
   merge, same change kept once, divergent changes conflict, orphan edges refused); merge:5
   (nothing resolved automatically).
2. **Change feed / diff** (`tests/branch_model.rs`, same sequences): to be added after property 1 is clean.
   read:5 "never skips a commit"; read:6.
3. **Export/load round trip** (`tests/branch_model.rs`, end of each sequence): exporting a branch
   and loading it with `overwrite` into a fresh graph gives the same export. Boundary, Copies:
   "`export` followed by `load` reproduces the ids, values and edges of one branch at one commit."
4. **Maintenance is invisible** (`tests/branch_model.rs`, end of each sequence): exports before and
   after `ensure_indices`/`optimize` are equal. E7, read:11.

## Triage log

- `Load(1, Append, [P(d)]), Delete(main, d), Merge(main, b1)`: the engine said
  `AlreadyUpToDate`, the model said `FastForward`. Deleting a key that does not
  exist publishes no commit (`MutationReceipt.commit == None`), and the model
  had advanced the head anyway. **Test bug.** The engine meets the
  `write.changes` target ("none when no value would change"). The model now
  follows the receipt: without a commit the state must be unchanged and the
  head stays put. Doc note: the `G6` row ("a write that changes no value still
  publishes a commit") is stale for mutations that match no rows.
- The "merge net zero" label that was in an earlier version is withdrawn. That case was the
  no-commit delete above: the source never moved, so the merge base was its head.
  The engine has no net-zero detection for three-way merges.
- `SetAge(main, a, 0), Merge(main -> b1), Merge(b1 -> main)`: the engine answered
  `FastForward` and published a commit, and the model said `AlreadyUpToDate`.
  **Real**, low severity: E1 in FINDINGS.md. The model now follows merge.md
  ("every publishing merge, a fast forward included, writes its own commit").
  The known case is accepted under the label `KNOWN ff with no change`.
