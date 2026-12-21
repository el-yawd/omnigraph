**Title:** docs(contract): four places where the contract and the code disagree, found by property testing

Found while property-testing Omnigraph (Ephyra model and metamorphic tests, Elle and Jepsen fault
runs) at upstream `main` `5b7ab1c2`. None of them changes a query answer; each is a statement of
`docs/dev/contract.md` that today's code does not match, or a test that does not cover what its
guard claims. Grouped in one issue because each is small; happy to split any of them out.

### 1. `read:6`: a diff across a schema change on an *empty* type is refused

`read:6`: "Any two commits can be compared, except across a schema change over tables that hold
rows, which is refused."

Repro: a schema with `Person` and an empty `Doc`; load one `Person`; `schema apply` adding an
optional property to `Doc` only; diff the two commits. Expected: an empty answer. Actual:
`ChangeSchemaBoundary { type_name: "Doc" }` (409 `schema_boundary`).

`plan_intervals` in `crates/omnigraph/src/changes/enumerate.rs` exempts an empty table only when
the whole type is added or removed (the `entity_count > 0` guards); a table present on both sides
refuses on any user-schema change, rows or not. The user guide says only "a diff across a schema
change returns 409 `schema_boundary`", so the guide matches the code and the contract does not.
The owner test `integration/changes.rs::commit_changes_refuse_unprovable_schema_boundary` covers a
property add over rows (refused) and an empty type dropped (allowed), not this case. Either check
`entity_count` on both sides before comparing schemas, or drop "over tables that hold rows" from
`read:6` (and `read:5` already lists a schema change as a refusal without that qualifier).

### 2. `read:4`: a full-text search with no index is answered, not refused

`read:4`: "A full-text search is refused when the property is not yet searchable `D25`." Today a
`search` over a property whose full-text index is `missing` is answered by a scan, with correct
rows (checked against LadybugDB over 2,356 queries across index states), and the
`Omnigraph::index_status` docs say answers are correct in every state, an `incompatible` index
being the one that refuses. `D25` lists GQ 3's "a full-text search with no index is answered by a
scan" as a future change, but the code already behaves that way. `read:4` (and `D25`'s row) should
say what happens today.

### 3. Kinds: `branch create` and `branch delete` are two steps, but are not listed as such

The contract's "Kinds of operation" names the operations that are two non-atomic steps (a `load`
onto a new branch; a merge that deletes its source). `docs/dev/recovery.md` ("Graph branch
controls") documents two more with visible intermediate states after a crash:

- `branch create`: the row is published, then the native ref and the clone; a crash before the
  clone leaves a listed branch refusing with `branch_not_ready` ("delete it and create it again");
- `branch delete`: a tombstone on the branch's chain, then the retired row on `main`; a crash
  between leaves a listed branch refusing with `branch_deleted` until the next `branch delete`.

Both behave exactly as recovery.md says under crash injection (40 interrupted deletes and 3
interrupted creates, all finished by the documented recovery). The Kinds list, and `E2` for the
`branch` kind, should mention them.

### 4. The Q006 nesting guard's test never runs an accepted query on a bounded stack

`crates/omnigraph-compiler/src/query/depth.rs` refuses a source past 64 nesting levels or 256
total levels "before the grammar recurses", so that an accepted source cannot exhaust the stack.
In a **debug** build an accepted source still overflows: a flat `or` chain of 50 terms aborts the
process (`thread '<unknown>' has overflowed its stack`) on a 2 MiB thread, the size of the
server's tokio workers, and 100 terms on 8 MiB; `typecheck_query` alone aborts at 51 (2 MiB).
Release builds survive every shape up to where Q006 refuses it (`and`/`or` chains to 250, 60
brackets around a 190-term chain, 60 nested `exists`, nested `not {}`), so production is not
affected. The owner test `a_source_past_either_bound_is_refused_with_q006` checks acceptance
only; a test that runs the deepest accepted shapes through compile and execution on a 2 MiB
thread would catch a release regression too. Debug test runs and local development servers can
abort on accepted queries today.
