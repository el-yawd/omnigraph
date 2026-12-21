# Jepsen phase 3: branches, merges, delete and recreate, optimize and cleanup under faults

Model-checked histories of HTTP clients of real `omnigraph-server` processes whose cluster root
is on S3 (RustFS), running a branch workload: inserts and reads on `main` and three work
branches, branch create, merge (both directions, between work branches, and with
`delete_branch`), branch delete and recreate, served `optimize`, and direct `cleanup` between
server lifetimes. Faults are phase 2's (`../jepsen2/NOTES.md`). Phase 2 tested conditional
writes on `main` only.

- Target: upstream `main` at `5b7ab1c2` through the clean clone
  `/home/yawd/Projects/omnigraph-specular-src`; `omnigraph-server` and `omnigraph` 0.18.2 in
  `/home/yawd/Projects/omnigraph/target/debug` (debug build).
- This crate is standalone (its own `[workspace]`), HTTP only: `cargo build --release`. One
  binary, `omnigraph-jepsen3`, with `clients`, `final`, `check` and `conflicts`.
- Data: `~/.cache/jepsen3/runs/<name>/`. RustFS and toxiproxy are the phase-2 containers
  (`jep2-rustfs`, `jep2-toxi`, data in `~/.cache/jepsen2/rustfs-data`); roots are
  `s3://jepsen/j3-<name>`.

## Setup

Same as phase 2 (RustFS `rustfs/rustfs:1.0.7` on `:19100`, toxiproxy `s3a` `:19201` for server
A and `s3b` `:19202` for server B, servers on `:18081` and `:18082`, lease 4 s unless stated,
bearer token `jep-token` for actor `act-jep`, `Omnigraph-Http-Api: 0.15` on every request) with
these differences:

- Schema (`cluster/elems.pg`): `node Elem { k: I64 @key  b: String }` for the main workload and
  `node Reg { k: I32 @key  v: String }` for the conflict rounds.
- Policy (`cluster/graph.policy.yaml`): `read`, `change`, `export`, `maintain` (branch scope
  any); `branch_create`, `branch_merge` (both scopes any); `branch_delete`, `branch_claim`
  (target scope any); `reclaim`.
- Servers start with `OMNIGRAPH_OPERATION_ROUTES=true`, so `POST /operations/optimize` is served.
- `cleanup` is not served: `maintain:2` refuses it while a server holds the cluster (checked:
  a direct `cleanup --claim` beside a serving owner answers `[state_lock_held]`,
  `effects: none`). It therefore runs in the `kill` nemesis while the server is down: after the
  SIGKILL, `cluster force-unlock <the dead owner's lock id>` (the owner has settled), a direct
  `omnigraph cleanup --target s3://… --graph g --keep 3 --confirm --yes --claim --as act-jep`,
  `cluster force-unlock` of the lock cleanup keeps (documented, `s3-cluster-roots.md`), then the
  restart. Cleanup is recorded in the history (`f: cleanup`, process 2000000). This is the
  supported topology ("branch create and delete and cleanup require a single writing process").

Reproduce:

```bash
cd ephyra-harness/jepsen3 && cargo build --release
scripts/run.sh NAME NEMESIS SECS SEED [CLIENTS]
#   NEMESIS: none | takeover | slowowner | drift | partition | kill
#   env: LEASE, CLEANUP_EVERY=N (kill only: cleanup on every Nth kill), KEEP (default 3), DRIFT
scripts/campaign.sh      # the runs below, in order (skips runs that have a summary)
scripts/campaign2.sh     # the conflict rounds, after campaign.sh
scripts/conflicts.sh NAME none|kill SECS SEED
scripts/campaign4.sh     # after the host reboot: reproducers, partition-l10-s2b, drift-s2, conflicts
scripts/campaign5.sh; scripts/campaign6.sh   # reproducer reruns (wider pause range; displaced owner)
scripts/repro-delete-displaced.sh ITER SEED            # finding 1, writer_fenced form (LAT, default 400 ms)
PAUSE_MAX=9000 scripts/repro-delete-fenced.sh ITER SEED merge   # finding 1, merge-and-delete form
scripts/probe.sh         # a scratch cluster and server a, for poking at routes by hand
python3 scripts/table.py RUN...   # runs-table rows
target/release/omnigraph-jepsen3 check --hist ~/.cache/jepsen3/runs/NAME/events.ndjson [--plant P]
```

