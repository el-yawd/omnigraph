# Modeling brief

Target: `/home/yawd/Projects/omnigraph-specular-src`, commit `5b7ab1c2`, clean tree. Not modified.
Paths below are under `crates/`.

The question: do Omnigraph's own coordination steps, the ones built on top of Lance's version CAS,
keep the promises of `docs/dev/contract.md` when requests overlap, answers are lost or a process
stops? Lance's CAS itself, query execution and the row-level merge are taken as given.

| Model | Mechanism | Source | Properties |
|---|---|---|---|
| `HolderHint` | A process that claimed `main` skips the head probe while its registry holds the version it last published. Mutations are serialized by `main`'s branch gate; a branch delete's retired row is published on `main` without that gate | `omnigraph-catalog/src/{writer_epoch,publisher}.rs`, `omnigraph/src/db/{graph_coordinator,omnigraph}.rs` | `read:2`: a read reaches every acknowledged commit, and never goes back. `writes.md`: with nothing running, the recorded version is the head |
| `BranchLifecycle` | Create (row, tree, ready), delete (tombstone on the chain, retired row on `main`), write (CAS on the chain only), recreate | `omnigraph-catalog/src/{lib,publisher}.rs` | One live row per name; nothing follows a tombstone; a delete that names a head drops no later commit; no write lands after its branch's delete was acknowledged |
| `ReleaseHandshake` | Merge: check, tag, check again. Fork: check inside the row's CAS. Cleanup: prepare, capture again, complete, sweep | `omnigraph/src/exec/merge.rs`, `omnigraph/src/db/omnigraph/collector.rs`, `omnigraph-catalog/src/cleanup_release.rs` | An admitted merge's or fork's snapshot is never swept |
| `Lease` | S3 lease: beats, owner deadline 2L/3, successor silence 3L/2, claim, if-match | `omnigraph-cluster/src/{lease,state_lock}.rs` | The owner sends nothing once a successor may claim |

Faults: lost answers, failed read-backs, puts that never land or land late, a collector that crashes
at any step, a stalled listing, a lost beat, an owner whose clock stops.

Left out: schema apply (exclusive gate), proposals and snapshots, cluster deployment and graph
removal, the Azure admission wrapper, the local filesystem's durability (`G1`), liveness and fairness.
Known reports are not candidates: `ephyra-harness/FINDINGS.md`, #1746, #1757, #1758, #1774, and the
contract's gaps `G1` to `G16`.
