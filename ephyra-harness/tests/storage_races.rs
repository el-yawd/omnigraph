//! Racing conditional writes. Sources, `crates/omnigraph-storage/src/`:
//! - `lib.rs`, `write_text_if_absent`: `false` means another object already existed;
//!   contents identify the writer.
//! - `read_through.rs`, module doc: "an update compares the caller's token against the
//!   directory object's ETag and lands in the layer as a create, so of two racing
//!   updates exactly one wins."
//! The local filesystem is excluded: its if-match is documented as no barrier.

use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, OnceLock};

use ephyra::{gens, Arbitrary};
use object_store::path::Path as ObjectPath;
use object_store::{ObjectStoreExt, PutPayload};
use omnigraph_storage::simulated_bucket::{Provider, SimulatedBucket};
use omnigraph_storage::{FrozenDirectory, ObjectStorageAdapter, StorageAdapter, StorageIoScope};

#[derive(Clone, Copy, Debug, PartialEq, Eq, Arbitrary)]
enum Target {
    Memory,
    MemoryReadThrough,
    S3,
    S3Scoped,
    S3ReadThrough,
    S3ReadThroughScoped,
    Gcs,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Arbitrary)]
enum Race {
    /// Every racer creates the absent key.
    Create,
    /// Every racer replaces the key with the token of one read.
    Update,
    /// Half replace with the token, half delete.
    UpdateVsDelete,
}

#[derive(Clone, Debug, Arbitrary)]
struct Case {
    target: Target,
    race: Race,
    /// Whether the key starts in the base (read-through targets) or in the layer.
    in_base: bool,
    #[ephyra(gen = gens::int(2usize..=6))]
    racers: usize,
}

fn rt() -> &'static tokio::runtime::Runtime {
    static RT: OnceLock<tokio::runtime::Runtime> = OnceLock::new();
    RT.get_or_init(|| tokio::runtime::Builder::new_multi_thread().worker_threads(4).enable_all().build().unwrap())
}

fn unique() -> u64 {
    static N: AtomicU64 = AtomicU64::new(0);
    N.fetch_add(1, Ordering::Relaxed)
}

async fn run(case: Case) {
    let id = unique();
    let mut _keep = Vec::new();
    let mut _dir = None;
    let read_through = matches!(case.target, Target::MemoryReadThrough | Target::S3ReadThrough | Target::S3ReadThroughScoped);
    let seed_base = read_through && case.in_base && case.race != Race::Create;
    let (adapter, key): (Arc<dyn StorageAdapter>, String) = match case.target {
        Target::Memory => (Arc::new(ObjectStorageAdapter::in_memory()), "mem/root/k".into()),
        Target::MemoryReadThrough => {
            let dir = std::env::temp_dir().join(format!("omnigraph-ephyra-race-{}-{id}", std::process::id()));
            std::fs::create_dir_all(&dir).unwrap();
            if seed_base {
                std::fs::write(dir.join("k"), "seed").unwrap();
            }
            let frozen = FrozenDirectory::open(&dir).await.unwrap();
            _dir = Some(dir);
            (Arc::new(ObjectStorageAdapter::read_through(frozen, ObjectPath::from("mem/root"))), "mem/root/k".into())
        }
        Target::S3 | Target::S3Scoped | Target::Gcs | Target::S3ReadThrough | Target::S3ReadThroughScoped => {
            let provider = if case.target == Target::Gcs { Provider::Gcs } else { Provider::S3 };
            let bucket = SimulatedBucket::new(provider);
            let name = format!("race-{}-{id}", std::process::id());
            _keep.push(bucket.answer_to(&[name.as_str()]).unwrap());
            let root = format!("{}://{name}/g/root", provider.scheme());
            let a = match case.target {
                Target::S3 => ObjectStorageAdapter::s3_from_root_uri(&root).unwrap(),
                Target::S3Scoped => ObjectStorageAdapter::s3_from_root_uri_scoped(&root, StorageIoScope::new()).unwrap(),
                Target::Gcs => ObjectStorageAdapter::gcs_from_root_uri(&root).unwrap(),
                _ => {
                    if seed_base {
                        bucket.put(&ObjectPath::from("g/base/k"), PutPayload::from_static(b"seed")).await.unwrap();
                    }
                    let base = format!("s3://{name}/g/base");
                    if case.target == Target::S3ReadThroughScoped {
                        ObjectStorageAdapter::durable_read_through_scoped(&base, &root, StorageIoScope::new()).await.unwrap()
                    } else {
                        ObjectStorageAdapter::durable_read_through(&base, &root).await.unwrap()
                    }
                }
            };
            (Arc::new(a), format!("{root}/k"))
        }
    };
    if case.race != Race::Create && !seed_base {
        adapter.write_text(&key, "seed").await.unwrap();
    }
    let token = if case.race == Race::Create {
        String::new()
    } else {
        let (text, token) = adapter.read_text_versioned(&key).await.unwrap();
        assert_eq!(text, "seed");
        token
    };

    let barrier = Arc::new(tokio::sync::Barrier::new(case.racers));
    let mut handles = Vec::new();
    for i in 0..case.racers {
        let (a, key, token, barrier, race) = (adapter.clone(), key.clone(), token.clone(), barrier.clone(), case.race);
        handles.push(tokio::spawn(async move {
            let contents = format!("writer-{i}");
            barrier.wait().await;
            match race {
                Race::Create => (i, a.write_text_if_absent(&key, &contents).await.map(|won| won.then_some(String::new()))),
                Race::Update => (i, a.write_text_if_match(&key, &contents, &token).await),
                Race::UpdateVsDelete if i % 2 == 1 => (i, a.delete(&key).await.map(|()| None)),
                Race::UpdateVsDelete => (i, a.write_text_if_match(&key, &contents, &token).await),
            }
        }));
    }
    let mut winners = Vec::new();
    for h in handles {
        let (i, result) = h.await.unwrap();
        let result = result.unwrap_or_else(|e| panic!("racer {i} failed: {e}"));
        if result.is_some() {
            winners.push(i);
        }
    }
    let after = adapter.read_text_if_exists(&key).await.unwrap();
    match case.race {
        Race::Create | Race::Update => {
            assert_eq!(winners.len(), 1, "exactly one racer wins, got {winners:?}");
            assert_eq!(after, Some(format!("writer-{}", winners[0])), "the winner's bytes are the object");
        }
        Race::UpdateVsDelete => {
            assert!(winners.len() <= 1, "at most one update wins, got {winners:?}");
            // Every delete ran; an update that won either preceded a delete (object gone)
            // or followed all of them (an update needs the seed's token, so it cannot
            // follow a delete).
            assert_eq!(after, None, "a delete raced every update, so no update can land after it: {after:?}, winners {winners:?}");
        }
    }
    if let Some(d) = _dir {
        let _ = std::fs::remove_dir_all(d);
    }
}

#[ephyra::test(tests = 600)]
fn racing_conditional_writes_have_one_winner(case: Case) {
    rt().block_on(run(case));
}
