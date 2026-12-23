# Specular findings: concurrent and distributed operations

Source: `5b7ab1c2`, clean clone at `/home/yawd/Projects/omnigraph-specular-src`, not modified. Paths
are under `crates/`. Method: Specular Lite. TLA+ models written from the code, checked with TLC, then
counterexamples replayed in the real engine. **Trace validation was not performed**: the models were
matched to the code by reading.

| | Finding | Status | Severity |
|---|---|---|---|
| S1 | A slow branch delete makes reads of `main` miss newer commits, acknowledged ones included | Reproduced | High |
| S2 | A read can answer from before a commit that `commit list` already showed | Reproduced | Medium |
| S3 | Two processes: a write is accepted on a branch after its delete succeeded | Model only, inside known gap `G2` | none given |

No violation was found in the merge and fork against `cleanup` handshake, in S3 lease takeover, or in
the branch lifecycle within one process, for the bounds [below](#checks).

## Reproduced bugs

### S1. A slow branch delete revives an old head, and reads miss newer commits

**Breaks** contract `read:2` ("a read sees every commit acknowledged before the read began") and the
advice in `E4` to settle an unknown outcome by reading. It needs one process that has claimed `main`,
which is the supported topology.

**Mechanism.** A process that claimed `main` records the version it last published. A read whose view
is at or above that version is answered without checking the store (`head_is_current`,
`omnigraph/src/db/graph_coordinator.rs:444`). A publication that fails withdraws the record, so that
reads check again. Two facts defeat this:

1. `branch_delete_impl` (`omnigraph/src/db/omnigraph.rs:4239`) publishes a retired row on `main` but
   takes only the deleted branch's gate, not `main`'s. It can overlap a write to `main` and other deletes.
2. `settle_claim_version` (`omnigraph-catalog/src/writer_epoch.rs`) computes
   `landed.unwrap_or(0).max(version)`. After a withdrawal the maximum is lost, so an older publication
   that settles late puts its older version back.

**Trigger with one handle (unknown outcome)**

1. A delete lands its retired row on `main` as version N; its answer is slow.
2. A write lands as N+1. Its answer and its read-back are lost, so the caller is told "in doubt".
3. The delete's answer arrives and N is recorded again.
4. The caller reads to find out what happened, and the write is missing, on every read.

A caller that then sends the write again gets `key_conflict` for a keyed insert, and a second entity
for an unkeyed one. The reads stay wrong until this process next publishes on `main`. A read of `main`
between steps 2 and 3 avoids it, since it installs the newer view.

**Trigger with two handles in one process (acknowledged write), with no failure at all**

1. Delete A lands on `main`; its answer is slow. The second handle reads.
2. A write lands and is acknowledged.
3. Delete B starts publishing on `main`, which withdraws the record.
4. Delete A's answer arrives. The second handle's reads miss the acknowledged write until B finishes.

If a failed write takes the place of delete B, the state lasts until the next publication.

**Output** (`output/repro-*.log`)

```text
durable head: [alice, bob]      server reads after the delete: [alice], [alice]
reader, after bob was acknowledged: [alice]      reader, after both deletes: [alice, bob]
```

**Scope.** Tested through the embedded engine, not over HTTP. By reading, the server opens one handle
per graph, so the first trigger is the one that applies to it. With one handle, the model finds no
missing *acknowledged* write (`ok_one_handle_acked`).

**Severity: High.** Wrong answers with no error, but stored data is not lost and a later publication
ends it.

**Novelty.** No matching issue or pull request in a search of the public tracker. The same code is on
`main` at `53a45354` (2026-12-22), by comparing source; the tests were not run there. By reading, it
became reachable when branch rows moved to `main` (#1504), on top of the probe skip (#1350); not
bisected. `docs/dev/writes.md` says that after a withdrawal handles probe "until the process's next
publication lands"; here an *earlier* publication ends the probing.

**Possible fix, checked in the model only.** Count withdrawals, and ignore a settle whose attempt began
before the latest one. `fix_S1_only` and `fix_S1_no_fault_write` then pass. Taking `main`'s gate in the
delete would also order them, at the cost of deletes waiting for writes; that was not modelled.

### S2. A read goes back behind a commit already shown

**Breaks** `read:2` ("a client's requests ... never go back in time") and the linearizability named in `E1`.

A write is durable, but its answer has not reached the server. `commit list` opens a fresh view and
shows the commit. A read on the same handle then uses the recorded version and answers from before it.
A write withdraws the record only when it fails; a claim and a branch row withdraw it before their put.

```text
commit list: ...1... -> ...2...      read after that list: [alice]      read after the answer: [alice, bob]
```

**Severity: Medium.** No failure is needed, but it lasts only until the write's answer arrives, and the
write is not yet acknowledged. **Novelty:** no matching report found.

**Possible fix, checked in the model only:** withdraw before the put, as the other two paths do.
`fix_both` passes. The cost is a head check for reads that overlap a write.

## Unconfirmed

### S3. A write lands on a branch after its delete succeeded (two processes)

Process A is creating a branch: its row exists, its tree does not. Process B's delete sees no tree and
skips the tombstone. A finishes the tree, and a writer opens the branch. B retires the row and reports
success. The writer's CAS covers the branch's own chain only, so it is acknowledged on a deleted branch.

Found by `Branch_two_processes_late` and consistent with the code (`delete_branch_by_row`,
`omnigraph-catalog/src/lib.rs:3091`); not reproduced. Contract gap `G2` already says branch create and
delete are safe from one process only, so this is a concrete case of it, useful when `G2` is closed.

## Other dispositions

- **Lease with a suspended owner** (`Lease_paused_long`): two owners can be active until the old one's
  next beat. Documented in `docs/dev/control-plane.md`; version CAS and the writer epoch guard publications.
- **Corrected in the models:** a guarded delete's head check first ran after the tombstone check, unlike
  the code, and gave a false counterexample.
- **Corrected in the tests:** the one-handle test first passed because an extra read refreshed its view.
  An early S2 test hung while opening a second handle during a parked write. That step was removed; the
  cause was not investigated, and a parked worker thread in the test is a possible one.
- **Already known, not counted:** #1746, #1757, #1758, #1774 and `../FINDINGS.md`.

## Checks

"Pass" means TLC searched every state within the bounds. It says nothing beyond them.

| Configuration | Bounds | Distinct states | Result |
|---|---|---|---|
| `S1_record` | 1 handle, 1 write, 1 delete, 1 fault | 281 | Violated (S1) |
| `S1_two_handles_acked` | 2 handles, 2 writes, 1 delete, 1 fault | 11,060 | Violated (S1) |
| `S1_no_fault` | 2 handles, 2 writes, 2 deletes, no fault | 16,529 | Violated (S1) |
| `S1_no_fault_write` | 2 handles, 1 write, 2 deletes, no fault | 6,986 | Violated (S1) |
| `S2_window` | 1 handle, 1 write, no fault | 11 | Violated (S2) |
| `ok_writes_only` | 2 handles, 3 writes, 2 faults | 10,126 | Pass |
| `ok_one_handle_acked` | 1 handle, 2 writes, 2 deletes, 2 faults | 324,589 | Pass |
| `fix_S1_only`, `fix_both` | 2 handles, 2 writes, 1 delete, 2 faults | 66,780; 122,385 | Pass (proposed fixes) |
| `fix_S1_no_fault_write` | as `S1_no_fault_write` | 54,724 | Pass (proposed fix) |
| `Branch_one_process` | 2 creates, 2 deletes, 2 writes, fully serialized | 835 | Pass |
| `Branch_recreate`, `Branch_guarded_recreate` | 2 processes, 2 creates, 1 delete, 1 write | 12,239; 9,401 | Pass |
| `Branch_guarded_write`, `Branch_two_deletes` | 2 processes, 1 create, up to 2 deletes or 2 writes | 6,470; 10,918 | Pass |
| `Branch_two_processes_late` | 1 create, 1 delete, 1 write | 214 | Violated (S3) |
| `Release_two_collectors` | 1 merge, 1 fork, 2 collectors, 1 crash | 305,962 | Pass |
| `Release_two_merges` | 2 merges, 1 fork, 1 collector, 1 crash | 32,488 | Pass |
| `Lease_code` | 15 ticks, a lease is 6 | 2,914,487 | Pass |
| `Lease_paused_within_margin` | 13 ticks, clock stops for up to 3 | 4,195,621 | Pass |
| `Lease_paused_long` | 18 ticks, clock stops for up to 8 | 164,972 | Violated (documented) |
| `Release_reach_*`, `Lease_reach_takeover`, `Lease_control_short_silence` | small | up to 77,886 | Violated, as intended: the other checks are not vacuous |

The two-process branch checks do not include `NoWriteAfterDelete`, which S3 breaks. State counts of
violated runs are where TLC stopped. One larger branch configuration (2 creates, 2 deletes, 2 writes
across two processes) did not finish in 150 s, after 5.5 million states with no violation; it was
replaced by the four smaller ones.

**Not covered:** schema apply, proposals and snapshots, cluster deployment, Azure admission, liveness
and fairness, crashes inside Lance, and real S3 (the reproductions use a local filesystem).

## Hardware

12 threads, 11 GB RAM, `/tmp` nearly full. Each TLC run had a heap of 600 MB to 1.5 GB, 1 to 4 workers
and, after the first exploratory runs, its state files on `/home`. The engine build ran under a 5 to
6 GB memory cap and reused the repository's `target/`. That is why the bounds are small.

## Run it again

```bash
cd ephyra-harness/specular
./run.sh MCHint S1_no_fault_write        # MODULE CONFIG [SECONDS]; HEAP and WORKERS are optional
./run.sh BranchLifecycle Branch_recreate # also: ReleaseHandshake, Lease
./build.sh 4                             # compile the tests with 4 jobs
./repro.sh                               # every bug test fails, the control passes
```

Minimal tests, one per issue: `repro/tests/s1.rs` ([S1](../issues/S1-slow-branch-delete-hides-acknowledged-write.md))
and `repro/tests/s2.rs` ([S2](../issues/S2-read-goes-back-behind-listed-commit.md)), each failing 5 of 5 runs.

The wider tests (`repro/tests/held_hint.rs`) use the engine's own `failpoints` seams to delay or lose an
answer. Five rounds gave the same result each time: four failures, each a `read:2` assertion, and the
control passing. Logs are in `output/`; the scope and assumptions are in
[modeling-brief.md](modeling-brief.md).
