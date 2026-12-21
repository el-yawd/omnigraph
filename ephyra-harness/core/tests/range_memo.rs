//! `omnigraph_core::read_memo` is transparent: a read through a `RangeMemoStore` answers what
//! the wrapped store answers (bytes, range, size, or an error), for every `GetRange` shape.
//! Source: `read_memo.rs` module doc ("serves the repeat"; only immutable paths are memoized,
//! everything else passes through).

use std::sync::{Arc, OnceLock};

use arrow_array::{Int32Array, RecordBatch, RecordBatchIterator};
use arrow_schema::{DataType, Field, Schema};
use ephyra::{gens, Arbitrary};
use lance::io::WrappingObjectStore;
use lance::session::Session;
use object_store::memory::InMemory;
use object_store::path::Path;
use object_store::{GetOptions, GetRange, ObjectStore, ObjectStoreExt, PutPayload};
use omnigraph_core::read_memo::{RangeMemoWrapper, RangeReadMemo};

/// Relative to the dataset base. The first three are memoized, the rest pass through.
const FILES: &[&str] = &[
    "data/a.lance",
    "_indices/u1/page.idx",
    "_deletions/1-0-x.arrow",
    "_versions/3.manifest",
    "_transactions/0-x.txn",
    "data/b.lance",
];
const MUTABLE: &[usize] = &[3, 4];

