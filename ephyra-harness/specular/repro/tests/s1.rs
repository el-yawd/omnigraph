//! S1, minimal: a slow branch delete hides an acknowledged write from another handle's reads.
//! Issue: ../../../issues/S1-slow-branch-delete-hides-acknowledged-write.md

use std::sync::Arc;

use omnigraph::db::{Omnigraph, ReadTarget};
use omnigraph::seams::{FailScenario, catalog};
use omnigraph::{session::Session, settings::SessionSettings};

const SCHEMA: &str = "node Person { name: String @key }";
const GQ: &str = r#"
query add_bob() { insert Person { name: "bob" } }
query add_carol() { insert Person { name: "carol" } }
query people() { match { $p: Person } return { $p.name } }
"#;

fn session(db: &Arc<Omnigraph>) -> Session {
    Session::from_defaults(Arc::clone(db), SessionSettings::default())
}

async fn people(db: &Arc<Omnigraph>) -> String {
    let rows = session(db)
        .query(ReadTarget::branch("main"), GQ, "people", &Default::default())
        .await
        .unwrap();
    rows.to_rust_json().unwrap().to_string()
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_slow_branch_delete_does_not_hide_an_acknowledged_write() {
    let _scenario = FailScenario::setup();
    let dir = tempfile::tempdir().unwrap();
    let uri = dir.path().to_str().unwrap();
    let db = Arc::new(Omnigraph::init(uri, SCHEMA).await.unwrap());
    db.branch_create("feature").await.unwrap();
    db.claim_branch_writer("main").await.unwrap(); // as a server does at startup
    let reader = Arc::new(Omnigraph::open(uri).await.unwrap());

    // 1. The delete's retired row is durable on `main`; its answer is held back.
    let (_tombstone_guard, tombstone) = catalog::BRANCH_DELETE_POST_TOMBSTONE.hold();
    let deleter = Arc::clone(&db);
    let delete = tokio::spawn(async move { deleter.branch_delete("feature").await });
    tokio::task::block_in_place(|| tombstone.wait_until_reached());
    let (_row_guard, retired_row) = catalog::PUBLISH_POST_MERGE_PRE_ACK.hold();
    tombstone.release();
    tokio::task::block_in_place(|| retired_row.wait_until_reached());

    // 2. The other handle reads, so its view is at the retired row.
    people(&reader).await;

    // 3. A write is acknowledged.
    session(&db).mutate("main", GQ, "add_bob", &Default::default()).await.unwrap();

    // 4. The next write fails before it sends anything.
    let failing = catalog::PUBLISH_PRE_MERGE.fail_always();
    session(&db).mutate("main", GQ, "add_carol", &Default::default()).await.unwrap_err();
    drop(failing);

    // 5. The delete's answer arrives.
    retired_row.release();
    delete.await.unwrap().unwrap();
    assert!(!retired_row.timed_out());

    let read = people(&reader).await;
    let durable = people(&Arc::new(Omnigraph::open(uri).await.unwrap())).await;
    eprintln!("durable, from a new handle: {durable}");
    eprintln!("reader's next read:         {read}");
    assert!(durable.contains("bob"));
    assert!(read.contains("bob"), "read:2: the acknowledged write is missing");
}
