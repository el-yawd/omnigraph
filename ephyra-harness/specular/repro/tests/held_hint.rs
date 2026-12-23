//! S1: the head a process holds on record for `main` is revived after it was withdrawn.
//!
//! A server that claimed `main` answers reads of `main` with no probe while the holder registry
//! records its last publication (`WriterEpochHolders.landed`). A failed or unanswered publish
//! withdraws that record, so that reads probe again. A `branch delete` publishes its retired row on
//! `main` too, and takes neither `main`'s branch gate nor the exclusive schema gate, so it overlaps
//! writes to `main` in one process. If its own publication settles after a later one was withdrawn,
//! it puts its older version back on record, and reads stop probing below the durable head.
//!
//! Every fault comes from the engine's own `failpoints` seams; the engine is not modified.

use std::sync::Arc;
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::Duration;

use omnigraph::db::{Omnigraph, ReadTarget};
use omnigraph::{session::Session, settings::SessionSettings};
use omnigraph::seams::{Behavior, Decide, Decision, Effect, FailScenario, catalog};

const SCHEMA: &str = "node Person {\n    name: String @key\n}\n";
const GQ: &str = r#"
query add($name: String) { insert Person { name: $name } }
query people() { match { $p: Person } return { $p.name } order { $p.name asc } }
"#;

/// Fires `Fail` on the listed crossings, counted from 1.
struct FailAt(AtomicU64, &'static [u64]);
impl Behavior for FailAt {}
impl Decide for FailAt {
    fn decide(&self, _: &'static str) -> Decision {
        let n = self.0.fetch_add(1, Ordering::SeqCst) + 1;
        if self.1.contains(&n) { Decision::Fire(Effect::Fail) } else { Decision::Pass }
    }
}
fn fail_at(crossings: &'static [u64]) -> Arc<dyn Decide> {
    Arc::new(FailAt(AtomicU64::new(0), crossings))
}

/// Parks the first crossing until released, fails the crossings listed.
#[derive(Default)]
struct ParkFirst {
    seen: AtomicU64,
    released: AtomicU64,
    fail: &'static [u64],
}
impl Behavior for ParkFirst {
    fn uninstalling(&self) {
        self.released.store(1, Ordering::SeqCst);
    }
}
impl Decide for ParkFirst {
    fn decide(&self, _: &'static str) -> Decision {
        let n = self.seen.fetch_add(1, Ordering::SeqCst) + 1;
        if n == 1 {
            while self.released.load(Ordering::SeqCst) == 0 {
                std::thread::sleep(Duration::from_millis(2));
            }
        }
        if self.fail.contains(&n) { Decision::Fire(Effect::Fail) } else { Decision::Pass }
    }
}
impl ParkFirst {
    async fn reached(&self) {
        for _ in 0..4000 {
            if self.seen.load(Ordering::SeqCst) > 0 {
                return;
            }
            tokio::time::sleep(Duration::from_millis(5)).await;
        }
        panic!("the delete never reached its read-back");
    }
    fn release(&self) {
        self.released.store(1, Ordering::SeqCst);
    }
}

fn session(db: &Arc<Omnigraph>) -> Session {
    Session::from_defaults(Arc::clone(db), SessionSettings::default())
}

async fn insert(db: &Arc<Omnigraph>, name: &str) -> Result<(), String> {
    let params = [("name".to_string(), omnigraph_compiler::Literal::String(name.into()))];
    session(db)
        .mutate("main", GQ, "add", &params.into_iter().collect())
        .await
        .map(|_| ())
        .map_err(|e| e.to_string())
}

async fn people(db: &Arc<Omnigraph>) -> String {
    session(db)
        .query(ReadTarget::branch("main"), GQ, "people", &Default::default())
        .await
        .unwrap()
        .to_rust_json()
        .unwrap()
        .to_string()
}

async fn claimed_graph(uri: &str) -> Arc<Omnigraph> {
    let db = Arc::new(Omnigraph::init(uri, SCHEMA).await.unwrap());
    insert(&db, "alice").await.unwrap();
    db.branch_create("feature").await.unwrap();
    // As a serving cluster admission does before it opens the graph to writes.
    db.claim_branch_writer("main").await.unwrap();
    db
}

/// One handle, as a server has. The write's outcome is unknown, and it landed; the caller settles
/// it by reading, as contract E4 says. The server's reads keep answering from before the write.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_read_settling_an_unknown_write_sees_the_durable_head() {
    let _scenario = FailScenario::setup();
    let dir = tempfile::tempdir().unwrap();
    let uri = dir.path().to_str().unwrap().to_string();
    let db = claimed_graph(&uri).await;

    // Publications after this point: 1 tombstone, 2 retired row, 3 the write.
    let _acks = catalog::PUBLISH_POST_MERGE_PRE_ACK.install(fail_at(&[2, 3]));
    let park = Arc::new(ParkFirst { fail: &[2], ..Default::default() });
    let _reads = catalog::PUBLISH_READ_BACK.install(park.clone());

    let deleter = Arc::clone(&db);
    let delete = tokio::spawn(async move { deleter.branch_delete("feature").await });
    park.reached().await; // the retired row is durable on main; its answer is not back yet

    let unknown = insert(&db, "bob").await.expect_err("the write's answer was lost");
    eprintln!("write: {unknown}");
    assert!(unknown.contains("in doubt"), "{unknown}");
    // No read of `main` runs here: one would probe and install the newer head, and this handle
    // would then be safe. The caller's settling read comes after the delete's answer.

    park.release();
    delete.await.unwrap().expect("the delete read its row back");

    let other = Arc::new(Omnigraph::open(&uri).await.unwrap());
    let durable = people(&other).await;
    let served = [people(&db).await, people(&db).await];
    eprintln!("durable head: {durable}\nserver reads after the delete: {served:?}");
    assert!(durable.contains("bob"), "the write landed");
    assert_eq!(served, [durable.clone(), durable], "read:2: the server's reads miss the head");
}