#[derive(Clone, Debug, Arbitrary)]
enum Range {
    Whole,
    Bounded(#[ephyra(gen = gens::int(0u64..=40))] u64, #[ephyra(gen = gens::int(0u64..=40))] u64),
    Offset(#[ephyra(gen = gens::int(0u64..=40))] u64),
    Suffix(#[ephyra(gen = gens::int(0u64..=40))] u64),
}

#[derive(Clone, Debug, Arbitrary)]
enum Op {
    Read(#[ephyra(gen = gens::int(0usize..=5))] usize, Range),
    /// Overwrite a pass-through object (index into `MUTABLE`) with this many bytes.
    Rewrite(#[ephyra(gen = gens::int(0usize..=1))] usize, #[ephyra(gen = gens::int(0usize..=32))] usize),
}

#[derive(Clone, Debug, Arbitrary)]
struct Case {
    /// Object sizes; `None` leaves the file absent.
    #[ephyra(gen = gens::vec(gens::option(gens::int(0usize..=32))).len(6..=6))]
    sizes: Vec<Option<usize>>,
    #[ephyra(gen = gens::int(0u64..=2048))]
    budget: u64,
    #[ephyra(gen = gens::vec(ephyra::any::<Op>()).len(1..=30))]
    ops: Vec<Op>,
}

fn rt() -> &'static tokio::runtime::Runtime {
    static RT: OnceLock<tokio::runtime::Runtime> = OnceLock::new();
    RT.get_or_init(|| tokio::runtime::Builder::new_multi_thread().worker_threads(2).enable_all().build().unwrap())
}

struct Fixture {
    dataset: lance::Dataset,
    session: Arc<Session>,
    _dir: std::path::PathBuf,
}

async fn fixture() -> &'static Fixture {
    static F: tokio::sync::OnceCell<Fixture> = tokio::sync::OnceCell::const_new();
    F.get_or_init(|| async {
        let dir = std::env::temp_dir().join(format!("omnigraph-ephyra-memo-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let schema = Arc::new(Schema::new(vec![Field::new("v", DataType::Int32, false)]));
        let batch = RecordBatch::try_new(schema.clone(), vec![Arc::new(Int32Array::from(vec![1]))]).unwrap();
        let uri = dir.join("t.lance");
        let dataset = lance::Dataset::write(RecordBatchIterator::new(vec![Ok(batch)], schema), uri.to_str().unwrap(), None)
            .await
            .unwrap();
        Fixture { dataset, session: Arc::new(Session::default()), _dir: dir }
    })
    .await
}

/// Byte `i` of a version-`v` object: distinct per version so a stale serve shows.
fn body(size: usize, version: u8) -> Vec<u8> {
    (0..size).map(|i| (i as u8).wrapping_mul(7).wrapping_add(version)).collect()
}

fn get_range(r: &Range) -> Option<GetRange> {
    match *r {
        Range::Whole => None,
        Range::Bounded(a, b) => Some(GetRange::Bounded(a..b)),
        Range::Offset(o) => Some(GetRange::Offset(o)),
        Range::Suffix(s) => Some(GetRange::Suffix(s)),
    }
}

type Answer = Result<(Vec<u8>, std::ops::Range<u64>, u64), String>;

async fn answer(store: &dyn ObjectStore, path: &Path, range: &Range) -> Answer {
    let opts = GetOptions { range: get_range(range), ..Default::default() };
    match store.get_opts(path, opts).await {
        Err(e) => Err(kind(&e)),
        Ok(r) => {
            let (range, size) = (r.range.clone(), r.meta.size);
            r.bytes().await.map(|b| (b.to_vec(), range, size)).map_err(|e| kind(&e))
        }
    }
}

fn kind(e: &object_store::Error) -> String {
    match e {
        object_store::Error::NotFound { .. } => "NotFound".into(),
        other => format!("{}", other).split(':').next().unwrap_or("").to_string(),
    }
}

async fn run(case: Case) {
    let f = fixture().await;
    let memo = RangeReadMemo::new(case.budget);
    let wrapper = RangeMemoWrapper::new(&memo);
    wrapper.register_dataset(&f.dataset, &f.session).await;
    let registry = f.session.store_registry();
    let prefix = registry
        .calculate_object_store_prefix(f.dataset.uri(), f.dataset.initial_storage_options())
        .unwrap();
    let base = f.dataset.refs.base().clone();
    let path = |i: usize| -> Path { Path::from(format!("{}/{}", base.as_ref(), FILES[i])) };

    let inner = Arc::new(InMemory::new());
    let mut version = [0u8; 6];
    for (i, size) in case.sizes.iter().enumerate() {
        if let Some(size) = size {
            inner.put(&path(i), PutPayload::from(body(*size, 0))).await.unwrap();
        }
    }
    let memoized = wrapper.wrap(&prefix, inner.clone() as Arc<dyn ObjectStore>);

    for (step, op) in case.ops.iter().enumerate() {
        match op {
            Op::Read(i, r) => {
                let direct = answer(inner.as_ref(), &path(*i), r).await;
                let through = answer(memoized.as_ref(), &path(*i), r).await;
                assert_eq!(through, direct, "step {step} {op:?}: memo answer differs for {}", FILES[*i]);
            }
            Op::Rewrite(m, size) => {
                let i = MUTABLE[*m % MUTABLE.len()];
                version[i] = version[i].wrapping_add(1);
                memoized.put(&path(i), PutPayload::from(body(*size, version[i]))).await.unwrap();
            }
        }
    }
}

#[ephyra::test(tests = 5000)]
fn range_memo_is_transparent(case: Case) {
    rt().block_on(run(case));
}

/// Guards the property against vacuity: a repeated read of a memoized path is served
/// without the inner store, so deleting the object underneath does not change the answer.
#[test]
fn memo_engages_on_immutable_paths() {
    rt().block_on(async {
        let f = fixture().await;
        let memo = RangeReadMemo::new(1 << 20);
        let wrapper = RangeMemoWrapper::new(&memo);
        wrapper.register_dataset(&f.dataset, &f.session).await;
        let prefix = f
            .session
            .store_registry()
            .calculate_object_store_prefix(f.dataset.uri(), f.dataset.initial_storage_options())
            .unwrap();
        let base = f.dataset.refs.base().clone();
        let inner = Arc::new(InMemory::new());
        let store = wrapper.wrap(&prefix, inner.clone() as Arc<dyn ObjectStore>);
        for (rel, memoized) in [("data/a.lance", true), ("_versions/3.manifest", false)] {
            let p = Path::from(format!("{}/{}", base.as_ref(), rel));
            inner.put(&p, PutPayload::from(body(16, 0))).await.unwrap();
            let r = Range::Bounded(2, 9);
            let first = answer(store.as_ref(), &p, &r).await;
            inner.delete(&p).await.unwrap();
            let second = answer(store.as_ref(), &p, &r).await;
            assert_eq!(first == second, memoized, "{rel}: first {first:?}, second {second:?}");
        }
    });
}
