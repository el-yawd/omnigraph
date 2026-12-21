# Elle campaign: notes and triage log

Jepsen-style histories from real Omnigraph processes, checked by Elle (list-append) through
elle-cli. Phase 1 of the Jepsen plan: no docker and no network; faults are SIGKILL (with restart)
and SIGSTOP/SIGCONT of worker processes on one local-filesystem root.

- Target: upstream `main` through the clean clone `/home/yawd/Projects/omnigraph-specular-src`
  (path deps), not this checkout.
- Checker: `~/tools/elle-cli` (ligurio/elle-cli 0.1.11, Elle 0.2.8, Jepsen 0.3.11), run from source
  with the Clojure CLI (`deps.edn` added there; mise's `lein` is a snapshot with no published jar,
  and `slf4j-api` is pinned to 1.7.36 for logback 1.2).
- Build: `CARGO_TARGET_DIR=/home/yawd/Projects/omnigraph/target cargo build`; run with
  `RUST_MIN_STACK=268435456`. Runs go to `~/.cache/elle-runs/<name>/`: `events.ndjson`,
  `history.json`, `elle.json`, `elle/` (cycle plots), `workers.log` (worker errors), `graph/`.

```bash
target/debug/omnigraph-elle-harness run --procs 3 --clients 3 --ops 150 --keys 6 \
  --secs 900 --seed 2 --nemesis kill,pause --out ~/.cache/elle-runs/multi-s2
```

## Mapping

- Registers `node Reg { k: I32 @key  v: [I64]? }`, preloaded with `v: []` for keys `0..keys`.
- A transaction is 1–4 micro-ops, `r k` or `append k x` with `x` unique per run. It runs as one
  read, `Session::query_with_head` (one snapshot at commit C, contract `E1`), and when it appends,
  one mutation of `upsert`s of the new full lists, applied only if the head is still C
  (`mutate_as_with_expected_head`, `write:3`). Reads inside the transaction see its own earlier
  appends.
- Outcomes: success is `ok`. `OmniError::PreconditionFailed` is `fail`: nothing was written, per
  the method's docs and `E4`. Every other error is `info` (unknown, possibly applied), and so is
  every transaction a kill cut short; that is conservative and cannot create a false anomaly.
- Real time: each event is one `write` of one line on an `O_APPEND` file, the invoke before the
  read and the completion after the answer, so file order is real-time order across processes.
  A killed process's pending invoke completes as `info`. A restarted process gets fresh process
  ids, as in Jepsen.
- A final read of every key after all workers stop.
- Expected model: `strict-serializable` on one branch (contract `E1`, `read:2`, Position, Models).
  With several writing processes, contract `G2` lists the deviations that apply; an anomaly
  there must be checked against it before it counts.

## Checker validation

- A fault-free run (1 process, 3 clients, 30 transactions each): `valid? true`; 48 of 91
  transactions failed their named head, none applied.
- Planted bug (`ELLE_PLANT_NO_CAS=1` drops the named head): `valid? false`, anomalies `G0`,
  `G-single-item`, `incompatible-order`. The checker catches lost updates in this mapping.

## Runs

All with `--keys 6`, nemesis `kill,pause` (a fault every 0.5–2 s), checked as
`strict-serializable`. `info` counts include transactions a kill cut short.

| Run | Topology | Transactions | ok | fail | info | Kills / pauses | Elle |
|---|---|---|---|---|---|---|---|
| `multi-3x3-s1-a` | 3 processes × 3 clients | 12,846 | 4,391 | 7,814 | 641 | ~210 / ~210 | valid |
| `multi-3x3-s1-b` | 3 × 3 | 7,597 | 2,596 | 4,380 | 621 | ~200 / ~200 | valid |
| `single-1x6-s3` | 1 process × 6 clients (supported) | 6,499 | 2,091 | 3,202 | 1,206 | 208 / 217 | valid |
| `multi-3x3-s4` | 3 × 3 | 13,471 | 4,672 | 8,189 | 610 | 207 / 215 | valid |

(The first two were meant as a 1×6 and a seed-2 run; a zsh loop did not split its arguments and
both ran with the defaults, 3×3 seed 1.) `workers.log` is empty in every run: apart from kills,
every failed transaction was a clean `PreconditionFailed`. The high fail rate is expected: a
named head is refused by any commit in between (`D4`).

Not covered here, for phase 2: a real object store with partitions and latency, clock skew,
server processes with the writer claim and admission (`G2`'s fenced paths; these workers are
embedded and claim nothing), branches and merges, and schema or maintenance operations running
concurrently.
