# Ephyra harness for Omnigraph: properties and their sources

Standalone crate (own `[workspace]`), not a member of the Omnigraph workspace.

## Storage (`omnigraph-storage`, `StorageAdapter`)

1. **Model equivalence of every adapter.** Any sequence of `write_text`, `write_bytes`,
   `write_text_if_absent`, reads (plain, `_if_exists`, bounded, versioned), `write_text_if_match`,
   `exists`, `delete`, `delete_prefix`, `rename_text`, `list_dir`, `list_dir_bounded` gives the
   answers of a key/value reference model. Source: the doc comments on each method of
   `StorageAdapter` (`crates/omnigraph-storage/src/lib.rs`).
   Adapters: local filesystem, in-memory, local durable read-through (shallow clone), in-memory
   read-through over a frozen directory.
2. **CAS token semantics.** `write_text_if_match` applies iff the token is current: on the local
   filesystem the token is the content hash (documented), elsewhere an ETag.
3. **Read-through durability.** "A later adapter over the same root finds the same graph."
   (`durable_read_through` doc). Reopen after a sequence and compare all state.
4. **Bounded listing.** `list_dir_bounded` fails exactly when a documented limit is exceeded and
   otherwise returns the direct children with the suffix, "never a truncated success".

## Rejected candidate

- **Branch names with Lance reserved inner segments** (`team/data/x`, `team/_versions/x`, ...).
  `ensure_new_branch_name` admits them while Lance's `check_new_branch` refuses them. Not a bug:
  Omnigraph never calls Lance's `create_branch`/`reserve_branch` in production, and Lance's rule
  guards an overlap with an ancestor ref's `data/` that cannot exist, since every native ref ends in
  `.ULID`. End to end with the CLI, create, load, list and delete all succeed.

## Core (`ephyra-harness/core/`, build with `CARGO_TARGET_DIR=../../target`)

5. **`LruMap` equals a reference LRU** (`tests/lru_map.rs`): get, get_mut, insert, touch,
   demote, pop_oldest, retain, invalidate_all; length and recency order after every step.
   20,000 cases, clean. `touch` of an absent key leaves a valueless recency entry; only
   `#[cfg(test)]` code calls it that way, so it is not reported.
6. **`RangeReadMemo` is transparent** (`tests/range_memo.rs`): every `GetRange` shape, empty and
   absent objects, budgets from 0 to 2 KiB, rewrites of pass-through paths. Each answer (bytes,
   range, size or error) equals the inner store's. 50,000 cases, clean; a companion test proves
   the memo serves repeats of `data/` paths, so the pass is not vacuous.
