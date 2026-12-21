# Query campaign, round 2: layouts and self-oracles

Target: upstream `main` (`5b7ab1c2` at the start) through the clean clone
`/home/yawd/Projects/omnigraph-specular-src` (fetched from GitHub; this repo's checkout is
untouched). Engine v1 is gone there (`bc18ba85`), so the oracles are LadybugDB and the engine
itself. Crate: standalone, `CARGO_TARGET_DIR=/home/yawd/Projects/omnigraph/target`; graphs go to
`/home/yawd/.cache/qlayout` (disk, not the RAM-backed `/tmp`). The generator, its renderers and
the lbug translation are copied from `../query` into `tests/common/mod.rs` (v1 removed, a
full-text predicate added).

## Lessons from Ephyra's case studies (what transfers)

Read: postgresql, sqlite, datafusion (generator/harness READMEs, bug lists); duckdb and turso
are harness-only exports.

- **Model plus layout** (postgresql `Setup`, sqlite `Files`): a case is a logical model and a
  physical layout that "shapes pages without changing rows" (batches, ghost rows loaded and
  deleted, indexes before or after the rows, `SET c = c` touches, vacuum/cluster after
  loading). Every layout must answer alike. Omnigraph's analogue: fragments from many loads,
  deletion files, lagging/missing/current indexes, optimize and cleanup, branch heads, shallow
  clones (invariant 7, `E7`).
