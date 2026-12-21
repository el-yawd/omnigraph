//! Model-based test of `omnigraph_storage::StorageAdapter`.
//!
//! Each case is a target adapter, an initial base (read-through targets only) and a
//! sequence of operations. Every answer is compared with a key/value reference model
//! built from the doc comments of `StorageAdapter` in `crates/omnigraph-storage/src/lib.rs`.

use std::collections::{BTreeMap, BTreeSet};
use std::path::PathBuf;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, OnceLock};

use ephyra::{gens, Arbitrary};
use object_store::path::Path as ObjectPath;
use object_store::{ObjectStoreExt, PutPayload};
use omnigraph_storage::simulated_bucket::{BucketNames, Provider, SimulatedBucket};
use omnigraph_storage::{
    FrozenDirectory, ListDirBounds, ObjectStorageAdapter, StorageAdapter, StorageError,
    StorageIoScope,
};

// ---------- key space ----------

/// Directory names never equal file names, so a key is never a prefix of another key on
/// a path boundary (the local filesystem cannot hold `a` and `a/b` at once).
const DIRS: &[&str] = &["", "d0", "d0_log", "d1", "d1/s"];
const NAMES: &[&str] = &["f0", "f1.json", "f1_log"];
const SUFFIXES: &[&str] = &["", ".json", "_log", "f0", "zz"];

fn file_key(i: usize) -> String {
    let d = DIRS[(i / NAMES.len()) % DIRS.len()];
    let n = NAMES[i % NAMES.len()];
    if d.is_empty() { n.to_string() } else { format!("{d}/{n}") }
}
const N_FILES: usize = 15;

/// Prefixes: every directory, every file, and a directory that never holds anything.
fn prefix_key(i: usize) -> String {
    let all: Vec<String> = DIRS
        .iter()
        .map(|d| d.to_string())
        .chain((0..N_FILES).map(file_key))
        .chain(["d2".to_string()])
        .collect();
    all[i % all.len()].clone()
}

const VALUES: &[&str] = &["", "a", "b", "{\"v\":1}", "ünï", "a"];

