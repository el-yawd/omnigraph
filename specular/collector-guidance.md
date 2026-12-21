# Omnigraph cleanup collector: modeling guidance

## Required

### Goal

- Decide whether `cleanup` (the collector) can make retained graph state unreadable, or publish a
  graph state that names reclaimed files, when it runs concurrently with writes, forks, merges,
  proposals and branch deletes, or when any participant crashes or a storage request lands late.

### Scope

- In scope: `cleanup` from its retention decision (the v20 cleanup release on `main`'s
  `__manifest` version file) through marking (retained `__manifest` versions, merge bases,
  proposal and unattached-snapshot tags, unpublished staging still under current publication
  authority) and sweeping (table versions, staged files by store-dated age, `__manifest/tree/`
  directories, retired branch entries). The concurrent operations it must be checked against:
  a graph write between its detached table commit and its `__manifest` publication (including the
  staged-object verification before publishing), `branch create` / fork from a commit, `branch
  merge` (merge-base selection), `branch delete` (tombstone, then retired row), `as commit`
  proposals and their later `commit publish`, `as unattached branch` snapshots, `optimize`.
- Boundaries/exclusions: Lance internals except where Omnigraph relies on a documented Lance
  behavior (`docs/dev/lance-fences.md`). Exclude query execution, policy, the HTTP server, and
  cloud-specific code paths. Cross-process `cleanup`, `branch create` and `branch delete` are an
  unsupported topology (`docs/dev/invariants.md`, "Branch creation/deletion and cleanup require a
  single writing process"); model concurrency inside one process plus crashes and delayed
  requests, and treat a second process only as a displaced earlier owner whose requests land late.
  Do not report behaviors already listed as known gaps: contract `G2` (a displaced writer can
  still delete a branch or finish a cleanup whose authority check passed), `G5` (a read racing
  cleanup may fail with an untyped error), `D1`.

### Priority Questions

1. When `cleanup` runs while a write has committed its detached table versions or staged files
   but not yet published its `__manifest` version, can the write then publish a pin or path that
   cleanup removed?
   Expected behavior: safety (invariant 5): every pin of every retained `__manifest` version on
   every live branch still opens and every path its manifest lists exists after the run; a write
   whose staged objects were reclaimed refuses with `StagedObjectExpired` and publishes nothing.
2. When `cleanup` races `branch create` (fork from a head or a published commit) or `branch merge`
   (merge-base selection), can a fork or merge use a snapshot the cleanup release excluded, or can
   the sweep remove a version a new fork or a still-selected merge base needs?
   Expected behavior: `reclaim:1`: cleanup keeps every live head, each still-retained merge base
   selected by the captured heads, and every unexpired proposal or snapshot; a fork or merge that
   needs a released snapshot refuses even if its files still exist.
3. When a proposal (`as commit`) or unattached snapshot is created, published (`commit publish`)
   or expires while `cleanup` marks and sweeps, can a readable proposal lose files, or a published
   proposal name reclaimed versions?
   Expected behavior: an unexpired proposal or snapshot stays fully readable; publishing it either
   lands a complete, readable head or refuses.
4. When `cleanup` crashes or is interrupted at any point (after recording its release decision,
   mid-sweep, during retired-entry removal) and is rerun, can the graph be left with a retained
   version that does not open, or with unreachable versions that a later run never reclaims?
   Expected behavior: safety on every run; progress (invariant 5): a table version no retained
   `__manifest` version names is gone after a run that retains nothing else, except unpublished
   staging whose publication authority is still current.
5. When `branch delete` (tombstone on the branch's chain, then retired row on `main`) or a delete
   and recreate of the same name interleaves with the collector's tree removal and its removal of
   retired entries through `UpdateConfig`, can a live branch lose its tree, or a retired entry
   persist forever?
   Expected behavior: a live row's tree and every tree a kept head's `base_paths` reach are kept;
   a retired row's entry is removed once its tree is reclaimed, deferred (not lost) on conflict.
6. When a storage request from the collector or a writer has an ambiguous outcome and lands late
   (a delete, a manifest write, a tag update), can it remove or overwrite state that a later step
   relied on?
   Expected behavior: ambiguity fails closed; no acknowledged graph state becomes unreadable.

### Must-cover Interactions

- `crates/omnigraph/src/db/omnigraph/collector.rs` (mark, `retained_versions`,
  `released_versions`, `retained_merge_bases`, `verify_staged_objects`, `sweep_table`) ↔
  `crates/omnigraph-catalog/src/cleanup_release.rs` (release preparation and completion).
- Collector ↔ graph write publication: `crates/omnigraph-catalog/src/publisher.rs`,
  `crates/omnigraph/src/db/graph_coordinator.rs`, `crates/omnigraph/src/table_store.rs`
  (detached commits, staged-object verification, `StagedObjectExpired`).
- Collector ↔ proposals and snapshots: `crates/omnigraph-catalog/src/unpublished.rs`.
- Collector ↔ branch lifecycle: `crates/omnigraph-catalog/src/branch_rows.rs` and the branch
  create/delete paths (tombstone, retired row, tree removal).
- Retention policy: `crates/omnigraph-catalog/src/retention.rs`.
- Consider: crash at every step boundary of each participant; interleaving of cleanup's capture
  of heads with publications that land after it; the seven-day orphan age measured by the store's
  own clock (`UNVERIFIED_THRESHOLD_DAYS`); late-landing requests from a displaced owner.

### Assumptions

- The store has one-winner creation of a name and read-after-write for completed writes
  (`docs/dev/contract.md`, Boundary, The store). A process may stop at any point; a store request
  may fail, land late or answer ambiguously; storage does not lie.
- Paths are relative to the source root (upstream `main` at `5b7ab1c2`). Treat the checked-out code as ground truth for behavior, and `docs/dev/contract.md`,
  `docs/dev/invariants.md` (invariant 5) and `docs/dev/recovery.md` as the intended contract.

## Optional

### Known Incidents and References

- `docs/dev/invariants.md` invariant 5: the collector's safety and progress properties, stated
  exactly.
- `docs/dev/recovery.md` (Pins, Ordering and visibility, Graph branch controls): crash states.
- `docs/rfcs/2026-10-10-unpublished-graph-commits.md`,
  `docs/adr/2026-10-11-unattached-graph-branches.md`, `docs/rfcs/0025-checkpoint-retention.md`.
- `docs/dev/lance-fences.md`, cleanup: stock Lance cleanup retains every detached version;
  Omnigraph traces graph snapshots instead.

### Suggested Starting Points

- `crates/omnigraph/src/db/omnigraph/collector.rs`
- `crates/omnigraph-catalog/src/cleanup_release.rs`
- `crates/omnigraph-catalog/src/retention.rs`
- `crates/omnigraph-catalog/src/unpublished.rs`

### Additional Exploration

- `optimize` publishing while cleanup marks (contract `maintain+reclaim`: optimize published
  first, the cleanup is refused).
