# Query harness: v2 against the frozen v1, and metamorphic checks

Tested at `b0f5a758`. Crate: `ephyra-harness/query/` (own `[workspace]`), built with
`CARGO_TARGET_DIR=/home/yawd/Projects/omnigraph/target`.

## How v1 is driven

As GQT's `--- expect same as v1` does (`crates/omnigraph-gqt/src/lib.rs`, `reference_query`):
`session.clone().with_read_executor(Arc::new(omnigraph_reference_engine::ReferenceEngine))`,
which needs `omnigraph-engine` feature `test-util`.

v1's gate (`crates/omnigraph-reference-engine/src/gate.rs`) refuses compound predicates (`and`, `or`,
`not`, `is null`), comparisons in `return`/`order`, filters other than one comparison, order keys other
than a property or alias, edge alternatives, and edge `@type`. GQT also refuses `return distinct` and
`agg(distinct …)` for the comparison. A v1 refusal containing "not supported by the frozen reference
engine" is counted and skipped, never a failure.

## Properties

1. `v2_matches_v1` (`tests/differential.rs`). A random graph over a shared key alphabet
   (`Person`, `Company`, `Knows` with self-loops and cycles, `WorksAt`; nullable `age`, `team`,
   `size`), then 1–6 random queries: up to two single comparisons on `$p`, an optional hop
   (`knows`, incoming `knows`, `<knows>`, ranges `{1..2,1..4}`, `worksAt`), an optional destination
   filter, an optional `not { … }` block, a return of properties or a grouped aggregate
   (count, sum, avg, min, max), an optional `order` over every returned column plus `limit`.
   Checks, for each query:
   - forced `Traversal::Csr` and `Traversal::Indexed` give auto's rows (bag, or ordered when ordered);
   - v1 gives the same rows (`read:1`, `read:10`);
   - rows are unchanged after `ensure_indices` (`E7`).
   Ordered comparison only with `order` over every returned column, so ties are identical rows
   (`D10`); `limit` never appears without `order` (`G14`).
2. `compound_filters_match_three_valued_logic`. Filters v1 refuses, two levels of `and`/`or`/`not`
   over comparisons, `is null`, `is not null` and `in [...]`, against a Kleene-logic model:
   a row is kept only when the filter is true (`read:10`).

## lbug translation (second oracle)

`lbug` 0.23.1 (LadybugDB, a Kùzu fork), in-memory database per case, Cypher built from the typed
query (`cy::query`), never from GQ text. `.cargo/config.toml` sets `LBUG_LOCALIZE_BUNDLED_SYMBOLS=1`
so lbug's bundled zstd/lz4 cannot collide with Lance's. Each point was checked with
`tests/lbug_probe.rs` (run with `--nocapture`) and Omnigraph's `docs/user/queries/traversal.md`:

- **Hop ranges.** Omnigraph: "Hop counts are shortest-path distances from the start node … A node
  is never re-reached through its own self-loop or through a cycle back to it. The start node is
  returned only through its own self-loop, which counts as one hop"; endpoint pairs have set
  semantics. lbug's `*1..3` is walk semantics (probe: 11 rows from one start, the start reached
  through cycles). Translation: per query, fill a `Reach` relation with the pairs `(a, b)`, `a ≠ b`,
  whose `* SHORTEST 1..hi` path length is in `lo..=hi` (probe: SHORTEST gives one row per pair),
  plus `(a, a)` when `lo = 1` and `a` has a self-loop; the hop becomes one `Reach` edge. So pairs
  are deduplicated per binding tuple, never by a DISTINCT over the projection.
- **Single hop:** one row per edge, as Cypher (contract `read:1`). Generated data keeps parallel
  `Knows` edges (unkeyed), so this is exercised.
- **Undirected single hop.** lbug matches an undirected self-loop twice (probe); Omnigraph once
  ("An undirected self-loop appears once"). Translation: a relation `Und` holding each `Knows`
  edge in both directions and each self-loop once.
- **`not { … }`** → `NOT EXISTS { MATCH … }` (probe agrees on a hand case).
- **Null order.** lbug has no `NULLS FIRST/LAST` (parser error) and sorts nulls last ascending,
  first descending: the opposite of `read:10`. Translation: each key is preceded by
  `CASE WHEN k IS NULL THEN 0 ELSE 1 END` (ascending) or `… THEN 1 ELSE 0 END` (descending).