- **Config-toggle differential** (datafusion `toggle`, sqlite `plans`, postgresql 12 planner
  settings): the same query under knobs documented as plan-shape or performance only. Omnigraph
  exposes `traversal` (auto/indexed/csr) and history placement (`history_release_bytes`, "query
  results never change"); `merge_lineage = verify` compares both merge paths.
- **SQLancer oracles**: TLP (a query against the union of its `p`, `not p`, `p is null`
  partitions), NoREC (optimized filter against an unoptimizable count), order (ORDER BY/LIMIT
  against the multiset), set operations, CTE inlining, windows. Transferable: TLP, count against
  enumeration, order/limit prefix, distinct against grouping. Omnigraph has no set operations,
  CTEs or windows.
- **Integrity after each case** (postgresql `verify_heapam`/`bt_index_check`, sqlite
  `integrity_check`): here incremental fingerprint = full scan, every listed commit reads,
  equal graph digests across layouts, `index status` matching the build history.
- **Crashes and debug assertions are findings** (datafusion `crash__panic`, postgresql
  `--enable-cassert`): debug build with `debug-assertions`/`overflow-checks`.
- **Resource findings** (postgresql exponential nested `BETWEEN` that `statement_timeout`
  cannot stop; hash table pre-sized past `hash_mem`): deep nesting, wide `in` lists, long hop
  chains under a timeout.
- **Feature combinations find the bugs**: almost every bug in the three lists combines two
  features (ROLLUP over LATERAL, ORDER BY + LIMIT over a window, TopK with `-0.0`). Omnigraph
  executes through DataFusion; several DataFusion bugs (TopK dynamic filter dropping `-0.0`,
  `LIMIT 0` TopK panic) are about order + limit, which this generator exercises.
- **Latest trunk**: several bugs are master-only regressions; they test trunk, not releases.

Not transferable here: byte-level file writers (Lance owns the format), coverage-guided
scoring (no instrumented build in this round), unattended supervisor runs.

## Properties (`tests/layout.rs`)

1. `layouts_agree`: one logical graph (`Graph` → `Data`), the baseline (one load) plus up to
   three layouts. Each query: baseline (traversal auto) equals lbug; every layout under every
   traversal equals the baseline. Per layout: graph digest equals the baseline's, reuse
   fingerprint equals full, every listed commit reads, index states recorded.
2. `self_oracles_hold`: on the baseline, TLP with a compound predicate and its 2-valued
   null-ness rewrite, `count($p)` against enumeration, top-k prefix of the full sort, distinct
   against grouping keys.

Edges before nodes is not a legal layout (`write:6` refuses an edge without endpoints).

## Triage log

1. **Oracle: unkeyed edge digests.** Smoke run: every layout's `Knows` and `WorksAt` type
   digests differ from the baseline's with equal row counts; node digests match. Both edge types
   are unkeyed: "An entity with no `@key` gets a new id unless its writer gives one"
   (contract, Definitions), and `read:6` digests include logical ids. Node types must match; edge
   types are recorded only.
2. **Not a finding: `search` with a `missing` index answers.** `read:4` says a full-text search
   is refused "when the property is not yet searchable `D25`"; `Omnigraph::index_status` docs:
   "Answers are correct in every state ... `incompatible` in whether a full-text search is
   served at all". A `missing` index is served by scan; the rows equal lbug's `p.team = 'tN'`.
3. **Harness: count parsing.** All three `self_oracles_hold` seeds failed with
   "count($p) = 0 but the same match enumerates 8 rows" on `match { $p: Person }`: `canon_map`
   renders numbers as strings (`"n8.000000000"`), which the count check read as absent. Fixed.
4. **Not a production finding: deep expressions overflow a debug build's stack inside Q006's
   bound.** The resource probe aborted (`thread '<unknown>' has overflowed its stack`) on a
   128-term flat `or` chain run on a 2 MiB thread. `depth.rs` refuses sources past 64 nesting
   levels or 256 total levels "before the grammar recurses" so an accepted source cannot exhaust
   the stack. `tests/stack.rs` (child process per attempt) measured, on upstream main:
   - debug, full query: aborts from n = 50 (2 MiB) and n = 100 (8 MiB); `typecheck_query` alone
     aborts at n = 51 (2 MiB) and n = 210 (8 MiB); parsing alone survives 256;
   - release, 2 MiB and 8 MiB: every shape survives up to where Q006 refuses it: `or`/`and`
     chains to 250, 60 brackets around a 190-term chain, `or` of bracketed `and` pairs, 60
     nested `exists`, nested `not {}` blocks.
   The server's handlers run on tokio's 2 MiB workers; production builds are within bounds. A
   debug build (tests, local development) aborts on accepted queries; the existing owner
   (`a_source_past_either_bound_is_refused_with_q006`) checks acceptance only, never runs an
   accepted source on a bounded stack. Not filed: debug-only.
5. **Not a finding: single-hop chains run long.** Release, dense 15-person graph: a chain of `n`
   single `knows` hops returning `count($p)` took 0.3 s (4), 65 s (6), more than 90 s (8), with
   no refusal: the path count is about 15·12ⁿ. `traversal_work_limit` is "shared traversal
   row-work cap for statements containing alternatives or wildcard" (user settings docs), not
   plain hops, and the contract lists "A latency bound" under Not promised. Memory stayed under
   `query_memory_bytes` (streaming count). Nested `exists` (4+ levels) is refused by
   `query_memory_bytes` after 16 s: a proper refusal. Hop ranges up to `{1,64}`: 5 ms (pairs
   deduplicated, `read:1`). `in` lists: 1,000,000 literals in 10.8 s, linear.

## Runs (upstream main `5b7ab1c2`, debug build unless noted)

- `layouts_agree`, seeds 1–3, 300 cases or 1 h each: all pass. 1,623 layout builds (Branch 253,
  Chunked 278, Churn 271, Clone 277, IndexedFirst 272, Rewritten 272); 23,641 cross-layout row
  comparisons (each layout × auto/csr/indexed); 3,176 queries answered and compared with lbug
  (1,173 empty; bound edges 599, edge filters 455, subqueries 3,298 across kinds, full-text
  2,356); 14,069 historical commit reads (566 reclaimed, typed). Index states reached across
  layouts: current 7,084, lagging 3,788, missing 8,604; lagging reached on every node index and
  on `Knows` `@id/@src/@dst`. 542 layouts flagged "lagging intended" reached none (Branch and
  Clone load edges onto edge tables whose indexes were never built: `missing`, not `lagging`).
  Node-type digests always equal; edge digests differ by design (item 1).
- `self_oracles_hold`, seeds 1–3, 30 min each: all pass. TLP 231, count against enumeration
  231, order/limit prefix 2,947, distinct against grouping 88.
- Resource probe (release) and stack probe (debug and release): items 4 and 5.

No confirmed bug. Not run for lack of an engine switch: planner/optimizer rule toggles (only
`traversal` exists; `rrf_plan` applies to `nearest`, not generated here); plan replay is a test
API of the engine's own suite.