Each run leaves `events.ndjson` (the history), `side.ndjson` (times and errors per operation),
`final.txt`, `check.txt` (= `summary.txt`), `nemesis.log`, `server-{a,b}.log`, and for kill runs
`cleanup.json` / `cleanup.err`.

## Workload

`clients` runs 5 or 6 concurrent clients, each bound to one server (round robin over the
servers the nemesis uses). Keys come from one counter, so every inserted element is globally
unique; nothing is ever updated or deleted, so merges never conflict and a branch's visible set
only grows.

- Clients 0, 1, 2 each **own** one work branch name (`w1`, `w2`, `w3`): only the owner creates,
  deletes or merge-and-deletes it, so a name's incarnations are sequential. The owner creates the
  branch when it believes it absent; otherwise 5% delete, 7% merge into `main` with
  `delete_branch: true`, else a shared operation. After a lifecycle answer of unknown outcome
  (or `branch_exists`, `branch_not_ready`, `branch_deleted` on create) the owner resolves by a
  detailed listing (`GET /branches?detailed=true`) and deletes a branch that is not ready
  (`head` null) or retiring (`retirement_pending`), as `recovery.md` documents.
- Shared operations (every client): 42% insert a batch of 1–4 elements on a random branch of
  `main`, `w1`–`w3` (one mutation, `insN`); 32% read every element of a random branch, recording
  the `graph_commit_id` the read names; 10% merge a random `w` into `main`; 8% merge `main` into
  a random `w`; 5% merge one `w` into another (or a read); and on the last client 3% a served
  `optimize` (a fresh ULID, polled to a terminal state).
- Outcomes: `200`/`202` with the contract header is `ok`; an error with
  `disposition.effects: none`, or a refused TCP connect, is `fail` (nothing done); anything else
  (timeouts, resets, `unknown`/`partial`, missing header) is `info`. A read that fails is a
  `fail` (it changed nothing). Clients back off 100 ms after a `fail`.
- Every invoke and completion is one `O_APPEND` line; the line index is the time.
- `final` (after the faults are cleared and the clients stopped, through one live server): list;
  delete-and-recreate every work branch that is not ready or retiring, create every absent one;
  read every branch; merge every work branch into `main`; read every branch again; then
  **backfill**: a snapshot read (`snapshot: <id>`) of every commit id the history names whose
  set no read saw, and `GET /commits/{id}` of every commit with no receipt, recorded in the same
  history (`snap`, `commit`).
- `conflicts` (merge:2, merge:5): rounds of keyed upserts on fresh branches `c1`, `c2`, `c3`; see
  the doc comment on `conflicts` in `src/main.rs`.

## Checks (`src/check.rs`)

Incarnations: for each work-branch name, the owner's (and the final phase's) lifecycle
operations in order, with listings resolving unknown outcomes, give a sequence of incarnations,
each with a start window `[create invoke, create completion or resolving listing]` and an end
window `[delete invoke, delete completion]`. An operation's *possible* incarnations are those
whose life overlaps its interval; it is *definite* when exactly one is possible and the
operation lies inside that incarnation's certain life. `main` has one incarnation.

1. **lifecycle-listing**: a listing by the owner never shows the name present with no create in
   doubt, or absent with no delete in doubt (`branch:4`).
2. **same-commit-same-set** (`E1`, `read:11`): every read naming one commit id sees one set.
3. **no-failed-or-unsent-keys** (`E4`): every key seen was sent by an insert, and never by one
   answered `effects: none`.
