# Ephyra findings: Omnigraph storage and core

Tested at `b0f5a758` (main), Lance 15.0.0, toolchain 1.97.1. Harness: `ephyra-harness/` (standalone,
own `[workspace]`; not a member of the Omnigraph workspace). Every finding has a plain failing test
in `tests/repro_storage.rs` (run `cargo test --test repro_storage` from `ephyra-harness/`).

All four storage findings are in the published `omnigraph-storage` `StorageAdapter` API. No production
caller reaches them today (see "Reachability"), so they are latent contract violations.

## K1. A bounded read of an empty object fails (all backends)

- **Contract:** `read_text_if_exists_bounded`: "As `read_text_if_exists`, but refuses an object over
  `max_bytes`". `read_bytes_if_exists_bounded` is its binary sibling.
- **Input:** `write_text(uri, "")`, then `read_text_if_exists_bounded(uri, 1024)`.
- **Expected:** `Ok(Some(""))`, as `read_text_if_exists` answers.
- **Actual:** local `Generic LocalFileSystem error: Requested range was invalid`; memory and S3
  `Invalid range: Wanted range starting at 0, but object was only 0 bytes long`.
- **Cause:** `bounded_get` (`crates/omnigraph-storage/src/lib.rs`) reads `get_range(0..max+1)`; a
  byte range cannot read an empty object. `read_text_versioned_if_exists_bounded` already avoids this
  with a plain GET and a size check ("A plain GET, because an HTTP byte range cannot read an empty
  object").
- **Tests:** `k1_bounded_read_of_empty_object_{local,memory,simulated_s3}`.

## K2. `delete_prefix` on a URI that names one object

- **Contract:** "Delete every object under `prefix_uri` and the one at it. Idempotent."
- **Local filesystem:** `delete_prefix(<file>)` fails with `Not a directory (os error 20)`:
  `remove_dir_all` on a file.
- **Local durable read-through (shallow clone):** returns `Ok(())` and deletes nothing, for a base
  object and for a layer object alike. The local read-through branch returns before the final
  "delete the object at the exact prefix" step that the S3 path runs.
- **S3 read-through:** correct.
- **Tests:** `k2_delete_prefix_naming_one_object_{local,local_read_through}` fail;
  `k2_..._simulated_s3_read_through` passes.

## K3. `rename_text` onto its own URI deletes the object (memory, S3, Azure path)

- **Contract:** "Move a file, replacing any object at `to_uri`."
- **Input:** `write_text(u, "payload")`, `rename_text(u, u)`.
- **Expected:** the object survives (local filesystem: it does).
- **Actual:** in-memory and S3 adapters: the object is gone. `object_store`'s default rename is
  copy-then-delete, and the delete removes the copy. The adapter's own Azure branch (copy, then
  `delete(from)`) has the same shape.
- **Tests:** `k3_rename_onto_itself_{memory,simulated_s3}` fail; `_local` passes.

## K4. A read-through refusal leaves the storage scope uncertain

- **Contract:** `scoped.rs`: a scope tracks requests "that could overwrite a newer value if they
  land late"; `refused_before_applying` exempts requests the store refused before applying. Read-
  through mounts document two refusals made before anything is sent: renaming a base file and
  writing inside the reserved `__clone/` directory.
- **Input:** a `durable_read_through_scoped` adapter (local or S3) over a base holding `f0`;
  `rename_text(root/f0, root/moved)`.
- **Expected:** `Err`, scope not uncertain, `root/moved` still writable.
- **Actual:** the scope is uncertain, and every later write to `root/moved` (and every
  `delete_prefix` over it) fails with "a prior request ... has an unknown outcome and could still
  land; this key stays refused until a replacement scope". The same holds for a write into
  `root/__clone/x`.
- **Cause:** both refusals are `object_store::Error::Generic { store: "ReadThroughStore", .. }`, and
  `conditional::classify_failed_request` counts every `Generic` error as ambiguous unless its store
  is `InMemory` or the scope's own.
- **Impact if reached:** an uncertain scope blocks a clean server release (invariants: "Clean server
  release ... refuses sticky uncertainty"). Served clone roots use this scoped mount
  (`ClusterStore::for_clone_root`).
- **Tests:** `k4_read_through_refusal_leaves_scope_uncertain`,
  `k4_reserved_write_refusal_leaves_scope_uncertain`.

## Reachability

Production callers today: `delete_prefix` only on graph-root and lease directories; `rename_text`
with distinct names only; bounded reads of payloads that must parse (policies, bundles, claims,
graph-index artifacts), which are never empty; nothing renames a base file or writes into `__clone/`.

## E1. Merging back after a fast-forward publishes a commit that changes nothing (engine) — filed as #1746

Found by the second agent (`engine/tests/branch_model.rs`); reproducer verified by the main agent.

- **Contract:** `docs/user/branching/merge.md`: "Already up to date: the target already contains
  the source changes." "An already-up-to-date merge publishes nothing and returns `commit: null`."
  `docs/dev/contract.md`, `merge.changes`: "one commit on the target, or none".
- **Input:** write to `main`; merge `main` into `b1` (a fast-forward); merge `b1` into `main`.
- **Expected:** outcome `already_up_to_date`, no commit.
- **Actual:** outcome `fast_forward`, and a new commit on `main` whose data equals its parent's.
  Merging the two branches into each other in turn adds an identical commit every time.
- **Cause (agent's reading):** `crates/omnigraph/src/exec/merge.rs` decides "up to date" from
  history alone (near line 5266). The fast-forward into `b1` writes its own two-parent commit, so
  `main`'s head is the merge base on the way back, and the fast-forward path (near line 5374)
  publishes.
- **Caveat:** the guide's fast-forward rule ("the target still has the merge base's schema and
  table versions") is also literally true here, so the two outcome definitions overlap. The GQT case
  `merge_base_repeat_fast_forward_through_merged_parent.gqt` covers a repeated fast-forward with a
  write on the source in between, not this case.
- **Reachability:** any `branch merge`, in the sync-from-`main`-then-merge-back pattern. Data stays
  correct; the cost is an empty commit, an empty change-feed entry and a change-claiming outcome.
- **Related:** open #1430 (writes that change nothing still publish), the same problem for loads and
  mutations.
- **Known, not tracked:** PR #867 (closing #856, a different case: the same merge repeated after a
  new source write) states in its notes that this reverse merge "still reports `fast_forward` with a
  new commit, not `already_up_to_date`, which is still decided by head identity". No issue tracks it.
- **Test:** `engine/tests/repro_fast_forward_back_publishes_empty_commit.rs`
  (`merging_back_a_fast_forwarded_branch_publishes_nothing`).
