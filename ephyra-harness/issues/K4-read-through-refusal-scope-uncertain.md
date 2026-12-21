Title: bug: a read-through mount's own refusal leaves the storage scope uncertain

Labels (template default): bug, needs-triage

### Actual result

On a scoped durable read-through adapter (`ObjectStorageAdapter::durable_read_through_scoped`), two refusals the mount makes before it sends anything are recorded as requests with an unknown outcome:

- renaming a file the base holds ("Read-through mounts refuse to rename base files");
- writing inside the reserved `__clone/` directory.

After either one, `scope.is_uncertain()` is `true`. Every later write to the rename's destination, and every `delete_prefix` over it, fails with:

```
a prior request ... has an unknown outcome and could still land; this key stays refused until a replacement scope
```

### Expected result

The call returns `Err`, the scope stays certain, and the destination stays writable. `scoped.rs` tracks requests "that could overwrite a newer value if they land late", and `refused_before_applying` exempts requests the store refused before applying them. These two refusals send nothing, so they can never land.

### GQT reproduction or limitation

GQT cannot express this. The defect is in `omnigraph-storage`'s `StorageAdapter` scope accounting, below the query layer, and no GQ statement renames a base file or writes into `__clone/`. Rust reproduction (`omnigraph-storage` with feature `test-util`, plus `tokio`):

```rust
use omnigraph_storage::{ObjectStorageAdapter, StorageAdapter, StorageIoScope};

#[tokio::test]
async fn read_through_refusal_leaves_scope_certain() {
    let dir = tempfile::tempdir().unwrap();
    let base = dir.path().join("base");
    std::fs::create_dir_all(&base).unwrap();
    std::fs::write(base.join("f0"), "a").unwrap();
    let root = dir.path().join("root");
    let root = root.to_str().unwrap();
    let scope = StorageIoScope::new();
    let adapter = ObjectStorageAdapter::durable_read_through_scoped(
        base.to_str().unwrap(), root, scope.clone()).await.unwrap();

    let to = format!("{root}/moved");
    assert!(adapter.rename_text(&format!("{root}/f0"), &to).await.is_err());
    assert!(!scope.is_uncertain());                       // fails today
    adapter.write_text(&to, "fresh").await.unwrap();      // fails today

    assert!(adapter.write_text(&format!("{root}/__clone/x"), "y").await.is_err());
    assert!(!scope.is_uncertain());                       // fails today (fresh scope)
}
```

The same holds over an S3 base (checked with the `dst` simulated bucket).

**Cause:** both refusals in `read_through.rs` (`rename_of_base`, `reserved_write`) are `object_store::Error::Generic { store: "ReadThroughStore", .. }`. `conditional::classify_failed_request` counts every `Generic` error as ambiguous unless its store is `"InMemory"` or the scope's own (`OWNED_STORE_NAME`).

**Reachability:** no production caller renames a base file or writes into `__clone/` today. Served clone roots use this scoped mount (`ClusterStore::for_clone_root`), and an uncertain scope blocks a clean server release (invariants: "Clean server release ... refuses sticky uncertainty"), the same effect as #1067. Possible direction: a typed refusal from the read-through store that the classifier treats as refused-before-applying, rather than another store name in the allow list.

Contract: keeps E4, E5.

### Version

Source build at commit b0f5a758 (main), Lance 15.0.0, Rust 1.97.1.

### Execution path

Embedded Rust API (`omnigraph-storage`).

### Environment

Linux x86_64; local filesystem base, and the simulated S3 bucket (`dst` feature).

Found with property-based testing (Ephyra), shrunk from a model-based test of `StorageAdapter`.
