//! S2, minimal: after `commit list` shows a commit, a read on the same handle answers from before it.
//! Issue: ../../../issues/S2-read-goes-back-behind-listed-commit.md

use std::sync::Arc;

use omnigraph::db::{Omnigraph, ReadTarget};
use omnigraph::seams::{FailScenario, catalog};
use omnigraph::{session::Session, settings::SessionSettings};

const SCHEMA: &str = "node Person { name: String @key }";
const GQ: &str = r#"
query add_bob() { insert Person { name: "bob" } }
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
async fn a_read_does_not_go_back_behind_a_listed_commit() {
    let _scenario = FailScenario::setup();
    let dir = tempfile::tempdir().unwrap();
    let db = Arc::new(Omnigraph::init(dir.path().to_str().unwrap(), SCHEMA).await.unwrap());
    db.claim_branch_writer("main").await.unwrap(); // as a server does at startup
    let before = db.list_commits(None).await.unwrap().len();

    // 1. A write is durable on `main`; its answer is held back.
    let (_guard, durable) = catalog::PUBLISH_POST_MERGE_PRE_ACK.hold();
    let writer = session(&db);
    let write =
        tokio::spawn(async move { writer.mutate("main", GQ, "add_bob", &Default::default()).await });
    tokio::task::block_in_place(|| durable.wait_until_reached());

    // 2. The commit is listed. 3. A later read on the same handle.
    let listed = db.list_commits(None).await.unwrap().len();
    let read = people(&db).await;

    durable.release();
    write.await.unwrap().unwrap();
    assert!(!durable.timed_out());
    let answered = people(&db).await;
    eprintln!("commits listed: {before}, then {listed}");
    eprintln!("read after that list:         {read}");
    eprintln!("read after the write answers: {answered}");
    assert_eq!(listed, before + 1);
    assert!(answered.contains("bob"));
    assert!(read.contains("bob"), "read:2: the read went back behind a listed commit");
}
