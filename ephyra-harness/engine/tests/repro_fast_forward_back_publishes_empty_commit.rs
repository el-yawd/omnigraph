//! Found by `branch_model::branches_and_merges_match_the_model`, shrunk to
//! `[SetAge(main, a, 0), Merge(main -> b1), Merge(b1 -> main)]`.
//!
//! docs/user/branching/merge.md, Outcomes: "Already up to date: the target
//! already contains the source changes." Contract, `merge.changes`: "one commit
//! on the target, or none"; `write.changes`: "none when no value would change".
//!
//! After `main` is fast-forwarded into `b1`, merging `b1` back into `main`
//! brings no change. The engine still answers `FastForward` and publishes a
//! commit, and merging the two branches into each other in turn publishes a
//! new identical commit every time.

use std::sync::Arc;

use omnigraph::Session;
use omnigraph::db::{MergeOutcome, Omnigraph, ReadTarget};
use omnigraph::loader::LoadMode;
use omnigraph::settings::SessionSettings;

const SCHEMA: &str = "node Person {\n  name: String @key\n  age: I32?\n}\n";

async fn export(db: &Session, branch: &str) -> String {
    db.export_jsonl(branch, &[]).await.unwrap()
}

#[tokio::test]
async fn merging_back_a_fast_forwarded_branch_publishes_nothing() {
    let dir = tempfile_dir();
    let db = Session::from_defaults(
        Arc::new(Omnigraph::init(&dir, SCHEMA).await.unwrap()),
        SessionSettings::default(),
    );
    db.load_with_receipt(
        "main",
        r#"{"type":"Person","data":{"name":"a","age":1}}"#,
        LoadMode::Append,
    )
    .await
    .unwrap();
    db.branch_create_from(ReadTarget::branch("main"), "b1")
        .await
        .unwrap();
    db.load_with_receipt(
        "main",
        r#"{"type":"Person","data":{"name":"a","age":0}}"#,
        LoadMode::Upsert,
    )
    .await
    .unwrap();

    let first = db.branch_merge("main", "b1").await.unwrap();
    assert_eq!(first.outcome, MergeOutcome::FastForward);
    assert_eq!(export(&db, "main").await, export(&db, "b1").await);

    // b1 now holds exactly main's state: nothing to bring back.
    let before = export(&db, "main").await;
    let back = db.branch_merge("b1", "main").await.unwrap();
    assert_eq!(export(&db, "main").await, before);
    assert_eq!(
        (back.outcome, back.commit.is_some()),
        (MergeOutcome::AlreadyUpToDate, false),
        "merging back a branch whose state equals the target published commit {:?}",
        back.commit.map(|c| c.graph_commit_id)
    );
}

fn tempfile_dir() -> String {
    let d = format!(
        "/tmp/claude-1000/s/902107036247/scratchpad/engine/repro-ff-{}",
        std::process::id()
    );
    let _ = std::fs::remove_dir_all(&d);
    std::fs::create_dir_all(&d).unwrap();
    d
}