#[derive(Clone, Debug, Arbitrary)]
enum Val {
    Pool(#[ephyra(gen = gens::int(0usize..=5))] usize),
    Text(#[ephyra(gen = gens::string_len(gens::char(), 0..=6))] String),
}
impl Val {
    fn text(&self) -> String {
        match self {
            Val::Pool(i) => VALUES[*i % VALUES.len()].to_string(),
            Val::Text(s) => s.clone(),
        }
    }
}

#[derive(Clone, Debug, Arbitrary)]
enum Op {
    Read(#[ephyra(gen = gens::int(0usize..=14))] usize),
    Write(#[ephyra(gen = gens::int(0usize..=14))] usize, Val),
    WriteBytes(
        #[ephyra(gen = gens::int(0usize..=14))] usize,
        #[ephyra(gen = gens::vec(gens::int(0u8..=255)).len(0..=5))] Vec<u8>,
    ),
    WriteIfAbsent(#[ephyra(gen = gens::int(0usize..=14))] usize, Val),
    ReadIfExists(#[ephyra(gen = gens::int(0usize..=14))] usize),
    ReadBounded(
        #[ephyra(gen = gens::int(0usize..=14))] usize,
        #[ephyra(gen = gens::int(0u64..=8))] u64,
    ),
    ReadBytesBounded(
        #[ephyra(gen = gens::int(0usize..=14))] usize,
        #[ephyra(gen = gens::int(0u64..=8))] u64,
    ),
    ReadVersioned(#[ephyra(gen = gens::int(0usize..=14))] usize),
    ReadVersionedBounded(
        #[ephyra(gen = gens::int(0usize..=14))] usize,
        #[ephyra(gen = gens::int(0u64..=8))] u64,
    ),
    /// The token is an index into the tokens seen so far (from the newest), or garbage.
    WriteIfMatch(
        #[ephyra(gen = gens::int(0usize..=14))] usize,
        Val,
        #[ephyra(gen = gens::int(0usize..=4))] usize,
    ),
    Exists(#[ephyra(gen = gens::int(0usize..=20))] usize),
    Delete(#[ephyra(gen = gens::int(0usize..=14))] usize),
    DeletePrefix(#[ephyra(gen = gens::int(0usize..=20))] usize),
    Rename(
        #[ephyra(gen = gens::int(0usize..=14))] usize,
        #[ephyra(gen = gens::int(0usize..=14))] usize,
    ),
    ListDir(#[ephyra(gen = gens::int(0usize..=20))] usize),
    ListDirBounded(
        #[ephyra(gen = gens::int(0usize..=20))] usize,
        #[ephyra(gen = gens::int(0usize..=4))] usize,
        #[ephyra(gen = gens::int(0usize..=4))] usize,
        #[ephyra(gen = gens::int(0usize..=6))] usize,
        #[ephyra(gen = gens::int(0u64..=400))] u64,
    ),
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Arbitrary)]
enum Target {
    Local,
    Memory,
    LocalReadThrough,
    MemoryReadThrough,
    S3,
    Gcs,
    S3ReadThrough,
    LocalScoped,
    S3Scoped,
    LocalReadThroughScoped,
    S3ReadThroughScoped,
}

#[derive(Clone, Debug, Arbitrary)]
struct Case {
    target: Target,
    /// Initial base objects for read-through targets: (file index, contents).
    #[ephyra(gen = gens::vec((gens::int(0usize..=14), gens::int(0usize..=5))).len(0..=6))]
    base: Vec<(usize, usize)>,
    #[ephyra(gen = gens::vec(ephyra::any::<Op>()).len(1..=30))]
    ops: Vec<Op>,
}

// ---------- model ----------

#[derive(Clone, Debug)]
struct Obj {
    bytes: Vec<u8>,
    version: u64,
}

#[derive(Clone, Debug)]
struct Token {
    real: String,
    key: String,
    content: Vec<u8>,
    version: u64,
}

#[derive(Default)]
struct Model {
    objs: BTreeMap<String, Obj>,
    next_version: u64,
}

impl Model {
    fn put(&mut self, k: &str, bytes: Vec<u8>) -> u64 {
        self.next_version += 1;
        let v = self.next_version;
        self.objs.insert(k.to_string(), Obj { bytes, version: v });
        v
    }
    fn under(p: &str, k: &str) -> bool {
        p.is_empty() || k == p || k.starts_with(&format!("{p}/"))
    }
    fn exists(&self, p: &str) -> bool {
        self.objs.keys().any(|k| Self::under(p, k))
    }
    /// Objects strictly below directory `d`, as paths relative to it.
    fn below(&self, d: &str) -> Vec<String> {
        self.objs
            .keys()
            .filter_map(|k| {
                if d.is_empty() {
                    Some(k.clone())
                } else {
                    k.strip_prefix(&format!("{d}/")).map(str::to_string)
                }
            })
            .collect()
    }
}

// ---------- harness ----------

fn rt() -> &'static tokio::runtime::Runtime {
    static RT: OnceLock<tokio::runtime::Runtime> = OnceLock::new();
    RT.get_or_init(|| {
        tokio::runtime::Builder::new_multi_thread()
            .worker_threads(2)
            .enable_all()
            .build()
            .unwrap()
    })
}

fn scratch_dir() -> PathBuf {
    static N: AtomicU64 = AtomicU64::new(0);
    let base = std::env::var_os("EPHYRA_SCRATCH")
        .map(PathBuf::from)
        .unwrap_or_else(|| std::env::temp_dir().join("omnigraph-ephyra"));
    let p = base.join(format!(
        "{}-{}",
        std::process::id(),
        N.fetch_add(1, Ordering::Relaxed)
    ));
    std::fs::create_dir_all(&p).unwrap();
    p
}

struct Env {
    adapter: Arc<dyn StorageAdapter>,
    /// URI of the root, without a trailing slash.
    root: String,
    /// The local filesystem's documented token: the content hash.
    content_hash_tokens: bool,
    /// Keys the frozen base held at open (read-through targets).
    base_keys: BTreeSet<String>,
    target: Target,
    base_uri: Option<String>,
    dir: Option<PathBuf>,
    _bucket: Option<BucketNames>,
    scope: Option<StorageIoScope>,
}

impl Env {
    fn uri(&self, k: &str) -> String {
        if k.is_empty() { self.root.clone() } else { format!("{}/{}", self.root, k) }
    }
    /// Documented on `write_text_if_absent`: on a client that retries internally a
    /// conflict is read back, and equal bytes count as this call's own write.
    fn repeating(&self) -> bool {
        // A scope's client is single-attempt, so its conflicts are final.
        matches!(self.target, Target::S3 | Target::Gcs | Target::S3ReadThrough)
    }
    fn read_through(&self) -> bool {
        matches!(
            self.target,
            Target::LocalReadThrough
                | Target::MemoryReadThrough
                | Target::S3ReadThrough
                | Target::LocalReadThroughScoped
                | Target::S3ReadThroughScoped
        )
    }
}
impl Drop for Env {
    fn drop(&mut self) {
        if let Some(d) = &self.dir {
            let _ = std::fs::remove_dir_all(d);
        }
    }
}

fn unique_bucket() -> String {
    static N: AtomicU64 = AtomicU64::new(0);
    format!("ephyra-{}-{}", std::process::id(), N.fetch_add(1, Ordering::Relaxed))
}

async fn build(case: &Case, model: &mut Model) -> Env {
    let base: BTreeMap<String, String> = case
        .base
        .iter()
        .map(|(f, v)| (file_key(*f), VALUES[*v % VALUES.len()].to_string()))
        .collect();
    let mut env = Env {
        adapter: Arc::new(ObjectStorageAdapter::in_memory()),
        root: "mem/root".to_string(),
        content_hash_tokens: false,
        base_keys: BTreeSet::new(),
        target: case.target,
        base_uri: None,
        dir: None,
        _bucket: None,
        scope: None,
    };
    let read_through = env.read_through();
    if read_through {
        for (k, v) in &base {
            model.put(k, v.as_bytes().to_vec());
            env.base_keys.insert(k.clone());
        }
    }
    let scoped = matches!(
        case.target,
        Target::LocalScoped | Target::S3Scoped | Target::LocalReadThroughScoped | Target::S3ReadThroughScoped
    );
    let scope = StorageIoScope::new();
    if scoped {
        env.scope = Some(scope.clone());
    }
    let plain = match case.target {
        Target::LocalScoped => Target::Local,
        Target::S3Scoped => Target::S3,
        Target::LocalReadThroughScoped => Target::LocalReadThrough,
        Target::S3ReadThroughScoped => Target::S3ReadThrough,
        t => t,
    };
    match plain {
        Target::Memory => {}
        Target::Local => {
            let dir = scratch_dir();
            env.root = dir.join("root").to_str().unwrap().to_string();
            env.adapter = Arc::new(if scoped {
                ObjectStorageAdapter::local_scoped(scope.clone())
            } else {
                ObjectStorageAdapter::local()
            });
            env.content_hash_tokens = true;
            env.dir = Some(dir);
        }
        Target::LocalReadThrough | Target::MemoryReadThrough => {
            let dir = scratch_dir();
            let base_dir = dir.join("base");
            std::fs::create_dir_all(&base_dir).unwrap();
            for (k, v) in &base {
                let p = base_dir.join(k);
                std::fs::create_dir_all(p.parent().unwrap()).unwrap();
                std::fs::write(&p, v).unwrap();
            }
            if plain == Target::LocalReadThrough {
                let root = dir.join("root").to_str().unwrap().to_string();
                let base_uri = base_dir.to_str().unwrap().to_string();
                env.adapter = Arc::new(if scoped {
                    ObjectStorageAdapter::durable_read_through_scoped(&base_uri, &root, scope.clone())
                        .await
                        .expect("open scoped durable read-through")
                } else {
                    ObjectStorageAdapter::durable_read_through(&base_uri, &root)
                        .await
                        .expect("open durable read-through")
                });
                env.root = root;
                env.base_uri = Some(base_uri);
                env.content_hash_tokens = true;
            } else {
                let frozen = FrozenDirectory::open(&base_dir).await.expect("frozen dir");
                env.adapter =
                    Arc::new(ObjectStorageAdapter::read_through(frozen, ObjectPath::from("mem/root")));
            }
            env.dir = Some(dir);
        }
        Target::LocalScoped | Target::S3Scoped | Target::LocalReadThroughScoped | Target::S3ReadThroughScoped => {
            unreachable!("mapped to the plain target")
        }
        Target::S3 | Target::Gcs | Target::S3ReadThrough => {
            let provider = if plain == Target::Gcs { Provider::Gcs } else { Provider::S3 };
            let bucket = SimulatedBucket::new(provider);
            let name = unique_bucket();
            env._bucket = Some(bucket.answer_to(&[name.as_str()]).unwrap());
            let scheme = provider.scheme();
            env.root = format!("{scheme}://{name}/graph/root");
            env.adapter = Arc::new(match plain {
                Target::S3 if scoped => ObjectStorageAdapter::s3_from_root_uri_scoped(&env.root, scope.clone())
                    .expect("scoped s3 adapter"),
                Target::S3 => ObjectStorageAdapter::s3_from_root_uri(&env.root).expect("s3 adapter"),
                Target::Gcs => ObjectStorageAdapter::gcs_from_root_uri(&env.root).expect("gcs adapter"),
                _ => {
                    for (k, v) in &base {
                        bucket
                            .put(&ObjectPath::from(format!("graph/base/{k}")), PutPayload::from(v.clone().into_bytes()))
                            .await
                            .unwrap();
                    }
                    let base_uri = format!("{scheme}://{name}/graph/base");
                    let a = if scoped {
                        ObjectStorageAdapter::durable_read_through_scoped(&base_uri, &env.root, scope.clone())
                            .await
                            .expect("open scoped s3 read-through")
                    } else {
                        ObjectStorageAdapter::durable_read_through(&base_uri, &env.root)
                            .await
                            .expect("open s3 read-through")
                    };
                    env.base_uri = Some(base_uri);
                    a
                }
            });
        }
    }
    env
}

fn is_not_found(e: &StorageError) -> bool {
    format!("{e:?}").contains("NotFound") || format!("{e}").to_lowercase().contains("not found")
}

fn opname_is_range_get(op: &Op) -> bool {
    matches!(op, Op::ReadBounded(..) | Op::ReadBytesBounded(..))
}

fn sorted(mut v: Vec<String>) -> Vec<String> {
    v.sort();
    v
}

async fn full_state_matches(env: &Env, model: &Model, step: &str) {
    for i in 0..N_FILES {
        let k = file_key(i);
        let got = match env.adapter.read_bytes_if_exists_bounded(&env.uri(&k), 1 << 20).await {
            Ok(got) => got,
            // Known bug K1: a bounded read of an empty object fails. Read it unbounded.
            Err(e) if skip_known() && format!("{e}").contains("range") => env
                .adapter
                .read_text_if_exists(&env.uri(&k))
                .await
                .unwrap_or_else(|e| panic!("{step}: full-state read of {k} failed: {e}"))
                .map(String::into_bytes),
            Err(e) => panic!("{step}: full-state read of {k} failed: {e}"),
        };
        let want = model.objs.get(&k).map(|o| o.bytes.clone());
        assert_eq!(got, want, "{step}: state of {k}");
    }
}

/// Known bugs, skipped by default so the search can go past them; `OG_KNOWN_BUGS=check`
/// asserts them instead. Each has a plain reproducing test in `tests/repro_storage.rs`.
fn skip_known() -> bool {
    std::env::var("OG_KNOWN_BUGS").map_or(true, |v| v != "check")
}

async fn run_case(case: Case) {
    let mut model = Model::default();
    let env = build(&case, &mut model).await;
    let a = env.adapter.clone();
    let mut tokens: Vec<Token> = Vec::new();

    for (step, op) in case.ops.iter().enumerate() {
        let at = format!("step {step} {op:?}");
        match op {
            Op::Read(f) => {
                let k = file_key(*f);
                let got = a.read_text(&env.uri(&k)).await;
                match model.objs.get(&k) {
                    None => {
                        let e = got.expect_err(&format!("{at}: read of absent key succeeded"));
                        assert!(is_not_found(&e), "{at}: absent read not NotFound: {e:?}");
                    }
                    Some(o) => match String::from_utf8(o.bytes.clone()) {
                        Ok(s) => assert_eq!(got.expect(&at), s, "{at}"),
                        Err(_) => assert!(got.is_err(), "{at}: non-UTF-8 read as text"),
                    },
                }
            }
            Op::ReadIfExists(f) => {
                let k = file_key(*f);
                let got = a.read_text_if_exists(&env.uri(&k)).await;
                match model.objs.get(&k) {
                    None => assert_eq!(got.expect(&at), None, "{at}"),
                    Some(o) => match String::from_utf8(o.bytes.clone()) {
                        Ok(s) => assert_eq!(got.expect(&at), Some(s), "{at}"),
                        Err(_) => assert!(got.is_err(), "{at}: non-UTF-8 read as text"),
                    },
                }
            }
            Op::ReadBounded(f, max) => {
                let k = file_key(*f);
                if skip_known() && opname_is_range_get(op) && model.objs.get(&k).is_some_and(|o| o.bytes.is_empty()) {
                    continue; // K1
                }
                let got = a.read_text_if_exists_bounded(&env.uri(&k), *max).await;
                match model.objs.get(&k) {
                    None => assert_eq!(got.expect(&at), None, "{at}"),
                    Some(o) if o.bytes.len() as u64 > *max => assert!(
                        matches!(got, Err(StorageError::ResourceLimit { .. })),
                        "{at}: over-limit object: {got:?}"
                    ),
                    Some(o) => match String::from_utf8(o.bytes.clone()) {
                        Ok(s) => assert_eq!(got.expect(&at), Some(s), "{at}"),
                        Err(_) => assert!(got.is_err(), "{at}"),
                    },
                }
            }
            Op::ReadBytesBounded(f, max) => {
                let k = file_key(*f);
                if skip_known() && opname_is_range_get(op) && model.objs.get(&k).is_some_and(|o| o.bytes.is_empty()) {
                    continue; // K1
                }
                let got = a.read_bytes_if_exists_bounded(&env.uri(&k), *max).await;
                match model.objs.get(&k) {
                    None => assert_eq!(got.expect(&at), None, "{at}"),
                    Some(o) if o.bytes.len() as u64 > *max => assert!(
                        matches!(got, Err(StorageError::ResourceLimit { .. })),
                        "{at}: over-limit object: {got:?}"
                    ),
                    Some(o) => assert_eq!(got.expect(&at), Some(o.bytes.clone()), "{at}"),
                }
            }
            Op::Write(f, v) => {
                let k = file_key(*f);
                let v = v.text();
                a.write_text(&env.uri(&k), &v).await.expect(&at);
                model.put(&k, v.into_bytes());
            }
            Op::WriteBytes(f, b) => {
                let k = file_key(*f);
                a.write_bytes(&env.uri(&k), b).await.expect(&at);
                model.put(&k, b.clone());
            }
            Op::WriteIfAbsent(f, v) => {
                let k = file_key(*f);
                let v = v.text();
                let got = a.write_text_if_absent(&env.uri(&k), &v).await.expect(&at);
                let want = !model.objs.contains_key(&k);
                if env.repeating() && model.objs.get(&k).is_some_and(|o| o.bytes == v.as_bytes()) {
                    continue; // either answer is documented; nothing changes
                }
                assert_eq!(got, want, "{at}: write_text_if_absent");
                if want {
                    model.put(&k, v.into_bytes());
                }
            }
            Op::ReadVersioned(f) => {
                let k = file_key(*f);
                let got = a.read_text_versioned(&env.uri(&k)).await;
                match model.objs.get(&k).cloned() {
                    None => assert!(got.is_err(), "{at}: versioned read of absent key: {got:?}"),
                    Some(o) => match String::from_utf8(o.bytes.clone()) {
                        Ok(s) => {
                            let (text, tok) = got.expect(&at);
                            assert_eq!(text, s, "{at}");
                            tokens.push(Token { real: tok, key: k, content: o.bytes, version: o.version });
                        }
                        Err(_) => assert!(got.is_err(), "{at}"),
                    },
                }
            }
            Op::ReadVersionedBounded(f, max) => {
                let k = file_key(*f);
                if skip_known() && opname_is_range_get(op) && model.objs.get(&k).is_some_and(|o| o.bytes.is_empty()) {
                    continue; // K1
                }
                let got = a.read_text_versioned_if_exists_bounded(&env.uri(&k), *max).await;
                match model.objs.get(&k).cloned() {
                    None => assert!(matches!(got, Ok(None)), "{at}: {got:?}"),
                    Some(o) if o.bytes.len() as u64 > *max => assert!(
                        matches!(got, Err(StorageError::ResourceLimit { .. })),
                        "{at}: over-limit object: {got:?}"
                    ),
                    Some(o) => match String::from_utf8(o.bytes.clone()) {
                        Ok(s) => {
                            let (text, tok) = got.expect(&at).expect(&at);
                            assert_eq!(text, s, "{at}");
                            tokens.push(Token { real: tok, key: k, content: o.bytes, version: o.version });
                        }
                        Err(_) => assert!(got.is_err(), "{at}"),
                    },
                }
            }
            Op::WriteIfMatch(f, v, t) => {
                let k = file_key(*f);
                let v = v.text();
                let tok = if *t < tokens.len() { Some(tokens[tokens.len() - 1 - *t].clone()) } else { None };
                let real = tok.as_ref().map(|t| t.real.clone()).unwrap_or_else(|| "not-a-token".into());
                let got = a.write_text_if_match(&env.uri(&k), &v, &real).await.expect(&at);
                let accepts = match (model.objs.get(&k), &tok) {
                    (None, _) | (_, None) => false,
                    (Some(o), Some(t)) => {
                        if env.content_hash_tokens {
                            o.bytes == t.content
                        } else {
                            o.version == t.version && t.key == k
                        }
                    }
                };
                let same_bytes = model.objs.get(&k).is_some_and(|o| o.bytes == v.as_bytes());
                if env.repeating() && same_bytes && !accepts {
                    // Documented read-back: equal bytes are taken as this call's write.
                    if let Some(real) = got {
                        let o = model.objs[&k].clone();
                        tokens.push(Token { real, key: k, content: o.bytes, version: o.version });
                    }
                    continue;
                }
                assert_eq!(got.is_some(), accepts, "{at}: write_text_if_match acceptance (token {tok:?})");
                if let Some(new_tok) = got {
                    let ver = model.put(&k, v.clone().into_bytes());
                    tokens.push(Token { real: new_tok, key: k, content: v.into_bytes(), version: ver });
                }
            }
            Op::Exists(p) => {
                let k = prefix_key(*p);
                let got = a.exists(&env.uri(&k)).await.expect(&at);
                assert_eq!(got, model.exists(&k), "{at}: exists({k:?})");
            }
            Op::Delete(f) => {
                let k = file_key(*f);
                a.delete(&env.uri(&k)).await.expect(&at);
                model.objs.remove(&k);
            }
            Op::DeletePrefix(p) => {
                let k = prefix_key(*p);
                if skip_known() && model.objs.contains_key(&k) {
                    continue; // K2: delete_prefix naming one object
                }
                a.delete_prefix(&env.uri(&k)).await.expect(&at);
                model.objs.retain(|key, _| !Model::under(&k, key));
            }
            Op::Rename(from, to) => {
                let (from, to) = (file_key(*from), file_key(*to));
                if skip_known() && from == to {
                    continue; // K3: a rename onto itself
                }
                if skip_known() && env.scope.is_some() && env.read_through() && env.base_keys.contains(&from) {
                    continue; // K4: the refusal leaves the scope uncertain
                }
                let got = a.rename_text(&env.uri(&from), &env.uri(&to)).await;
                // Documented: "Read-through mounts refuse to rename base files."
                if env.read_through() && env.base_keys.contains(&from) {
                    assert!(got.is_err(), "{at}: rename of a base file succeeded");
                    continue;
                }
                match model.objs.get(&from).cloned() {
                    None => assert!(got.is_err(), "{at}: rename of absent source succeeded"),
                    Some(o) => {
                        got.expect(&at);
                        model.objs.remove(&from);
                        model.put(&to, o.bytes);
                    }
                }
            }
            Op::ListDir(p) => {
                let d = prefix_key(*p);
                let anchor = env.uri(&d);
                let got = sorted(a.list_dir(&anchor).await.expect(&at));
                let want = sorted(
                    model
                        .below(&d)
                        .into_iter()
                        .filter(|r| !r.contains('/'))
                        .map(|r| format!("{anchor}/{r}"))
                        .collect(),
                );
                assert_eq!(got, want, "{at}: list_dir({d:?})");
            }
            Op::ListDirBounded(p, sfx, max_m, max_i, max_u) => {
                let d = prefix_key(*p);
                let sfx = SUFFIXES[*sfx % SUFFIXES.len()];
                let anchor = env.uri(&d);
                let bounds = ListDirBounds {
                    max_matching_entries: *max_m,
                    max_irrelevant_entries: *max_i,
                    max_uri_bytes: *max_u,
                };
                let got = a.list_dir_bounded(&anchor, sfx, bounds).await;
                let below = model.below(&d);
                let matching: Vec<String> = below
                    .iter()
                    .filter(|r| !r.contains('/') && r.ends_with(sfx))
                    .map(|r| format!("{anchor}/{r}"))
                    .collect();
                let irrelevant = below.len() - matching.len();
                let bytes: u64 = below.iter().map(|r| (anchor.len() + 1 + r.len()) as u64).sum();
                let over = matching.len() > *max_m || irrelevant > *max_i || bytes > *max_u;
                match got {
                    Ok(list) => {
                        assert!(!over, "{at}: bounded list succeeded over a limit (m={} i={irrelevant} b={bytes})", matching.len());
                        assert_eq!(sorted(list), sorted(matching), "{at}");
                    }
                    Err(StorageError::ResourceLimit { .. }) => {
                        assert!(over, "{at}: bounded list refused within limits (m={} i={irrelevant} b={bytes})", matching.len())
                    }
                    Err(e) => panic!("{at}: bounded list failed: {e:?}"),
                }
            }
        }
    }
    full_state_matches(&env, &model, "after sequence").await;
    if let Some(scope) = &env.scope {
        // No request lost its answer, so every mutation settled.
        assert!(!scope.is_uncertain(), "scope uncertain after a fault-free sequence");
        assert_eq!(scope.unsettled_keys(), 0, "unsettled keys after a fault-free sequence");
        assert_eq!(scope.pending(), 0, "pending requests after the sequence");
    }

    // "A later adapter over the same root finds the same graph."
    if let (true, Some(base_uri)) = (env.read_through(), env.base_uri.clone()) {
        let reopened = ObjectStorageAdapter::durable_read_through(&base_uri, &env.root)
            .await
            .expect("reopen durable read-through");
        let probe = Env {
            adapter: Arc::new(reopened),
            root: env.root.clone(),
            content_hash_tokens: env.content_hash_tokens,
            base_keys: env.base_keys.clone(),
            target: env.target,
            base_uri: None,
            dir: None,
            _bucket: None,
            scope: None,
        };
        full_state_matches(&probe, &model, "after reopen").await;
        for p in 0..21 {
            let k = prefix_key(p);
            let got = probe.adapter.exists(&probe.uri(&k)).await.expect("exists after reopen");
            assert_eq!(got, model.exists(&k), "after reopen: exists({k:?})");
        }
    }
}

#[ephyra::test(tests = 2000)]
fn storage_adapters_match_the_model(case: Case) {
    rt().block_on(run_case(case));
}