/// Two handles of one process. The write is ACKNOWLEDGED; a later write fails before it sends
/// anything, which withdraws the record; then the delete settles. No answer of the write is lost.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn an_acknowledged_write_is_seen_by_every_handle_of_its_process() {
    let _scenario = FailScenario::setup();
    let dir = tempfile::tempdir().unwrap();
    let uri = dir.path().to_str().unwrap().to_string();
    let db = claimed_graph(&uri).await;
    let reader = Arc::new(Omnigraph::open(&uri).await.unwrap());

    let _acks = catalog::PUBLISH_POST_MERGE_PRE_ACK.install(fail_at(&[2]));
    let park = Arc::new(ParkFirst::default());
    let _reads = catalog::PUBLISH_READ_BACK.install(park.clone());
    let deleter = Arc::clone(&db);
    let delete = tokio::spawn(async move { deleter.branch_delete("feature").await });
    park.reached().await;

    eprintln!("reader, at the retired row: {}", people(&reader).await);
    insert(&db, "bob").await.expect("acknowledged");
    {
        let _fail = catalog::PUBLISH_PRE_MERGE.fail_always();
        eprintln!("second write: {}", insert(&db, "carol").await.unwrap_err());
    }
    park.release();
    delete.await.unwrap().unwrap();

    let read = people(&reader).await;
    eprintln!("reader, after bob was acknowledged and the delete settled: {read}");
    assert!(read.contains("bob"), "read:2: an acknowledged write is missing from a later read");
}

/// Control: the same faults, with the delete answered before the write starts.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn control_the_delete_settles_before_the_write() {
    let _scenario = FailScenario::setup();
    let dir = tempfile::tempdir().unwrap();
    let uri = dir.path().to_str().unwrap().to_string();
    let db = claimed_graph(&uri).await;
    db.branch_delete("feature").await.unwrap();
    let _acks = catalog::PUBLISH_POST_MERGE_PRE_ACK.install(fail_at(&[1]));
    let _reads = catalog::PUBLISH_READ_BACK.install(fail_at(&[1]));
    let unknown = insert(&db, "bob").await.unwrap_err();
    assert!(unknown.contains("in doubt"), "{unknown}");
    assert!(people(&db).await.contains("bob"), "the withdrawn record makes the read probe");
}

