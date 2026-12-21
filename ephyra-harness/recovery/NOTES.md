# Ephyra recovery campaign: notes and triage log

Tested at `b0f5a758` (main), Lance 15.0.0. Crate: `ephyra-harness/recovery/` (standalone, own
`[workspace]`, `omnigraph-engine/failpoints` on). Build with
`CARGO_TARGET_DIR=/home/yawd/Projects/omnigraph/target`.

## Property: `recovery_matches_the_twin` (`tests/recovery_model.rs`)

A case is a random sequence of 2–10 steps over three branches (`main`, `b1`, `b2`), from a fixed
seed (a, b, c, a->b on main; b1, b2 forked). Steps: load (append, upsert, replace, overwrite),
insert, upsert, update, delete, edge insert and delete, branch create and delete, merge, optimize,
index build, cleanup (keep all / keep one), schema apply (add or drop an optional property).

Two graphs run the sequence: `A`, where one step is faulted, and the twin `B`, which never is.
Before the faulted step, `B` runs the step with every fail-capable seam counted; the fault is one
of the crossings it saw (seam, n-th crossing ≤ 3), so every fault is reachable.

Fault kinds:
- **Return**: the seam returns its `fail` effect in this process; the same handle continues, and a
  fresh handle must agree with it (recovery.md, Liveness).
- **Kill**: a child process (this test binary re-executed) opens the root, runs the step and calls
  `std::process::exit` at the crossing; the parent reopens from disk.

Checks after the faulted step, per branch (rows of Person and Knows, and the commit count):
- `E2`: `A` equals its state before the step, or the twin's state after it.
- `E4`: an `Ok` answer must have landed; an error that is a refusal or carries
  `CompletionEvidence::{BeforeEffect, Unpublished}` must not have.
- If it did not land, the step is sent again with no fault and must then equal the twin exactly
  (no residue, live handle).
- Every commit each branch lists reads at its snapshot (retained versions open).

At the end: `A` equals `B`; on both, index build, optimize, cleanup (keep one, age zero) and one
more write succeed; the rows still agree; every listed commit still reads.

## Triage log

1. **Model mistake: reading a reclaimed commit.** Seed 1, shrunk to `[Create(b1 from main),
   Delete(main, a)]` with the end-of-case `cleanup` (keep one, age zero): `list_commits` still
   lists older commits after `cleanup`, and a read of one is refused ("historical published dataset
   version ... was reclaimed"). Contract: only `reclaim` removes commits (`E7`, `reclaim:1`), and a
   read naming a reclaimed commit is refused (kinds table, `read.refuses`). Fixed in the oracle:
   each branch head must read; an older commit may fail only with a refusal naming reclamation.
   Note: the process ran out of stack in debug at the default size; runs use `RUST_MIN_STACK=256MiB`.
   Second look: the error is `OmniError::HistoricalVersionReclaimed`, which `is_refusal()` lists
   as not a refusal, and the server maps to an internal error ("a retention surprise"). The engine
   behavior is pinned by `point_in_time.rs::historical_read_of_reclaimed_version_is_typed`, so the
   oracle accepts it for older commits. Out of scope here, noted for the report: a served query at
   a cleaned-up commit answers 500 internal although the user guide documents the failure.

2. **Model mistake: the injected error's type.** Seeds 3 and 4, shrunk to `[Upsert(main, a, 0),
   …]` with a `Return` fault at `graph_publish.after_manifest_commit#1`: the write fails after its
   manifest commit, the graph moved, and the error is a refusal by type. The injected error is
   `OmniError::manifest(..)`, kind `BadRequest` (`omnigraph-core/src/seams.rs`, `injected`), which
   `is_refusal()` calls a refusal wherever the seam sits. In production the only error past that
   point is `manifest_internal` ("returned no graph commit record"), opaque, and nothing on the
   mutation path marks it `Unpublished` (the `.unpublished()` marks are in table-store staging and
   Blob writes). So the claim comes from the seam, not the engine. Oracle: an injected error's type
   claims nothing; `CompletionEvidence::{BeforeEffect, Unpublished}` the engine attached still does.

3. **Model mistake: maintenance commit counts.** Seed 3 rerun, shrunk to `[Load, Merge, Optimize,
   Indexes, Indexes]`: a Return at `optimize.before_compact#2` fails one table's maintenance while
   the others publish ("landed", rows equal), and a Return before `ensure_indices`' manifest commit
   publishes nothing. The twin's `optimize` built the declared indexes in its own commit; `A`'s
   last `index build` then has real work and publishes a commit the twin's no-op build did not.
   `optimize.rs` (`apply_optimize_table_effects`): "the next run plans the remaining index work
   again"; invariant 7: index coverage is derived state. Oracle: once a maintenance step leaves
   the commit counts apart, `A` and the twin compare by rows, and each data step with a fixed
   commit delta (not merge, create, cleanup, optimize, index build) must add the same commits on
   both. Before that, full equality as before.

4. **Model mistake: an interrupted branch delete.** Seed 4 rerun, shrunk to `[Delete(main, b),
   Optimize, DeleteBranch(b2), DeleteBranch(b1), …]`, Kill at `publish.pre_merge#2` in the
   delete of `b1`: `b1` stays listed and refuses reads with "branch 'b1' was deleted". This is
   the documented crash state (`docs/dev/recovery.md`, branch existence: tombstone on the
   branch's chain, then the retired row on `main`; "the next `branch delete` finishes it").
   Oracle: that state counts as not landed; the delete is sent again and must then equal the twin.
   Docs note: the contract's Kinds section lists the operations that are two steps (load onto a
   new branch, merge that deletes its source); `branch delete` (and `branch create`, item 5) are
   not listed, though recovery.md documents their intermediate states.

5. **Model mistake: an interrupted branch create.** A stored regression, `Create(b2 from b1)`
   killed at `publish.post_merge_pre_ack#1`: `b2` lists and refuses with "branch 'b2' is not
   ready: its create left no tree; delete it and create it again", the documented not-ready
   state. Oracle: delete it, create it again, then it must equal the twin.

## Runs after items 3–5

Seeds 3 and 4, 200 cases each plus the stored regressions, about 42 minutes each: both pass.
Per seed, roughly: 630 faulted steps (about half Kill), 60–70 Kill and 107–115 Return faults
landed, 130–160 of each kind not landed (sent again, equal to the twin), 1–2 interrupted creates
and 15–21 interrupted deletes finished by recovery, about 74 maintenance commit skews.
No step fell outside "before", "as the twin" or a documented intermediate state.