4. **batch-atomicity** (`E2`): every read sees all or none of each insert batch.
5. **commit-graph** (`E2`, `merge:1`, `merge:2`): for every commit with a known set and a parent
   with a known set (receipts, reads, backfill): the parent's set is contained; the new keys are
   exactly one whole batch sent to the commit's branch (none for an `optimize` or empty merge
   commit; exactly its own batch for an insert receipt); for a merge commit, exactly what its
   merged parent adds. This is the merge all-or-nothing check: no merge commit carries part of
   its source.
6. **merge-receipts**: `already_up_to_date` names no commit; `fast_forward` and `merged` name a
   commit with a merged parent; a merge-and-delete reports `branch_deleted`.
7. **no-phantoms-or-incarnation-leaks** (Definitions: "a deleted name that is created again is a
   different branch"; `branch:1`; `merge:1`): the earliest time each key can be on each
   incarnation, as a fixed point over inserts (`ok` or `info`, sent to that name while the
   incarnation could live), forks from `main` (a key on `main` before the create completed), and
   merges (`ok` or `info`; a key on a possible source incarnation before the merge completed
   reaches a possible target incarnation no earlier than the merge's invoke). A read may only
   see keys that could be on one of its possible incarnations before it completed. An element
   written to an earlier incarnation can reach a later one only through `main`.
8. **recency-and-durability** (`read:2`, `E4`): on each definite incarnation, the keys that have
   certainly arrived: an acknowledged insert (at its completion), an acknowledged merge (its
   merged parent's set when known, else what had certainly arrived on the source before the
   merge was invoked), a fork (the set of `from_commit_id` when known, else `main`'s certain set
   before the create). Every read of that incarnation invoked later sees them all. This includes
   `already_up_to_date` merges (the target holds the source) and every final read.
9. **merge-delete-source-moved** (Kinds): for each incarnation a merge-and-delete ended
   (`branch_deleted: true`), every acknowledged insert that could only have landed on that
   incarnation is in the merged parent's set (or, when that set is unknown, in final `main`).
   Otherwise the delete removed a source whose head had moved past the commit the merge read.
10. **final-liveness-and-union**: every final-phase operation succeeds (recovery from not-ready
    and retiring branches, recreate, reads, merges), and final `main` holds every key of every
    final work-branch read.
11. **reachable-commit-readable** (`D1`): a snapshot read is not refused for a commit that final
    `main` reaches through known parents and merged parents. Only a hard check in runs with no
    cleanup; with cleanup, the keep rule may reclaim such commits (`reclaim:1`), so refusals are
    reported for triage.
12. Cleanup (`G5`, `reclaim:1`): cleanup's effect is checked by 2, 5, 7, 8, 10 across server
    lifetimes; a failed read is never counted against the server beyond its error class, which
    `check` tallies (`read failures by code`).

The read:2 exception (a replaced owner reads its claimed branch without checking the head) is
not built in: a recency violation through a server that a takeover replaced would be triaged.

## Oracle validation

`check --plant P` corrupts a recorded history before checking. On the `smoke` history (no
faults, 60 s, 706 operations), each plant made the run `INVALID`, on these checks:

| Plant | What it does | Fired |
|---|---|---|
| `drop` | removes one acknowledged `main` key from the last read of `main` | recency-and-durability, batch-atomicity, commit-graph (parent's key lost), final-liveness-and-union |
| `phantom` | adds a key written to an earlier incarnation of `w1`, never merged to `main`, to a read of a later incarnation | no-phantoms-or-incarnation-leaks, same-commit-same-set, batch-atomicity |
| `halfbatch` | removes one key of a 4-key batch from a read holding the rest | batch-atomicity, same-commit-same-set, commit-graph, recency-and-durability |
| `halfmerge` | removes one key a merge brought from every read of that merge commit | commit-graph (a later commit adds keys that are no single batch), batch-atomicity |
| `deleted` | records a merge-and-delete that was refused its delete (`precondition_failed`, a concurrent insert) as having deleted the source | merge-delete-source-moved (the concurrent insert's keys are not in the merged parent), no-phantoms (later reads of the name have no incarnation) |

The unplanted `smoke` history is valid.

## Runs

Upstream `5b7ab1c2`, debug build, 5 clients (6 in the `-s2` runs), lease 4 s except
`partition-l10-s2b` (10 s). Each cell is `ok/fail/info` for that kind of operation, final phase
included. `merge` counts merges without `delete_branch`, and `merge+delete` those with it.
`snap` counts the final phase's snapshot reads; most of their failures in kill runs are commits
cleanup reclaimed, and elsewhere `bad_request` for commits of a deleted and recreated branch (`D1`).
Verdicts are from the final checker (after the oracle corrections below). `kill-s1` cleaned up on
every third kill and `kill-s2` on every second, with `--keep 3`.

| Run | insert | read | create | delete | merge | merge+delete | list | optimize | cleanup | snap | Faults | Checks |
|---|---|---|---|---|---|---|---|---|---|---|---|---|
| `smoke` | 174/18/0 | 166/2/0 | 26/0/0 | 11/0/0 | 107/13/0 | 14/0/0 | 1/0/0 | 1/0/0 | 0/0/0 | 156/15/0 | none | valid |
| `kill-s1` | 789/7726/135 | 836/6324/0 | 147/0/18 | 92/580/9 | 340/4325/113 | 71/759/27 | 101/1642/0 | 14/145/3 | 21/0/0 | 7/649/0 | 63 kills, 21 cleanups | valid |
| `takeover-s1` | 740/4392/0 | 647/3603/0 | 110/177/0 | 51/347/0 | 357/2428/0 | 75/473/1 | 17/319/0 | 9/62/2 | 0/0/0 | 631/46/0 | 29 pauses | valid |
| `slowowner-s1` | 672/4525/0 | 662/3557/0 | 112/306/0 | 52/307/0 | 334/2522/0 | 74/474/0 | 13/458/0 | 11/75/0 | 0/0/0 | 531/60/0 | 28 stalls | valid |
| `partition-l4-s1` | 728/6285/0 | 731/5162/0 | 105/251/0 | 58/451/0 | 368/3501/0 | 78/684/0 | 42/378/0 | 14/106/1 | 0/0/0 | 581/81/0 | 91 toxics | INVALID: lifecycle-listing |
| `drift-s1` | 674/2451/0 | 631/1924/0 | 183/1960/0 | 93/5/0 | 289/1412/0 | 120/8/0 | 3/34/0 | 7/24/0 | 0/0/0 | 501/88/0 | 2 live takeovers | valid |
| `kill-s2` | 843/9436/163 | 809/7900/0 | 92/0/16 | 57/565/4 | 399/5295/142 | 56/708/29 | 96/1424/0 | 11/145/3 | 30/0/0 | 6/736/0 | 61 kills, 30 cleanups | valid |
| `takeover-s2` | 790/5111/0 | 638/4288/0 | 105/318/0 | 55/306/0 | 342/2907/1 | 64/413/0 | 15/279/0 | 16/66/0 | 0/0/0 | 639/71/0 | 28 pauses | valid |
| `slowowner-s2` | 585/5247/0 | 569/4270/0 | 80/244/0 | 46/283/1 | 312/2923/0 | 41/371/0 | 25/755/0 | 9/79/0 | 0/0/0 | 476/51/0 | 29 stalls | INVALID: lifecycle-listing |
| `partition-l10-s2b` | 603/6745/0 | 532/5468/0 | 57/493/0 | 33/407/0 | 272/3829/0 | 45/552/0 | 20/444/0 | 8/87/1 | 0/0/0 | 476/69/0 | 95 toxics | INVALID: lifecycle-listing |
| `drift-s2` | 495/5450/0 | 467/4448/0 | 65/171/0 | 30/294/0 | 262/2964/0 | 37/405/0 | 32/349/0 | 10/89/1 | 0/0/0 | 383/43/0 | 23 live takeovers | INVALID: lifecycle-listing, recency-and-durability |

Every run's final phase recovered every branch (`final-liveness-and-union` ok), and final
`main` held between 1,115 and 1,817 keys. The three work-branch names went through 57–183
incarnations per run. Each run had 21–87 merge-and-deletes that deleted their source and
5–32 whose delete was refused `precondition_failed` because a concurrent insert had moved the
source (the case of #1723, closed; `merge-delete-source-moved` held in every run).

Conflict rounds (`conflicts`, `Reg` upserts, see Workload):

| Run | Nemesis | Secs | Rounds complete | Abandoned (fault) | `divergent_update` refusals | Violations |
|---|---|---|---|---|---|---|
| `conflicts-none` | none | 120 | 29 | 0 | 29 | 0 |
| `conflicts-kill` | kill (43 SIGKILLs) | 600 | 25 | 627 | 33 | 0 (7 reported before the oracle correction, 6 below) |

No read of `main` in either run ever held the `c2` value `y`. A conflicting merge was never
silently resolved, including after a `c2` merge of unknown outcome.

Reproducers (`scripts/repro-delete-*.sh`, see the triage log, item 1):

| Run | What | Iterations | Bug reproduced |
|---|---|---|---|
| `repro-delete-merge` | merge-and-delete, owner paused past its lease at 0–9 s, 150 ms S3 latency | 25 | 5 of 25 (iterations 3, 4, 16, 18, 21: pause at 7.1–8.6 s) |
| `repro-delete-delete` | plain delete, same, pause at 0–3 s | 25 | 0: answers `none` with the branch ready, or `outcome_unknown` with it retiring |
| `repro-delete-displaced` | plain delete by a drifted owner that B displaces, 400 ms S3 latency | 12 | 12 of 12 |

Fault time: about 2 h 45 min in all (kill 1,800 s, takeover 1,200 s, slowowner 1,200 s,
partition 2,160 s including the run the host reboot cut short, drift 1,000 s, conflicts 720 s,
reproducers about 30 min). `partition-l10-s2` died with the host at about 21:50 and was rerun as
`partition-l10-s2b` on a fresh root. The first reproducer attempt after the reboot never got a
server ready (its lease fenced before the first heartbeat while RustFS warmed up) and was rerun.


## Triage log

Each apparent failure, triaged against the contract, `recovery.md`, the branch docs and the
gap and decision rows.

1. **Bug: a branch delete that leaves a tombstone answers `effects: none`.** Checks fired:
   `lifecycle-listing` in `takeover-s1` (1), `partition-l4-s1` (2), `slowowner-s2` (1),
   `partition-l10-s2b` (1), `drift-s2` (2). In each, the owner's last lifecycle answer for the
   name said nothing was done, and its next listing showed the branch `retirement_pending`
   (reads and writes refused `branch_deleted`), cleared by the next `branch delete`. The seven
   answers:
   - plain `DELETE /branches/{name}`: `409 writer_fenced`, `effects: none`, from an owner that a
     takeover had displaced while it was stalled or drifted (`slowowner-s2` 1, `drift-s2` 2); and
     `500 internal`, `effects: none`, "single PUT of …/__manifest/_transactions/342-….txn
     failed … storage mutation was fenced while this request was in flight" (`partition-l4-s1`);
   - merge with `delete_branch`: `200`, the merge published, `branch_deleted: false`,
     `branch_delete_error_details` `internal` with `effects: none` and the same failed PUT of a
     `main` `__manifest/_transactions` file (`partition-l4-s1`, `partition-l10-s2b`;
     `takeover-s1`'s instance predates recording the delete disposition).

   Mechanism, from `recovery.md` ("Graph branch controls"): delete publishes a tombstone on the
   branch's own chain, which asserts no writer epoch, and then the retired row on `main`, which
   asserts `main`'s epoch. When the second publication is refused (`writer_fenced`) or fails
   (the process fenced itself), the tombstone stays. The resulting state is the documented
   retirement-pending state, and it recovers as documented. But the answer claims nothing was
   done. That contradicts `E4` ("A failure says what it left behind: nothing, part, or unknown")
   and the disposition table in `docs/user/operations/troubleshooting.md` ("`none`, or `partial`
   when an earlier step of the write published"). Exit code 1 and `effects: none` tell a caller
   the branch is untouched, yet every later write to it is refused `branch_deleted`. The epoch
   is checked again before the tombstone (a delete beside a claimed `main` from a process that
   never held it answers `writer_fenced` and leaves the branch ready, checked on a local root).
   What is missing is a `partial` disposition for the case where the tombstone landed. `G2`
   admits that a displaced writer "can still delete a branch". It does not admit the answer.
   `D12` (every failure typed?) is about typing, not a disposition that is wrong. The
   self-fencing instances (`partition-*`) involve one server only, so they are inside the
   supported topology.

   Reproducers, deterministic or close:
   - `scripts/repro-delete-displaced.sh 12 5`: a drifted A (×0.08) with 400 ms S3 latency
     deletes a fresh branch while B starts and takes over. 12 of 12 iterations: `writer_fenced`,
     `effects: none`, branch retiring.
   - `scripts/repro-delete-fenced.sh 25 9 merge` with `PAUSE_MAX=9000`: a merge-and-delete
     whose owner is paused past its lease 7–9 s in, with 150 ms S3 latency. 5 of 25:
     `fast_forward`, `branch_deleted: false`, delete error `internal` / `effects: none`, branch
     retiring. Example receipt (`runs/repro-delete-merge/ans-3.json`): the failed PUT is
     `__manifest/_transactions/8-….txn`, "storage mutation was fenced while this request was in
     flight; it may still land".
   - The same script on a plain delete (`PAUSE_MAX=3000`, 25 iterations) never hit the
     window: it answered `internal`/`none` with the branch ready, or
     `outcome_unknown`/`unknown` with it retiring, both truthful.

   Duplicate check (`gh issue list -R ModernRelay/omnigraph --state all`, searches
   "retirement_pending", "writer_fenced delete branch", "branch delete tombstone effects none",
   "delete effects partial", "merge delete_branch branch_deleted false",
   "branch_delete_error_details", "delete leaves tombstone"): nothing matching. #1723 (closed)
   is the merge-and-delete precondition; #647 is a feature request for recovering deleted work.

2. **Oracle correction: a merge-and-delete whose delete step failed can leave part of the
   delete.** The first checker treated `branch_deleted: false` as "the branch is untouched". The
   docs (`merge.md`) and `D12` say only that the merge stays and the delete error is reported,
   so a delete error whose `effects` is not `none` leaves the delete in doubt. The owner now
   resolves by listing, and the checker treats the delete as pending. That cleared
   `takeover-s1`. The remaining instances say `effects: none` and are item 1.

3. **Documented: a stale read through a displaced owner (`drift-s2`, `recency-and-durability`).**
   Read op 11292 of `main` through A at 22:22:24.2 missed 10 keys that B had acknowledged (a
   merge `w3 → main` and an insert to `main`) after B took over the drifted A at 22:22:20.7. A
   kept serving until it exited at 22:22:27.7. This is the documented exception of `read:2` ("a
   process that claimed a branch reads it without checking the head, so once another process
   replaces it its reads are stale") and `G2`. The drift exceeds the lease's stated margin on
   purpose. Not a finding. Phase 2 never observed one; this phase did, once.

4. **Oracle correction: conflict rounds scored a refused connect as a refusal of the identical
   change** (`conflicts-kill`, 7 reported). In every one, `merge c2` ended `info` when the server
   was killed, and `merge c3` then failed to connect. Only a `409` naming `merge conflicts` now
   counts. Rescored, there are 0 violations (`runs/conflicts-kill/rescored.txt`).

5. **Snapshot reads after cleanup answer `500 internal` (with action `refresh`).** Seen in the
   backfill of both kill runs: "historical published dataset version … was reclaimed" and, for a
   deleted branch's commit, "storage: Ref not found error: branch w2.<ulid> does not exist".
   Reproduced on a local root (`~/.cache/jepsen3/c1/repro-c1.sh`: five commits, `cleanup --keep
   1`, a snapshot read of an older commit). The refusal itself is contract behaviour
   (`read.refuses`: commit reclaimed; `G5`), and no data a retained commit needs went missing.
   The untyped `internal` code is the open matter: covered by #645 ("Define a typed
   expired-history response for snapshot/commit/change-feed APIs") and `D12`. Not re-reported.
   In runs without cleanup, `reachable-commit-readable` held: every commit final `main` reaches
   was readable. Commits of a deleted and recreated incarnation answer `400 bad_request` ("no
   persisted native-branch incarnation witness: branch 'w2' was deleted and recreated"),
   allowed by `D1`.

6. **Documented: transient `branch_not_ready`** (`slowowner-s1`, 2 inserts) for writes sent
   while a create was in flight. Create publishes the catalog row and then clones the tree
   (`recovery.md`). Answered `effects: none`, and the branch was ready at the create's answer.
   No listing ever showed a not-ready branch that persisted. The faults never stopped a create
   between its row and its tree, so the not-ready recovery path ran only in the harness's code,
   not on the server.

7. **Not merge conflicts: `409 conflict` "write authority … changed during preparation —
   reprepare"** on merges (`graph_head:<target>`, `branch_identifier:w1`,
   `branch_merge_source_incarnation:w2`). These are contention refusals with `effects: none`
   (`E5`), including a merge refused because its source was deleted and recreated while it ran.

8. **Documented failures under faults, answered truthfully.** `500 internal effects=none` on
   writes whose failed object is pre-publication (data files, `_transactions/*.txn`), as in
   phase 2. `503 graph_unavailable` while a restarted server loads. `writer_fenced` from a
   displaced owner. `service_unavailable` while admission is closed. `already_up_to_date` merges
   named no commit (`merge-receipts` ok). Fast-forwards back from `main` after an earlier
   fast-forward published commits, as #1746 says (known, not re-reported).
9. **Liveness:** every final phase recovered all branches, with retiring branches deleted again.
   Every live branch was readable, and every final merge into `main` succeeded. Under drift
   ×0.15, B took over in 2 of 11 cycles (phase 2's liveness note: a successor that sees a
   newer beat refuses `state_lock_held`).

The core promises held in all 11 runs, 182,849 recorded operations in all: one set per commit, no failed
or unsent key ever visible, every insert batch and every merge all-or-nothing (`commit-graph`
over 215–1,015 checked edges per run), no element of a deleted incarnation ever appearing in a
later one except through `main`, no acknowledged insert or merge lost (cleanup between
lifetimes included), and no merge-and-delete deleting a source that had moved.

## Not tested

- `cleanup` beside a serving writer: refused by design (`maintain:2`, checked once). It ran
  only between server lifetimes, so `G5` (cleanup racing a read) was not exercised.
- `optimize` was exercised lightly (7–16 succeeded per run; the rest refused, mostly by connect
  failures). Its gate hold on writers was not measured, and no `optimize` was interrupted
  mid-publication on purpose.
- A crash between a create's catalog row and its tree (a persistent not-ready branch). Never
  produced: the faults hit creates only before the row or after the tree.
- Starting a branch at a commit (`from_commit`), `as commit` merges, proposals and unattached
  snapshots, merge dry runs, `branch diff` and `merge-base`, change feeds.
- Merges with edges, `@unique`, cardinality or value constraints (`orphan_edge`,
  `unique_violation`, …). The schema had one node type per workload.
- `delete_vs_update` and `divergent_insert` conflicts. Only `divergent_update` and the identical
  change were exercised, without faults between servers.
- Two servers writing at once outside a takeover, and clients sending one request to two
  servers (`G2`).
- Faults between clients and servers. Clients connect directly, as in phase 2.
- Release builds, Azure, GCS, power loss of RustFS's disk.
- Large merges (the 32 MiB validation limit) and merge cost.
