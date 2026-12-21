# Jepsen phase 2: served cluster on S3, notes and triage log

Elle list-append histories recorded by HTTP clients of real `omnigraph-server` processes whose
cluster root is on S3 (RustFS), with faults injected by `scripts/run.sh`. Phase 1 (embedded
engine, local root) is in `../elle/NOTES.md`.

- Target: upstream `main` at `5b7ab1c2` through the clean clone
  `/home/yawd/Projects/omnigraph-specular-src`; `omnigraph-server` and `omnigraph` built with
  `CARGO_TARGET_DIR=/home/yawd/Projects/omnigraph/target cargo build --locked -p omnigraph-server -p omnigraph-cli`.
  This crate is standalone (its own `[workspace]`), HTTP only, built with a plain `cargo build`.
- Checker: elle-cli from source (`~/tools/elle-cli`), driven by `omnigraph-jepsen2 check`.
- Data: `~/.cache/jepsen2/` (`rustfs-data/` bind-mounted into RustFS, `runs/<name>/`).

## Setup

- `jep2-rustfs`: `rustfs/rustfs:1.0.7` (the image CI's `rustfs_integration` job uses), on
  `127.0.0.1:19100`, credentials `jepsen` / `jepsen-secret`, bucket `jepsen`.
- `jep2-toxi`: `ghcr.io/shopify/toxiproxy:2.9.0`, host network, API on `127.0.0.1:18474`.
  Proxy `s3a` (`:19201`) and `s3b` (`:19202`) both forward to RustFS. Server A reaches S3 only
  through `s3a`, server B only through `s3b`, so a toxic on one proxy faults one server.
  Clients talk to the servers directly (A `:18081`, B `:18082`), not through a proxy.
- Cluster (`cluster/`): one graph `g`, schema `node Reg { k: I32 @key  v: [I64]? }`, and a
  graph policy that permits `read`, `change` and `export` to actor `act-jep`.
- `run.sh` creates a fresh root `s3://jepsen/<name>` per run with a direct
  `omnigraph cluster apply --target s3://jepsen/<name> --config cluster --as act-jep` (straight to
  RustFS). The direct apply bootstraps ledger v5 and releases its admission. It then starts
  `omnigraph-server --cluster <root>` with `OMNIGRAPH_SERVER_BEARER_TOKENS_JSON='{"act-jep":"jep-token"}'`
  and `OMNIGRAPH_CLUSTER_LEASE_SECONDS=$LEASE` (default 4; the minimum is 2, production default 30).
- Lease (`omnigraph-cluster/src/lease.rs`, `docs/user/operations/storage-failures.md`): the owner
  writes a heartbeat object every third of a lease and fences itself (stops every storage write,
  exits 2) two thirds of a lease after its last acknowledged beat, or when it finds a successor's
  claim. A second server that finds the lock held refuses with `state_lock_held` while beats
  continue, and takes it over after a lease and a half of silence (claim, then an if-match
  replacement of `lock.json`). Serving admission then claims the writer epoch on `main`
  (`docs/dev/writes.md`, "Writer epoch"), so a publication by the old owner over the new head is
  refused `writer_fenced`.

Reproduce a run:

```bash
cd ephyra-harness/jepsen2 && cargo build
docker start jep2-rustfs jep2-toxi        # run.sh also does this and recreates the proxies
scripts/run.sh NAME NEMESIS SECS SEED [CLIENTS]
#   NEMESIS: none | takeover | slowowner | drift | partition | kill
#   env: LEASE (s), KEYS, TIMEOUT_MS, MODEL2 (a second Elle model), DRIFT, JEP_PLANT_NO_HEADER=1
scripts/campaign.sh; scripts/campaign2.sh; scripts/campaign3.sh   # the runs below, in order
python3 scripts/tally.py ~/.cache/jepsen2/runs/NAME                # outcomes by server and error class
```

Each run leaves in `~/.cache/jepsen2/runs/NAME/`: `events.ndjson` (the raw history),
`history.json` (indexed, as Elle read it), `side.ndjson`, `nemesis.log`, `server-{a,b}.log`,
`apply.json`, `summary.txt`, `elle-<model>.json` and `elle-<model>/`.

Nemeses (`scripts/run.sh`):

- `takeover`: every 2–6 s, SIGSTOP the owner, start the other server (it takes over after a lease
  and a half of silent beats), wait 2–7 s with clients on both, SIGCONT the old owner. Clients
  stay bound to their server, so the paused owner receives requests that were in flight at the
  pause and new ones after it resumes.
- `slowowner`: instead of a pause, a 20 s latency toxic on the owner's S3 upstream: requests the
  owner already sent (data files, transaction files, a `__manifest` version) sit in toxiproxy
  while the other server takes over; clearing the toxic delivers them after the successor's
  claim and writes. This is the "requests a dead owner sent before it fenced" case of
  `lease.rs`.
- `drift`: server A runs under libfaketime (built from source, `~/.cache/jepsen2/src/libfaketime`,
  `FAKETIME="+0 x$DRIFT"`), so its monotonic clock and timers run at `DRIFT` of real rate. Its
  beats then come further apart than B's silence threshold, and B takes over **while A is still
  serving with its storage open** — a genuine dual-owner window that a SIGSTOP cannot make,
  since a resumed process fences at once. This exceeds the lease's stated drift margin on
  purpose: the lease coordinates liveness, and the writer epoch and the manifest CAS must keep
  safety. Each cycle then stops B with SIGTERM (clean release) and restarts a drifted A.
- `partition` (clients on A only): every 1–4 s one of, for 1–6 s, on A's S3 proxy: full
  partition (proxy disabled), latency 200–2700 ms ± jitter, `timeout` (50% of connections stall
  3 s then close), `reset_peer` (40%), `limit_data` (30% of answers cut at 200 bytes). A server
  that fenced is restarted (it takes the lock over after a lease and a half). Lease 4 s (every
  fault fences) and lease 10 s (most faults are ridden out, so in-flight requests see the fault).
- `kill`: every 3–12 s SIGKILL A and restart it (takeover of its own dead lock).

## Mapping

- A transaction is 1–4 micro-ops, `r k` or `append k x` over `KEYS` registers (default 6), with
  `x` unique per run. It runs as one `POST /graphs/g/query` (inline `regs`, one snapshot; the
  answer's `graph_commit_id` names its commit, `E1`) and, when it appends, one
  `POST /graphs/g/mutate/if-graph-commit` with `Omnigraph-If-Graph-Commit: <graph_commit_id>`
  upserting the new full lists (`write:3`). Reads inside a transaction see its own appends.
- Every request sends `Omnigraph-Http-Api: 0.15`. A response without that header is `unknown`
  (`docs/user/operations/server.md`, "HTTP contract": a missing response header leaves effects
  unknown).
- Outcomes:
  - `200` with the header: `ok`.
  - `412 precondition_failed`, or any error whose `disposition.effects` is `none`
    (`docs/user/operations/troubleshooting.md`, "Failed data-write commands": the server proved
    nothing was published): `fail`.
  - A TCP connect failure to the server: `fail` (no byte of the request was sent; clients connect
    to the servers directly).
  - A failed read: `fail` (no write was sent), marked `noop`; the client backs off 250 ms and
    `check` drops the pair, since it wrote and observed nothing.
  - Everything else (timeouts, resets, `effects: unknown` or `partial`, `outcome_unknown`, an
    unparsable body): `info`. The client then continues under a fresh process id.
- Real time: each event is one `write` of one line on an `O_APPEND` file under a lock, the invoke
  before the first request and the completion after the last answer. `side.ndjson` records per
  transaction the server URL, times, read head, commit and error text for triage.
- After the clients stop, faults are cleared and a final read of every key goes through a live
  server.
- Expected model: `strict-serializable` on one branch (`E1`, `read:2`). Known exception: after a
  takeover, the replaced owner serves reads from its installed snapshot until its next publish
  (`read:2` exception, `docs/dev/writes.md`), so stale reads through the paused owner are
  documented. Runs that send clients to both servers are also checked as `serializable`
  (`MODEL2`).

## Checker validation

- Self-test of the pipeline (`~/.cache/jepsen2/selftest`): a two-transaction history with a read
  that misses a completed append is reported `G-single-item-realtime`.
- `smoke` (no faults, 30 s, 4 clients): valid; 1,051 transactions, 445 ok, 606 fail, all 606
  clean `412 precondition_failed effects=none`.
- `plant` (`JEP_PLANT_NO_HEADER=1`: the write goes to the unconditional `/mutate` with no
  header): `valid? false`, `G0`, `G0-realtime`, `incompatible-order`. The mapping catches lost
  updates.

## Runs

Upstream `5b7ab1c2`, debug build, `KEYS=6`, every run checked as `strict-serializable` and
`serializable`. "Transactions" excludes read-failed transactions (dropped by the checker,
counted in the last column); "fenced" counts `409 writer_fenced` answers.

| Run | Nemesis | Lease | Clients | Secs | Transactions | ok | fail | info | Faults | Read-failed dropped | Elle (both models) |
|---|---|---|---|---|---|---|---|---|---|---|---|
| `takeover-s1` | takeover | 4 | 4 | 600 | 4,676 | 2,853 | 1,821 | 2 | 29 pauses, 15 takeovers, 3 fenced | 1,887,910 (before the backoff) | valid |
| `takeover-s2` | takeover | 4 | 4 | 600 | 5,446 | 3,338 | 2,108 | 0 | 28 pauses, 14 takeovers, 5 fenced | 3,678 | valid |
| `slow-trial` | slowowner | 4 | 4 | 120 | 1,199 | 743 | 456 | 0 | 6 stalls | 845 | valid (strict only) |
| `slowowner-s1` | slowowner | 4 | 4 | 900 | 7,747 | 4,737 | 3,010 | 0 | 43 stalls, 22 takeovers, 4 fenced | 6,688 | valid |
| `slowowner-s2` | slowowner | 4 | 6 | 900 | 11,327 | 5,489 | 5,838 | 0 | 43 stalls, 22 takeovers, 4 fenced | 9,780 | valid |
| `partition-l4-s1` | partition | 4 | 4 | 900 | 8,604 | 3,649 | 4,955 | 0 | 88 toxics (18 partitions, 17 latency, 19 timeout, 18 reset, 16 limit), 40 self-fences | 6,064 | valid |
| `partition-l10-s2` | partition | 10 | 4 | 900 | 8,177 | 3,480 | 4,696 | 1 | 85 toxics, 20 self-fences | 5,445 | valid |
| `partition-l10-s3` | partition | 10 | 6 | 900 | 13,198 | 4,855 | 8,343 | 0 | 100 toxics, 16 self-fences | 6,971 | valid |
| `kill-s1` | kill | 4 | 4 | 600 | 8,060 | 3,409 | 4,503 | 148 | 42 SIGKILLs | 4,324 | valid |
| `kill-s2` | kill | 4 | 6 | 600 | 10,776 | 3,852 | 6,719 | 205 | 43 SIGKILLs | 6,588 | valid |
| `drift-s1` | drift ×0.15 | 4 | 4 | 600 | 7,066 | 4,363 | 2,703 | 0 | 2 live takeovers, 2 fenced | 4,761 | valid |
| `drift-s2` | drift ×0.15 | 4 | 6 | 600 | 10,316 | 5,031 | 5,285 | 0 | 2 live takeovers | 7,162 | valid |
| `drift-s3` | drift ×0.08 | 4 | 4 | 600 | 4,614 | 2,847 | 1,766 | 1 | 18 live takeovers, 22 fenced | 6,596 | valid |

About 2 h 27 min (8,820 s) of fault time in all, over 101,206 checked transactions. The high fail rate is
expected: a named head is refused by any commit in between (`D4`).

## Triage log

No anomaly was found. What was examined, and the corrections made to our own harness:

1. **Oracle: relative paths to elle-cli.** `check` ran elle-cli in its own directory with the
   relative `--out`, so Elle read no file and the verdict was empty. Paths are now canonical.
2. **Oracle: a refused connection is `fail`, not `info`.** Clients connect to the servers
   directly, so a TCP connect failure sent no byte; mapping it `info` was sound but needlessly
   weak.
3. **Oracle: clients spinning on a down server.** In `takeover-s1` a client bound to a stopped
   server retried at once, logging ~1.9M read-failed `fail` events, and Elle gave up (empty
   verdict). Clients now back off 250 ms after a failed read, and `check` drops transactions whose
   read failed (they wrote nothing and observed nothing; fails of refused writes are kept, so
   aborted reads are still detected). `scripts/mark_noop.py` marked the `takeover-s1` history
   after the fact (each process's completions pair with its `side.ndjson` entries in order); the
   marked history is valid under both models.
4. **Harness: drift cycle.** The first `drift` cycle logic started a second drifted A while the
   first was still alive when B had not taken over; fixed before `drift-s2` (stop B, keep A). The
   `drift-s1` history is still a valid history of the processes that ran.
5. **`500 internal effects=none` on in-flight writes during a fence or an S3 fault** (all runs, a
   few dozen). Every one names a pre-publication object: a table data file, a table or
   `__manifest` `_transactions/*.txn` (written before the version manifest), a `__manifest` data
   file, or a detached table commit ("Commit result for version 10720904119437279750 is unknown"
   — a detached version, unreachable until a manifest names it, invariant 5). `effects=none`
   matches `docs/user/operations/troubleshooting.md` ("a failure the engine proved published
   nothing, such as a storage failure before publication"). Elle saw none of them applied.
6. **`500 outcome_unknown effects=unknown`** (`partition-l10-s2`): "manifest publish outcome is
   in doubt: graph commit … may be durable but it could not be confirmed". Mapped `info`; the
   append (key 0, value 899) is not in the final read, which is allowed. The ambiguous case is
   surfaced, never a false `ok` (`E4`).
7. **Paused owner on resume** (`takeover`): A fences at once (`fence=Lapsed`), answers its
   in-flight requests with errors whose disposition is `none` (or a few transport `info`),
   drains and exits 2. No stale read and no write over B's head.
8. **Stalled S3 requests delivered after the takeover** (`slowowner`): no anomaly; the late
   `__manifest` puts lose to the successor's claim version.
9. **Displaced owner still serving** (`drift`): A's writes after B's claim are refused
   `409 writer_fenced effects=none` ("its claim records admission generation N"); A then
   contains itself (`owned completion uncertain`, exit 2), about 1 s after B is ready. No stale
   read was observed through A either, although `read:2`'s exception and `docs/dev/writes.md`
   would allow one until A's next publish.
10. **Liveness note, not a bug.** Under drift ×0.15 B took over in only 4 of ~23 cycles: a
    successor's single watch returns `Alive` when it sees any newer beat inside its window, and
    the server then refuses with `state_lock_held` and exits (`state_lock.rs`, `lease.rs`
    `watch_and_claim`). It is documented ("refuses with `state_lock_held` while they continue")
    and the drift is beyond the design margin.

Known gaps and decisions these runs touch, none of which produced an observation: `G1` (local
filesystem only; S3 is full), `G2` (one writing server per cluster is the supported topology;
every takeover here is the documented fenced path), `G5` (no `cleanup` run), `G13`, `D7`/`D8`
(no schema, branch or maintenance traffic), `D12` (no streams or merges).

## Not tested

- Branches, merges, schema apply, `optimize`, `cleanup` and change-feed reads beside the faults
  (only `main` and conditional upserts).
- Two servers writing at once *without* a takeover (outside the supported topology, `G2`).
- Faults between clients and servers (clients connect directly, so client-side timeouts never
  fired; the 45 s client timeout was never reached).
- Wall-clock skew alone: the lease and every ordering promise use monotonic clocks
  (`lease.rs`, contract Boundary, Time), and libfaketime moves both clocks together. The drift
  runs slow both; S3 request signing tolerated the lag because each drifted process lives under
  a minute.
- Release builds, Azure, and power-loss durability of RustFS's own disk.
