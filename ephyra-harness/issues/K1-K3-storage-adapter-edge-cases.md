Title: bug: StorageAdapter edge cases: bounded read of an empty object, delete_prefix on one object, rename onto itself

Labels (template default): bug, needs-triage

Three small violations of the documented `omnigraph-storage` `StorageAdapter` API, found together. No production caller reaches any of them today (details at the end), so they are latent. Filed as one issue because they are in the same trait and each fix is local; happy to split.

### Actual result

1. **Bounded read of an empty object fails, on every backend.** `read_text_if_exists_bounded(uri, 1024)` (and `read_bytes_if_exists_bounded`) on an empty object fails. Local: `Generic LocalFileSystem error: Requested range was invalid`. In-memory and S3: `Invalid range: Wanted range starting at 0, but object was only 0 bytes long`.
2. **`delete_prefix` on a URI naming one object.** Local filesystem: fails with `Not a directory (os error 20)`. Local durable read-through (shallow clone): returns `Ok(())` and deletes nothing, for a base object and for a layer object. The S3 read-through path is correct.
3. **`rename_text(u, u)` deletes the object** on the in-memory and S3 adapters. Local is correct.

### Expected result

1. "As `read_text_if_exists`, but refuses an object over `max_bytes`": an empty object is within every limit, so `Ok(Some(""))` / `Ok(Some(vec![]))`.
2. "Delete every object under `prefix_uri` and the one at it. Idempotent": the object is gone.
3. "Move a file, replacing any object at `to_uri`": moving an object onto itself keeps it.

### GQT reproduction or limitation

GQT cannot express this: these are `StorageAdapter` calls below the query layer, and no GQ statement reaches them. Rust reproduction (`omnigraph-storage`, plus `tokio`, `tempfile`):

```rust
use omnigraph_storage::{ObjectStorageAdapter, StorageAdapter};

#[tokio::test]
async fn bounded_read_of_empty_object() {
    let a = ObjectStorageAdapter::in_memory();
    a.write_text("mem/root/empty.json", "").await.unwrap();
    assert_eq!(a.read_text_if_exists("mem/root/empty.json").await.unwrap(), Some(String::new()));
    assert_eq!(a.read_text_if_exists_bounded("mem/root/empty.json", 1024).await.unwrap(),
               Some(String::new()));                        // Err today
}

#[tokio::test]
async fn delete_prefix_naming_one_object() {
    let dir = tempfile::tempdir().unwrap();
    let uri = dir.path().join("f0");
    let uri = uri.to_str().unwrap();
    let a = ObjectStorageAdapter::local();
    a.write_text(uri, "x").await.unwrap();
    a.delete_prefix(uri).await.unwrap();                    // ENOTDIR today
    assert!(!a.exists(uri).await.unwrap());
}

#[tokio::test]
async fn rename_onto_itself() {
    let a = ObjectStorageAdapter::in_memory();
    a.write_text("mem/root/f0", "payload").await.unwrap();
    a.rename_text("mem/root/f0", "mem/root/f0").await.unwrap();
    assert_eq!(a.read_text_if_exists("mem/root/f0").await.unwrap(),
               Some("payload".to_string()));                // None today
}
```

Further variants (simulated S3, local read-through for item 2) were checked with the `dst` simulated bucket and `durable_read_through`.

**Causes:**

1. `bounded_get` (`crates/omnigraph-storage/src/lib.rs`) reads `get_range(0..max + 1)`, and a byte range cannot read an empty object. `read_text_versioned_if_exists_bounded` already avoids this with a plain GET and a size check ("A plain GET, because an HTTP byte range cannot read an empty object").
2. Local: `remove_dir_all` on a file. Local read-through: its branch returns before the final "delete the object at the exact prefix" step that the S3 path runs.
3. `object_store`'s default rename is copy then delete, so the delete removes the copy. The adapter's own Azure branch (copy, then `delete(from)`) has the same shape.

**Reachability:** today `delete_prefix` is called only on graph-root and lease directories, `rename_text` only with distinct names, and bounded reads only on payloads that must parse (policies, bundles, claims, graph-index artifacts), which are never empty.

### Version

Source build at commit b0f5a758 (main), Lance 15.0.0, Rust 1.97.1.

### Execution path

Embedded Rust API (`omnigraph-storage`).

### Environment

Linux x86_64; local filesystem, in-memory object store, simulated S3 bucket (`dst` feature).

Found with property-based testing (Ephyra), shrunk from a model-based test of `StorageAdapter`.
