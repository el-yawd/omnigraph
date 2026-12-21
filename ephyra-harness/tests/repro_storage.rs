//! Plain reproducers, shrunk from `storage_model.rs` failures. Each test asserts the
//! documented behaviour, so it fails on the unmodified code while the bug stands.

use std::path::PathBuf;
use std::sync::Arc;

use object_store::path::Path as ObjectPath;
use object_store::{ObjectStoreExt, PutPayload};
use omnigraph_storage::simulated_bucket::{Provider, SimulatedBucket};
use omnigraph_storage::{ObjectStorageAdapter, StorageAdapter};

fn temp_root(name: &str) -> PathBuf {
    let p = std::env::temp_dir()
        .join("omnigraph-ephyra-repro")
        .join(format!("{name}-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&p);
    std::fs::create_dir_all(&p).unwrap();
    p
}

async fn empty_object_bounded_read(adapter: &dyn StorageAdapter, uri: &str) {
    adapter.write_text(uri, "").await.unwrap();
    // `read_text_if_exists` sees the empty object.
    assert_eq!(adapter.read_text_if_exists(uri).await.unwrap(), Some(String::new()));
    // "As `read_text_if_exists`, but refuses an object over `max_bytes`": an empty object
    // is within every limit.
    assert_eq!(
        adapter.read_text_if_exists_bounded(uri, 1024).await.unwrap(),
        Some(String::new()),
        "read_text_if_exists_bounded of an empty object"
    );
    assert_eq!(
        adapter.read_bytes_if_exists_bounded(uri, 1024).await.unwrap(),
        Some(Vec::new()),
        "read_bytes_if_exists_bounded of an empty object"
    );
}

/// K1. Shrunk: `Case { target: Local, ops: [WriteBytes(0, []), <bounded read>] }`.
#[tokio::test]
async fn k1_bounded_read_of_empty_object_local() {
    let root = temp_root("k1");
    let uri = root.join("empty.json");
    empty_object_bounded_read(&ObjectStorageAdapter::local(), uri.to_str().unwrap()).await;
}

#[tokio::test]
async fn k1_bounded_read_of_empty_object_memory() {
    empty_object_bounded_read(&ObjectStorageAdapter::in_memory(), "mem/root/empty.json").await;
}

#[tokio::test]
async fn k1_bounded_read_of_empty_object_simulated_s3() {
    let bucket = SimulatedBucket::new(Provider::S3);
    let _names = bucket.answer_to(&["k1-bucket"]).unwrap();
    let adapter = ObjectStorageAdapter::s3_from_root_uri("s3://k1-bucket/root").unwrap();
    empty_object_bounded_read(&adapter, "s3://k1-bucket/root/empty.json").await;
}

/// K2. "Delete every object under `prefix_uri` and the one at it."
/// Shrunk: `Case { target: Local, ops: [Write(5, ""), DeletePrefix(<that key>)] }`.
#[tokio::test]
async fn k2_delete_prefix_naming_one_object_local() {
    let root = temp_root("k2-local");
    let uri = root.join("d0").join("f1_log");
    let uri = uri.to_str().unwrap();
    let adapter = ObjectStorageAdapter::local();
    adapter.write_text(uri, "x").await.unwrap();
    adapter.delete_prefix(uri).await.expect("delete_prefix of an object URI");
    assert!(!adapter.exists(uri).await.unwrap(), "object survived delete_prefix");
}

/// K2 on a durable read-through (shallow clone) root: the call succeeds and the object
/// stays. Shrunk: `Case { target: LocalReadThrough, base: [("f0", "a")], ops: [DeletePrefix("f0")] }`.
#[tokio::test]
async fn k2_delete_prefix_naming_one_object_local_read_through() {
    let dir = temp_root("k2-rt");
    let base = dir.join("base");
    std::fs::create_dir_all(&base).unwrap();
    std::fs::write(base.join("f0"), "a").unwrap();
    let root = dir.join("root");
    let adapter = ObjectStorageAdapter::durable_read_through(
        base.to_str().unwrap(),
        root.to_str().unwrap(),
    )
    .await
    .unwrap();
    let base_object = format!("{}/f0", root.to_str().unwrap());
    let layer_object = format!("{}/f1", root.to_str().unwrap());
    adapter.write_text(&layer_object, "b").await.unwrap();

    adapter.delete_prefix(&base_object).await.unwrap();
    adapter.delete_prefix(&layer_object).await.unwrap();
    assert_eq!(adapter.read_text_if_exists(&layer_object).await.unwrap(), None, "layer object survived delete_prefix");
    assert_eq!(adapter.read_text_if_exists(&base_object).await.unwrap(), None, "base object survived delete_prefix");
}

/// K3. "Move a file, replacing any object at `to_uri`": moving an object onto its own
/// URI must not lose it. Shrunk: `Case { target: Memory, ops: [WriteIfAbsent(10, ""),
/// Rename(10, 10), ReadBounded(10, 0)] }`.
async fn rename_onto_itself(adapter: Arc<dyn StorageAdapter>, uri: &str) {
    adapter.write_text(uri, "payload").await.unwrap();
    adapter.rename_text(uri, uri).await.unwrap();
    assert_eq!(
        adapter.read_text_if_exists(uri).await.unwrap(),
        Some("payload".to_string()),
        "rename onto itself deleted the object"
    );
}

#[tokio::test]
async fn k3_rename_onto_itself_local() {
    let root = temp_root("k3");
    let uri = root.join("f0");
    rename_onto_itself(Arc::new(ObjectStorageAdapter::local()), uri.to_str().unwrap()).await;
}

#[tokio::test]
async fn k3_rename_onto_itself_memory() {
    rename_onto_itself(Arc::new(ObjectStorageAdapter::in_memory()), "mem/root/f0").await;
}

#[tokio::test]
async fn k3_rename_onto_itself_simulated_s3() {
    let bucket = SimulatedBucket::new(Provider::S3);
    let _names = bucket.answer_to(&["k3-bucket"]).unwrap();
    let adapter = ObjectStorageAdapter::s3_from_root_uri("s3://k3-bucket/root").unwrap();
    rename_onto_itself(Arc::new(adapter), "s3://k3-bucket/root/f0").await;
}

#[tokio::test]
async fn k2_delete_prefix_naming_one_object_simulated_s3_read_through() {
    let bucket = SimulatedBucket::new(Provider::S3);
    let _names = bucket.answer_to(&["k2-bucket"]).unwrap();
    bucket
        .put(&ObjectPath::from("g/base/f0"), PutPayload::from_static(b"a"))
        .await
        .unwrap();
    let adapter =
        ObjectStorageAdapter::durable_read_through("s3://k2-bucket/g/base", "s3://k2-bucket/g/root")
            .await
            .unwrap();
    adapter.delete_prefix("s3://k2-bucket/g/root/f0").await.unwrap();
    assert_eq!(adapter.read_text_if_exists("s3://k2-bucket/g/root/f0").await.unwrap(), None);
}

/// K4. A read-through mount refuses a rename of a base file, and a write into its
/// reserved `__clone/` directory, before it sends anything. The scope above the mount
/// classifies both refusals as unknown outcomes: the scope turns uncertain and the
/// key stays refused "until a replacement scope". Shrunk:
/// `Case { target: S3ReadThroughScoped, base: [("d1/f1_log", "")], ops: [Rename(11, 0)] }`.
#[tokio::test]
async fn k4_read_through_refusal_leaves_scope_uncertain() {
    use omnigraph_storage::StorageIoScope;
    let dir = temp_root("k4");
    let base = dir.join("base");
    std::fs::create_dir_all(&base).unwrap();
    std::fs::write(base.join("f0"), "a").unwrap();
    let root = dir.join("root");
    let root = root.to_str().unwrap();
    let scope = StorageIoScope::new();
    let adapter =
        ObjectStorageAdapter::durable_read_through_scoped(base.to_str().unwrap(), root, scope.clone())
            .await
            .unwrap();
    assert!(!scope.is_uncertain());

    // Documented refusal: "Read-through mounts refuse to rename base files."
    let to = format!("{root}/moved");
    assert!(adapter.rename_text(&format!("{root}/f0"), &to).await.is_err());
    assert!(!scope.is_uncertain(), "a refusal that sent nothing left the scope uncertain");
    adapter
        .write_text(&to, "fresh")
        .await
        .expect("the destination of a refused rename stays writable");
}

#[tokio::test]
async fn k4_reserved_write_refusal_leaves_scope_uncertain() {
    use omnigraph_storage::StorageIoScope;
    let dir = temp_root("k4-reserved");
    let base = dir.join("base");
    std::fs::create_dir_all(&base).unwrap();
    let root = dir.join("root");
    let root = root.to_str().unwrap();
    let scope = StorageIoScope::new();
    let adapter =
        ObjectStorageAdapter::durable_read_through_scoped(base.to_str().unwrap(), root, scope.clone())
            .await
            .unwrap();
    assert!(adapter.write_text(&format!("{root}/__clone/x"), "y").await.is_err());
    assert!(!scope.is_uncertain(), "a refused reserved write left the scope uncertain");
}