/// S2: no fault. While a write's version is durable and its answer is on the way, `commit list` on
/// one handle shows the commit, and then a read on that same handle answers from before it.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_read_never_goes_back_behind_a_commit_already_shown() {
    let _scenario = FailScenario::setup();
    let dir = tempfile::tempdir().unwrap();
    let uri = dir.path().to_str().unwrap().to_string();
    let db = claimed_graph(&uri).await;
    let head = || async { db.list_commits(None).await.unwrap()[0].graph_commit_id.clone() };
    let before = head().await;

    let park = Arc::new(ParkFirst::default());
    let _acks = catalog::PUBLISH_POST_MERGE_PRE_ACK.install(park.clone());
    let writer = Arc::clone(&db);
    let write = tokio::spawn(async move { insert(&writer, "bob").await });
    park.reached().await;

    let listed = head().await;
    let served = people(&db).await;
    let listed_again = head().await;
    park.release();
    write.await.unwrap().unwrap();
    let settled = people(&db).await;
    eprintln!("commit list: {before} -> {listed}\nread after that list: {served}\nread after the answer: {settled}");
    assert!(listed != before && listed_again == listed, "the commit was listed");
    assert!(settled.contains("bob"));
    assert!(served.contains("bob"), "read:2: the read went back behind a listed commit");
}

/// Parks the listed crossings, each until it is released by number. Fails nothing.
struct ParkAt {
    seen: AtomicU64,
    parked: &'static [u64],
    released: [std::sync::atomic::AtomicBool; 16],
}
impl ParkAt {
    fn new(parked: &'static [u64]) -> Arc<Self> {
        Arc::new(Self { seen: AtomicU64::new(0), parked, released: Default::default() })
    }
    fn release(&self, crossing: u64) {
        self.released[crossing as usize].store(true, Ordering::SeqCst);
    }
    async fn reached(&self, crossing: u64) {
        for _ in 0..4000 {
            if self.seen.load(Ordering::SeqCst) >= crossing {
                return;
            }
            tokio::time::sleep(Duration::from_millis(5)).await;
        }
        panic!("crossing {crossing} was never reached");
    }
}
impl Behavior for ParkAt {
    fn uninstalling(&self) {
        self.released.iter().for_each(|r| r.store(true, Ordering::SeqCst));
    }
}
impl Decide for ParkAt {
    fn decide(&self, _: &'static str) -> Decision {
        let n = self.seen.fetch_add(1, Ordering::SeqCst) + 1;
        if self.parked.contains(&n) {
            while !self.released[n as usize].load(Ordering::SeqCst) {
                std::thread::sleep(Duration::from_millis(2));
            }
        }
        Decision::Pass
    }
}

/// No failure at all, only slow answers: two branch deletes overlap one acknowledged write, and
/// another handle of the same process misses the write.
#[tokio::test(flavor = "multi_thread", worker_threads = 6)]
async fn overlapping_deletes_do_not_hide_an_acknowledged_write() {
    let _scenario = FailScenario::setup();
    let dir = tempfile::tempdir().unwrap();
    let uri = dir.path().to_str().unwrap().to_string();
    let db = claimed_graph(&uri).await;
    db.branch_create("second").await.unwrap();
    db.claim_branch_writer("main").await.unwrap();
    let reader = Arc::new(Omnigraph::open(&uri).await.unwrap());

    // 1 first's tombstone, 2 its retired row, 3 the write, 4 second's tombstone, 5 its row.
    let acks = ParkAt::new(&[2, 5]);
    let _acks = catalog::PUBLISH_POST_MERGE_PRE_ACK.install(acks.clone());
    let handle = Arc::clone(&db);
    let first = tokio::spawn(async move { handle.branch_delete("feature").await });
    acks.reached(2).await;
    eprintln!("reader, at the first retired row: {}", people(&reader).await);
    insert(&db, "bob").await.expect("acknowledged");
    let handle = Arc::clone(&db);
    let second = tokio::spawn(async move { handle.branch_delete("second").await });
    acks.reached(5).await;
    acks.release(2);
    first.await.unwrap().unwrap();

    let read = people(&reader).await;
    acks.release(5);
    second.await.unwrap().unwrap();
    let healed = people(&reader).await;
    eprintln!("reader, after bob was acknowledged: {read}\nreader, after both deletes: {healed}");
    assert!(healed.contains("bob"));
    assert!(read.contains("bob"), "read:2: an acknowledged write is missing from a later read");
}
