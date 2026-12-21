# Ephyra fingerprint and diff campaign: notes and triage log

Tested at `b0f5a758` (main), Lance 15.0.0. Crate: `ephyra-harness/fingerprint/` (standalone, own
`[workspace]`). Build with `CARGO_TARGET_DIR=/home/yawd/Projects/omnigraph/target`; runs use
`RUST_MIN_STACK=268435456`. Coverage labels go to `$FP_LABELS` when set.

## Property: `fingerprint_and_diff_match_the_model` (`tests/fingerprint_model.rs`)

Schema: `Person` (keyed; I32, F64, I64, DateTime, Date, [String], Bool, Blob, all optional),
`Doc` (unkeyed node, U32, explicit ids), `Knows` (keyed edge), `Ref` (unkeyed edge, explicit
ids, endpoints that move). Names include precomposed and decomposed `é` (distinct keys).

Each case starts from a seed load (four people, two Knows, one Ref, one Doc), then 1–8 steps:
a write on `main`; a work branch (1–3 writes on the branch, 0–2 on `main` meanwhile, then merge
into `main`: fast-forward, three-way, or refused); optimize; index build; cleanup (keep 3, or
keep 1 at age zero). Writes are logical (put a whole person, set one property, delete a person,
link, unlink, put/delete a Ref or Doc), each sent by one of several routes: load `replace`,
load `upsert` with every property explicit, a delete then an equal reinsert in two commits,
a mutation `update` or `insert`. A model holds every commit's logical state; it predicts which
writes and merges are refused (missing endpoint, an insert of an existing key, a keyed three-way
merge conflict, an orphan edge).

Checks:
- after every step: `main`'s export equals the model; the warm handle's incremental fingerprint
  (`Reuse`) of the head equals a `Full` scan of the same commit;
- at the end, every recorded commit in a shuffled order: warm `Reuse` equals a cold handle's
  `Full`, and equals the digest taken at that step (`read:11`, `E7`); a reclaimed commit must
  refuse on both;
- `read:6`: for every pair of readable commits, digests are equal exactly when the logical states
  are equal;
- a second root, loaded directly with the final state in a shuffled line order, has the same
  schema digest, per-type digests and graph digest;
- diff for many pairs (each with itself, with the seed's parent, neighbours, a random one): every
  image equals the model's entity (before and after), insert/update/delete well formed, no update
  that changes nothing, no entity twice, the diff applied to `from` gives `to`, and a paged run
  (page size 1–6) concatenates to the one-page answer.

## Tests: `tests/schema_change.rs`

- a historical fingerprint is unchanged by a later schema apply (warm and cold); the head's
  schema digest changes; a diff across a property add over a table with rows refuses;
- two roots with the same accepted schema (one through `schema apply`) and rows: equal digests;
- `diff_across_a_property_add_on_an_empty_type_answers`: **fails**, finding F1.

## Findings

### F1. A diff across a property add on an empty type refuses (contract `read:6`)

`read:6`: "Any two commits can be compared, except across a schema change over tables that hold
rows, which is refused." Input: schema with `Person` and an empty `Doc`; load one Person; apply a
schema that adds an optional property to `Doc` only; diff the two commits. Expected: an empty
answer. Actual: `ChangeSchemaBoundary { type_name: "Doc" }`. Cause: `changes/enumerate.rs`
`plan_intervals` exempts an empty table only when the whole type is added or removed
(`entity_count > 0` guards); a table present on both sides refuses on any user-schema change,
rows or not. The user guide says only "a diff across a schema change returns 409
`schema_boundary`", so the guide matches the code; the contract statement does not, and has no
gap row. Existing owner `integration/changes.rs::commit_changes_refuse_unprovable_schema_boundary`
covers a property add over rows (refused) and an empty type dropped (allowed), not this case.
Severity: low (an unnecessary refusal; a feed consumer would re-baseline, and `read:5` already
lists a schema change as a refusal without the rows qualifier). Resolution is either the code
(check `entity_count` on both sides before comparing user schemas) or the contract wording.

## Triage log

1. **Harness: cleanup needs a bound.** `cleanup` with neither `keep_versions` nor `older_than`
   refuses ("requires at least one"). The mild cleanup now keeps 3.
2. **Model: DateTime spelling.** A `DateTime` with zero milliseconds reads back without the
   fraction (`1970-01-01T00:00:00`); the model now uses the canonical spelling.
3. **Model: delete-then-reinsert cascades.** That route deletes the person first, which deletes
   its edges (`write:6`); the model now cascades for that route.
4. **Harness: a null parameter.** `$w: I32` is not nullable; a link without `w` uses a second
   query.
