//! B1: a branch delete whose tombstone published, and whose retired row on `main` was then
//! refused, reports no earlier publication. The contract (E4, Kinds) and the server's
//! disposition table want `effects: partial`; the server maps the engine's
//! `CompletionEvidence::PartlyPublished` to `partial` and a typed refusal without it to `none`.

use omnigraph::db::Omnigraph;
use omnigraph::error::CompletionEvidence;
use omnigraph::seams::{FailScenario, catalog};
use omnigraph_b1_repro::SCHEMA;

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_delete_refused_after_its_tombstone_reports_its_tombstone() {
    let _scenario = FailScenario::setup();
    let dir = tempfile::tempdir().unwrap();
    let uri = dir.path().to_str().unwrap().to_string();
    let db = std::sync::Arc::new(Omnigraph::init(&uri, SCHEMA).await.unwrap());
    db.branch_create("feature").await.unwrap();

    // Park the delete after its tombstone landed on `feature`'s chain, before the retired row.
    let (_installed, hold) = catalog::BRANCH_DELETE_POST_TOMBSTONE.hold();
    let deleter = std::sync::Arc::clone(&db);
    let delete = tokio::spawn(async move { deleter.branch_delete("feature").await });
    for _ in 0..2400 {
        if hold.reached() {
            break;
        }
        tokio::time::sleep(std::time::Duration::from_millis(5)).await;
    }
    assert!(hold.reached(), "the delete never reached its tombstone");

    // Another process takes over `main`, as a server's successor does.
    let claim = tokio::process::Command::new(env!("CARGO_BIN_EXE_claim"))
        .arg(&uri)
        .output()
        .await
        .unwrap();
    assert!(claim.status.success(), "{}", String::from_utf8_lossy(&claim.stderr));
    hold.release();

    let refused = delete.await.unwrap().expect_err("the retired row is fenced");
    let evidence = refused.completion_evidence();
    eprintln!("delete error: {refused}\ncompletion evidence: {evidence:?}");

    // The delete did leave something behind: the branch is listed and refuses reads as deleted.
    let fresh = Omnigraph::open(&uri).await.unwrap();
    assert_eq!(fresh.branch_list().await.unwrap(), vec!["main", "feature"]);
    let read = fresh.snapshot_of("feature").await.err().map(|e| e.to_string());
    eprintln!("read of feature after the refused delete: {read:?}");

    assert!(
        matches!(evidence, Some(CompletionEvidence::PartlyPublished { .. })),
        "the tombstone published, so the failure must say so; got {evidence:?} for: {refused}"
    );
}