- **Aggregates.** Probe: over no rows `count` is 0 and `sum`/`avg`/`min`/`max` are null; nulls are
  skipped (`count(p.age)` 3 of 4). `sum` of INT64 widens to INT128 (no overflow:
  `sum([i64::MAX, 1])` = 9223372036854775808). Comparison is type-tolerant: every number is compared
  as an f64 printed to 9 decimals, so an integer sum equals a float sum.
- **Strings:** byte order (probe: `B` < `a`), the same as Omnigraph's "byte for byte".
- **Three-valued logic, `IN`, `IS NULL`:** probe agrees with Kleene logic on hand cases
  (`NOT (age > 1)` drops the null-age row; `NOT (team IN ['t0'])` drops the null-team row).
- **Rows:** compared by column name; null fields are dropped on both sides (v2's JSON and lbug's).

Triage, per query (`check_three_way`): v2 = lbug passes, and v1 differing alone is logged
(`v1_alone`). v2 ≠ lbug: if v1 = lbug, it fails ("v2 alone differs"); if v1 = v2, it is logged
(`lbug_alone`, a quirk or translation error); if v1 refused, it is logged as `v2_vs_lbug_only`
for hand triage against the contract (`QH_STRICT_LBUG=1` makes it fail). For compound filters, the
three-valued model is the authority; lbug disagreeing with it is logged (`filter_lbug_alone`).

## Triage log

### Harness corrections (not Omnigraph findings)

- First runs: 70–77% of queries returned no rows (sparse graphs, stacked filters). Every graph now
  holds persons `a..e` and companies `a..c` with random properties; at most one comparison on `$p`;
  explicit single-hop variants, so single hops are as common as ranges.
- The `Pair`/`Und` relations were created before their endpoint nodes, so `MATCH … CREATE` made
  nothing and lbug returned empty rows (15 `lbug_alone` in one run). Fixed by ordering, and
  `Oracle::new` now checks every table's row count after the load, so a partial load fails.
