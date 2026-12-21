Title: bug: merging a branch back after a fast-forward publishes a commit that changes nothing

Labels (template default): bug, needs-triage

### Actual result

After a branch `b` is fast-forwarded to `main` (`branch merge main into b`), `branch merge b into main` answers `fast_forward` and publishes a new commit on `main`, though `main`'s data does not change. Merging the two branches into each other in turn publishes a new identical commit every time, each with an empty change-feed entry.

```
step 4 (branch merge): merge outcome mismatch: expected `already_up_to_date`, got `fast_forward`
```

### Expected result

`docs/user/branching/merge.md`: "Already up to date: the target already contains the source changes" and "An already-up-to-date merge publishes nothing and returns `commit: null`." `b` holds exactly `main`'s state, so the merge is already up to date and publishes nothing. Contract: `merge.changes` ("one commit on the target, or none").

Note that the guide's fast-forward rule ("the target still has the merge base's schema and table versions") is also literally true here, so the two outcome definitions overlap for this case; the maintainers may prefer to settle it in the guide. `merge_base_repeat_fast_forward_through_merged_parent.gqt` covers a repeated fast-forward with a write on the source in between, not this case.

### GQT reproduction or limitation

```text
# issue: none
# notes: b fast-forwards to main. Merging b back into main brings nothing new,
# notes: so it should be already_up_to_date and publish no commit.

--- runner
timeout_ms: 10000
environments:
  - target: omnigraph-engine
    storage: local-filesystem

--- schema
node Person {
    name: String @key
    age: I32
}

--- seed
{"type":"Person","data":{"name":"a","age":1}}

--- mutate
branch create b

--- expect ok

--- mutate
query main_sets_a() {
    update Person set { age: 0 } where name = "a"
}

--- expect affected: nodes=1 edges=0

--- mutate
branch merge main into b

--- expect outcome: fast_forward

--- mutate
branch merge b into main

--- expect outcome: already_up_to_date

--- query
query main_rows() { match { $p: Person } return { $p.name, $p.age } }

--- expect unordered
{"p.name":"a","p.age":0}

--- expect shape
p.name: String
p.age: I32
```

Fails on the `already_up_to_date` step: the outcome is `fast_forward`.

**Likely cause:** `crates/omnigraph/src/exec/merge.rs` decides "already up to date" from commit history only (near line 5266). The fast-forward into `b` writes its own two-parent commit, so on the way back `main`'s head is the merge base and the fast-forward path (near line 5374) publishes. Nothing compares the source's state with the target's.

**Reachability:** any `branch merge`, in the common pattern of syncing a task branch from `main` and merging it back. Data stays correct; the cost is an empty commit, an empty change-feed entry, and an outcome that claims a change.

**Related:**
- #856 / #867 fixed a different case: merging the *same* source into the *same* target again, after a new write on the source, reported `merged` instead of `fast_forward`. #867 made `fast_forward` compare state rather than head identity. Its notes already name this case as left as it was: "Not changed: merging `main` back into the branch right after its fast forward still reports `fast_forward` with a new commit, not `already_up_to_date`, which is still decided by head identity." No issue tracks it; this one would.
- #1430 (writes that change nothing still publish), the same problem for loads and mutations.

### Version

Source build at commit b0f5a758 (main), Lance 15.0.0, Rust 1.97.1.

### Execution path

Embedded Rust API (also reproduced through the GQT runner, which drives the engine).

### Environment

Linux x86_64; local filesystem.

Found with property-based testing (Ephyra), shrunk from a model-based test of branches and merges to `[update a on main, merge main into b1, merge b1 into main]`.
