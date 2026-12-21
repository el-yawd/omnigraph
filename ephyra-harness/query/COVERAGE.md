# GQ coverage of the query harness

A quick map, not an audit. Built from `crates/omnigraph-compiler/src/query/query.pest`, the
v1 gate (`crates/omnigraph-reference-engine/src/gate.rs`) and `docs/user/queries/index.md`,
`traversal.md`, `docs/user/mutations/index.md` and `docs/user/search/index.md`.

**Generated** means the `differential.rs` generator writes the construct. In the
**oracle** column:

- **v1** is the frozen reference engine. It answers only what its gate admits.
- **lbug** is LadybugDB 0.23.1, given a Cypher translation built from the typed generator.
- **model** is the three-valued-logic evaluator in `compound_filters_match_three_valued_logic`.
- **meta** is a metamorphic check: the three traversal modes give the same rows, and so do the
  runs before and after `ensure_indices`.

Every generated construct also gets **meta**.

## Read queries

| Construct | Doc | Generated | Oracle | Notes |
|---|---|---|---|---|
| Node binding `$p: Person` | queries/index | yes | v1, lbug | |
| Binding match `$p: Person { name: … }` | queries/index | no | — | Future work: it is a filter in another spelling |
| Single comparison filter (`= != < <= > >=`) on String / I64 | queries/index | yes | v1, lbug | Constants come from the values present |
| `and` / `or` / `not` / parentheses | queries/index | yes | model, lbug | v1 refuses them |
| `is null` / `is not null` | queries/index | yes | model, lbug | |
| `in [list]` | queries/index | yes (`team in […]`) | model, lbug | No empty list, no list parameter |
| `contains`, `starts_with` on String | queries/index | no | — | Future work (lbug has `CONTAINS` and `STARTS WITH`) |
| `contains` on a list property | queries/index | no | — | The schema has no list property |
| Single hop, directed, out and in | traversal | yes | v1, lbug | Set semantics for endpoint pairs (`Pair` relation) |
| Undirected hop `<knows>` | traversal | yes | v1, lbug | Self-loop once (`Und` relation) |
| Hop range `{lo,hi}` | traversal | yes (1..=4) | v1, lbug | Shortest distance (`Reach` relation, filled per query) |
| Cross-type hop (`worksAt`) | traversal | yes | v1, lbug | |
| **Bound edge `$e: knows`** | traversal | **yes** | v1, lbug | One row per edge, so parallel edges are distinct; undirected self-loop once (`UndE`) |
| **Edge property in filter / return / order / aggregate** (`$e.w`, nullable) | queries/index | **yes** | v1, lbug | `$e.w op c`, `is null`, `is not null` |
| `$e.@src`, `$e.@dst`, `$p.@id` | queries/index | no | — | Future work |
| `$e.@type` | queries/index | no | — | v1 refuses it. Future work, with (c) |
| Edge alternatives `(knows \| likes)`, wildcard `*` | traversal | no | — | Optional (c): five shapes probed by hand on v2 and lbug (NOTES.md), not generated. v1 refuses them |
| `not { … }` | queries/index | yes | v1, lbug | `not exists { … }` is not GQ syntax (parse error); `not {}` is the spelling |
| **`exists { … }`** | queries/index | **yes** | lbug | v1 refuses it. Correlated with `$p` or `$f`, one hop, optionally bound, optionally a second hop |
| **`count { … } op k`** | queries/index | **yes** | lbug | `COUNT {}`. An unbound block counts endpoint pairs and a bound one counts edges |
| **`sum/min/max/avg(expr) { … } op v`**, `count(expr) { … }` | queries/index | **yes** | lbug | `OPTIONAL MATCH … WITH …, agg AS __s WHERE …`; no match satisfies no comparison |
| Block correlated through a filter only (`$s.name = $f.name`) | queries/index | yes | lbug | |
| Several patterns joined by a filter (cross product) | queries/index | no | — | Future work |
| `return` properties | queries/index | yes | v1, lbug | |
| `return` aggregates `count sum avg min max` | queries/index | yes | v1, lbug | Integer `sum` / `avg` compared as F64 |
| `count($x.prop)` (non-null count) | queries/index | yes | v1, lbug | |
| `count(distinct …)` | queries/index | no | — | Future work (GQT refuses it before v1; lbug has `count(DISTINCT)`) |
| `return distinct` | queries/index | yes | lbug | v1 ignores `distinct`, so it is skipped for v1, as GQT does |
| Return expressions: comparisons `as alias`, literals, `now()` | queries/index | no | — | Future work |
| Bare node return `$p` (object) | queries/index | no | — | Future work |
| `order` on every returned column, asc/desc, nulls first asc | queries/index | yes | v1, lbug | With ties, rows are compared as bags; never a `limit` without `order` (`G14`) |
| `order` by an unprojected property / an alias | queries/index | no | — | Future work |
| `limit` | queries/index | yes (with `order` only) | v1, lbug | |
| Typed parameters (incl. nullable, unused, null) | queries/index | no | — | Future work (d) |
| Literal types: DateTime, Date, F64, Bool, enum, list | queries/index | no | — | Future work (d). The schema has String and I64 only |
| Interfaces / polymorphic bindings | schema/index | no | — | Future work |
| `@Operator` catalogue types | queries/catalogue | no | — | Out of scope |
| `nearest`, `exhaustive` flag | search/index | no | — | Future work (e): exact brute-force oracle |
| `search`, `fuzzy`, `match_text`, `bm25`, `rrf` | search/index | no | — | Future work (e): refusal without an index, metamorphic checks |
| Historical read at a commit (`ReadTarget::snapshot`) | queries/index | no | — | Future work (f) |
| `set` / `reset` / `show` settings | queries/settings | partly | meta | Only `traversal` is varied |
| `explain` | queries/explain | no | — | Out of scope |

## Mutations and other statements

| Construct | Doc | Generated | Oracle | Notes |
|---|---|---|---|---|
| `insert` / `upsert` / `replace` / `update` / `delete` | mutations/index | no | — | Future work (g): lbug full-state comparison; extend the engine agent's model |
| Edge insert / delete, cascade on node delete | mutations/index | no | — | Future work (g) |
| Refusals: existing key, key update, missing endpoint, missing required value, mixing deletes | mutations/index | no | — | Future work (g) |
| `load csv`, branch / commit statements | mutations, branching | no | — | Out of this harness's scope |

## Summary

- 45 rows. 22 are generated (one of them, settings, only in part):
  - 13 have v1 among their oracles, 21 lbug and 3 model.
  - All 22 are checked by meta. The settings row is checked by meta alone.
  - 23 are not generated.
- New this round:
  - Bound edges, the nullable edge property `$e.w`, `count(col)`, `exists`, `count {}`, and
    `sum/min/max/avg/count(col)` blocks.
  - Over seeds 11, 22, 33 and 44, they were compared with lbug 5,588 times (one query can carry
    several constructs): 1,051 bound edges, 777 edge filters, 603 `exists`, 594 `count {}`,
    3,035 aggregate blocks.
  - v1 also answered 188 bound-edge queries. No disagreement.
- Left uncovered:
  - **Edge alternatives (c):** the schema needs a second edge type.
  - **The rest of the read surface (d):** string predicates, system fields, parameters,
    literal types, return expressions, joins.
  - **Search (e), historical reads (f) and mutations (g).**

  These are future work by scope decision, not because no oracle could check them: each row
  names the oracle it would use.