- `distinct` on an aggregated return is refused by v2 by design (T56: "the group values are already
  one row"); `distinct` is generated only on property returns.

### Q1. Contract `read:1` says a single hop returns one row per edge; the engine (v1 and v2) and the docs say one row per endpoint pair (contract wording, low)

- Contract `read:1`: "a single hop returns one row for each edge". `docs/user/queries/traversal.md`:
  "An unbound traversal has set semantics for endpoint pairs. Binding the edge returns one result per
  matching edge". `docs/dev/execution.md:290`: unbound "per distinct endpoint pair and a bound one one
  row per edge row".
- Probe (`/tmp/claude-1000/s/902107036247/scratchpad/query/parallel.gqt`, run with the GQT runner):
  two parallel `a→b` edges and a self-loop `c→c`; `$p knows $f` returns 2 rows (`a,b` once, `c,c`),
  `--- expect same as v1` passes, so v1 agrees; `$p <knows> $f` returns 3 rows (`a,b`, `b,a`, `c,c`).
- Verdict: the engine follows the user and developer docs; the contract sentence omits "bound". Not an
  engine bug. The contract marks the statement `D25` (the language as it is). Fix belongs in
  `contract.md` (e.g. "a single hop with a bound edge returns one row for each edge"). No upstream
  duplicate (`gh search issues`: "one row for each edge", "parallel edges single hop",
  "endpoint pair set semantics").
- The lbug translation follows the docs (distinct pairs for unbound hops).
- All three first long seeds (11, 22, 33) failed `v2 differs from v1` on `return distinct` queries
  (v1 returned the duplicates). GQT refuses `return distinct` before calling v1
  (`omnigraph-gqt-core` `inspect_decl_with_policy`, "the reference engine does not support
  `return distinct`"); the reference engine itself does not gate it and ignores the keyword. Harness
  fixed to skip v1 for distinct queries, as GQT does; lbug compares them (and agreed with v2 on all
  three shrunk cases). Not an Omnigraph finding.

## Results

Binary `target/debug/deps/differential-4966b8bed8086421`; runner script
`/tmp/claude-1000/s/902107036247/scratchpad/query/runseeds.sh <seeds>`.

- `compound_filters_match_three_valued_logic`: seeds 11, 22, 33 × 400 cases, 5,473 filters, each
  checked against the Kleene model and lbug. All agree.
- `v2_matches_v1` (after the distinct fix): seeds 11, 22, 33 × 400 cases = 1,200 graphs,
  8,490 v2 query runs (each query before and after `ensure_indices`, each under auto, CSR and
  indexed traversal), 2,026 v1 comparisons, 4,245 lbug comparisons, 2,150 distinct queries compared
  with lbug only. About 64% of query runs return no rows. No mismatch of any kind (no `lbug_alone`,
  `v1_alone` or `v2_vs_lbug_only` entries).
- Q1 reproducer: `repro_q1_single_hop_rows_per_edge.gqt` (fails today: 1 row, not 2).

## Denser generator (round 2)

Measured first: `measure` (in `tests/differential.rs`) counts each v2 result's size (`size_0`,
`size_1`, `size_2_5`, `size_6p`), and for an empty result reruns the query with each restricting
clause removed in turn, crediting the first whose removal brings rows back (`empty_by_*`;
`empty_by_several` if none does; `empty_deliberate` for the deliberate misses).

Baseline, old generator (seed 11, 100 cases, 371 queries): 249 empty (67%), 81 with one row, 40 with 2–5,
1 with 6+. Empty by: several 66, `not` 45, `$p` filter 41, hop 36, `limit 0` 24, compound 23,
destination filter 14.

Changes, in the order measured (seed 11, 60 cases, 213 queries; empty share after each):

1. Graph from parameters: 8–15 persons and 8–15 companies (keys `k0..k14` shared by both types,
   `zz` never a key), density Sparse / Medium / Dense (`Knows` 8% / 25% / 80% of ordered pairs,
   self-loops included, a parallel copy 10% of the time; `WorksAt` 5% / 15% / 50%), null rate rare
   5% (7 in 10 cases) / some 25% / heavy 60% (1 in 10). A fixed PRNG (splitmix64) from a generated
   seed draws the rows, so Ephyra shrinks the parameters, not single rows. Constants as selectors
   resolved from the values present, with the op fitted so a comparison is never empty by
   construction (`> max` → `>=`, `< min` → `<=`, `!=` on one value → `=`); `in [...]` from present
   teams; `limit` 1–5; one query in eight a deliberate miss (`$p.name = "zz"`); four in five keep at
   most two restricting clauses. → 53%, `not` now the main cause (44 of 81).
2. Selective `not` blocks naming one node (`knows`/`known by`/`works at` that node), and a `not`
   that excludes every person switched to one. → 37%; most `$p`-filter empties were the
   deliberate misses, now labelled `empty_deliberate`.
3. `$p` constants drawn from the people the hop can start from. → 27% (little change).
4. Selectors weighted to the median. No change at first: Ephyra favours the low end of a range and
   the first enum variant at small sizes, and 0 was `min`, and `Sparse` was first. Reordered (0–2 →
   median, 3 → min, 4 → max; `Medium` first). Measured graph parameters were then balanced
   (density 24/15/21, 29 of 60 graphs with 40+ `Knows` edges). → 28%.
5. Smaller value domains (age 0–3, team t0–t2, size 0–5), so an `=` keeps a quarter to a third of
   the people (traces showed `$p.age = v` over ten values stacked with a destination `=`). → 26%.
6. A `not` excluding more than 60% of the people is swapped for the named variant that excludes the
   fewest. → **18% (38 of 213): 21 deliberate (9.9%), 17 organic (8%)**; sizes 0: 38, 1: 77,
   2–5: 83, 6+: 15; empty by compound 7, `$p` filter 6, `not` 2, destination filter 1, several 1.

The trade: the generator now steers away from queries that are empty because of the graph, and
keeps empty results through the deliberate misses (1 in 8), null-heavy graphs (1 in 10), sparse
graphs and the four-clause stacks (1 in 5). Global aggregates over no rows still occur through the
deliberate misses (`read:10`).

### Round 2 results (both properties, 400 cases per property per seed)

| Seed | Queries | Empty | Deliberate | 1 row | 2–5 | 6+ | v1 comparisons | lbug comparisons | Filters |
|---|---|---|---|---|---|---|---|---|---|
| 11 | 1,402 | 291 (20.8%) | 134 (9.6%) | 490 | 544 | 77 | 1,444 | 1,402 | 1,799 |
| 22 | 1,409 | 331 (23.5%) | 152 (10.8%) | 462 | 544 | 72 | 1,362 | 1,409 | 1,820 |
| 33 | 1,405 | 331 (23.6%) | 148 (10.5%) | 476 | 520 | 78 | 1,328 | 1,405 | 1,821 |
| 44 (new) | 1,372 | 332 (24.2%) | 147 (10.7%) | 441 | 531 | 68 | 1,318 | 1,372 | 1,736 |

v1 comparisons count both phases (before and after `ensure_indices`), as in round 1; lbug compares
each query once. Organic empties, by clause, summed over the four seeds: compound 319, `$p` filter
205, destination filter 80, hop 36, `not` 42, several 22. No mismatch of any kind: no failure, no
mismatch log, no v2 error. Round 1, for comparison (seeds 11, 22, 33): 64% of v2 runs empty;
v1 690 / 710 / 626; lbug 1,437 / 1,382 / 1,426.

## Subqueries and bound edges (round 3)

The scope is narrowed to (a) `exists` and `count {}` blocks and (b) bound edges with edge
properties. COVERAGE.md is the quick inventory, and the rest of the language is listed there as
future work.

### What the generator adds

- **Bound edge:** `bound` makes a single `knows` hop `$p $e: knows $f`, `$f $e: knows $p` or
  `$p $e: <knows> $f`.
  - `EF` filters on the nullable `$e.w`: `op c`, `is null`, `is not null`.
  - `Col::EW` returns, orders and aggregates `$e.w`.
  - `Agg::CountCol` is `count(col)`, which counts non-null values.
  - A hop range cannot be bound (`T23`), so a bound edge is always a single hop.
- **`Sub`, a correlated block:**
  - **Kinds:** `exists { … }`, `count { … } op k`, `sum/min/max/avg/count(col) { … } op v`.
  - **Body:** one hop from `$p`, or from `$f` when a Person destination is bound, to `$s`: out,
    in, undirected or `worksAt`. The hop may be bound as `$b`. A second hop `$s knows $t` is
    added one time in four.
  - **Filter:** `$s.age`, `$b.w`, a named `$s`, or `$s.name = $f.name` (a block correlated with a
    second outer binding through a filter only).
- **Constants:** block constants come from a Rust model of the block's value per person
  (`sub_rows`, `sub_value`). The model counts over the people the block can correlate with: the
  hop's starts for `$p`, and everyone for `$f`.
  - `=` stays on counts only; on a sum, extremum or average it becomes `>=`.
  - `SameAsF` is not modelled, so under it the comparison is `>=` the smallest value.
- **Stacking:** the block and the edge filter count as restricting clauses and are trimmed last.
  The fifth of queries that used to stack without limit now stack at most three clauses.
- **Deliberate misses:** 1 in 10, down from 1 in 8.

### v2 semantics, probed (`tests/v2_probe.rs`) and matching the docs

- **Unbound block:** `count { $p knows $x }` counts endpoint pairs, so two parallel `a→b` edges
  count 1.
- **Bound block:** `count { $p $e: knows $x }` counts edges (2). This is the per-pair and
  per-edge rule of the traversal doc, applied inside a block.
- **Undirected block:** an undirected self-loop counts once.
- **Empty block:** with no match, `sum`, `min`, `max` and `avg` satisfy no comparison, and
  `count` is 0.
- **Undirected bound hop:** it returns each edge both ways and a self-loop once. `$e.@src` and
  `$e.@dst` keep the stored orientation.
- **Refusals:**
  - `not exists { … }` is a parse error: the negated block is spelled `not { … }`, which round 1
    already covers.
  - A bare `$e` in `count($e)` is refused with `T23`, as is a bound edge with hop bounds.

### lbug translation decisions (`tests/lbug_probe2.rs`)

- **Blocks:**
  - `exists` becomes `EXISTS { MATCH … WHERE … }`, and `count` becomes `COUNT { MATCH … } op k`.
    lbug correlates them with the outer variables (probed).
  - An unbound block hop runs over `Pair` or `Und`, the same relations as the main hop, so it
    counts pairs. A bound block hop runs over `Knows`, or over `UndE` when undirected.
  - lbug does not apply relationship isomorphism inside one pattern (probed: `c→c→c` reuses the
    self-loop). It matches as GQ does, so a second hop inside a block needs no workaround.
- **Aggregate blocks:** Cypher has no `sum {}`, so an aggregate block becomes
  `OPTIONAL MATCH <block> WITH <outer bindings>, agg(t) AS __s WHERE __s op v`.
  - Over no match the optional row is null, so `sum`, `min`, `max` and `avg` are null and
    `count(t)` is 0. This is GQ's "satisfies no comparison" (probed).
  - The outer row's bindings (`p`, `f` or `c`, `e`) identify it uniquely, because the main hop
    runs over distinct pairs or single edges. Grouping by them therefore keeps every row's
    multiplicity.
- **Undirected bound edge:** lbug matches an undirected self-loop twice. `UndE` holds each
  `Knows` edge both ways, with its `w`, and a self-loop once. The load check counts it.

### Tuning (seed 11; 60, then 100 cases, `v2_matches_v1` only)

| Step | Empty | Of which deliberate |
|---|---|---|
| First version | 36% | 13% |
| `=` kept on counts only; `SameAsF` compared `>=` the smallest value; misses 1 in 10 | 33% | 10% |
| Block constants from the hop's starts | 32% | 10% |
| Three-clause cap on the uncapped fifth (100 cases) | 29% | 11% |
| Block constants from the people the `$p` filters keep | 28% | 11% |
| `is null` on `w` only when some `w` is null; a named block key the block reaches | 28% | 11% |
| No three-clause stack with a block or an edge filter | 20% (full runs) | 8–10% |

### Round 3 results (both properties, 400 cases per property per seed)

| Seed | Queries (all compared with lbug) | Empty | Deliberate | v1 comparisons (bound edge) | Filters |
|---|---|---|---|---|---|
| 11 | 1,402 | 21.0% | 8.0% | 328 (46) | 1,799 |
| 22 | 1,409 | 19.8% | 7.4% | 340 (52) | 1,820 |
| 33 | 1,405 | 20.7% | 10.2% | 364 (50) | 1,821 |
| 44 | 1,372 | 20.6% | 8.7% | 326 (40) | 1,736 |

lbug comparisons per construct, summed over the four seeds. A query can carry several
constructs. The empty range is per seed.

| Construct | lbug comparisons | Empty |
|---|---|---|
| Bound edge | 1,051 | 16–20% |
| Edge filter | 777 | 14–20% |
| `exists` | 603 | 13–18% |
| `count {}` | 594 | 17–19% |
| `count(col) {}` | 609 | 16–22% |
| `min` / `max` block | 1,230 | 20–23% |
| `sum` / `avg` block | 1,196 | 24–26% |
| Block with a bound hop | 1,560 | 20–25% |
| Block correlated with `$f` | 1,330 | 16–23% |

Organic empties by clause, summed: block 225, `$p` filter 142, destination filter 98,
compound 92, `not` 59, hop 35, several 15, edge filter 1.

**Outcome:** no mismatch of any kind. No run failed, no seed wrote a mismatch log, and no
`v2_error`, `v1_error` or `lbug_error` was counted. v1 refuses every block, so lbug is the only
oracle for them; v1 also answered 188 bound-edge queries. No new finding, so no `.gqt` and no
duplicate search this round. Q1 is still the only finding.

### Edge alternatives (optional (c)): probed by hand, not generated

The probe graph (`tests/v2_probe.rs`) has `Knows` a→b twice, a→b `Likes`, b→c `Likes`, b→c
`Knows` and c→c `Knows`. v2's answers, checked by hand against the traversal doc:

| Query | v2 rows | Verdict |
|---|---|---|
| `(knows \| likes)` | (a,b), (b,c), (c,c) | Distinct pairs across both types |
| `$e: (knows \| likes)` | Six rows, one per edge, with the right `@type` and `w` | One row per edge |
| `(knows \| likes){1,2}` | Also (a,c), at distance 2 | Shortest distance over the union of types |
| `<knows \| likes>` | Each pair both ways, the self-loop once | Undirected rule holds |
| `*` | The same as the alternative | Every Person→Person type |

lbug answers the same shapes with `[:Knows|Likes]`, `label(e)` and `* SHORTEST` (probed). The
deduplication would go through a union-pair relation, as `Pair` does for one type.

Generating (c) needs a second Person→Person edge type in the schema, which changes every graph.
It also needs union `Pair`/`Und`/`Reach` relations and another four-seed run. That is not
cheap, so it is left as future work.
