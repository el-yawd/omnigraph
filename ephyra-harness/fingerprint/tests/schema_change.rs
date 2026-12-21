//! Fingerprint and diff across a schema apply (`read:3`, `read:6`, `read:11`).
use std::sync::Arc;

use omnigraph::Session;
use omnigraph::changes::{ChangeFeedScope, GraphDiffRequest, GraphDiffSides};
use omnigraph::db::{FingerprintMode, Omnigraph, ReadTarget, SnapshotId};
use omnigraph::loader::LoadMode;
use omnigraph::settings::SessionSettings;

const V1: &str = "node Person {\n  name: String @key\n  age: I32?\n}\nnode Doc {\n  tag: String\n}\n";
const V2: &str = "node Person {\n  name: String @key\n  age: I32?\n  city: String?\n}\nnode Doc {\n  tag: String\n}\n";
const V3: &str = "node Person {\n  name: String @key\n  age: I32?\n  city: String?\n}\nnode Doc {\n  tag: String\n  n: I32?\n}\n";

fn dir(tag: &str) -> String {
    let d = format!("/tmp/claude-1000/s/902107036247/scratchpad/fingerprint/schema-{tag}-{}", std::process::id());
    let _ = std::fs::remove_dir_all(&d);
    d
}

fn session(db: Omnigraph) -> Session {
    Session::from_defaults(Arc::new(db), SessionSettings::default())
}

async fn head(db: &Session) -> String {
    db.list_commits(Some("main")).await.unwrap()[0].graph_commit_id.clone()
}

async fn diff(db: &Session, from: &str, to: &str) -> omnigraph::error::Result<usize> {
    let page = db
        .diff_page(&GraphDiffRequest {
            sides: GraphDiffSides::Between { from: from.into(), to: to.into() },
            scope: ChangeFeedScope::default(),
            page_token: None,
            max_changes: None,
            max_bytes: None,
        })
        .await?;
    Ok(page.changes.len())
}

fn at(id: &str) -> ReadTarget {
    ReadTarget::snapshot(SnapshotId::new(id.to_string()))
}

#[tokio::test(flavor = "multi_thread")]
async fn schema_apply_keeps_history_fingerprints_and_refuses_diffs_over_rows() {
    let d = dir("a");
    let db = session(Omnigraph::init(&d, V1).await.unwrap());
    db.load("main", "{\"type\":\"Person\",\"data\":{\"name\":\"a\",\"age\":1}}\n", LoadMode::Append).await.unwrap();
    let c1 = head(&db).await;
    let before = db.fingerprint(at(&c1)).await.unwrap();
    db.apply_schema(V2).await.unwrap();
    let c2 = head(&db).await;
    assert_ne!(c1, c2);

    // read:11 and read:3: the past commit is fingerprinted with the schema accepted then.
    let warm = db.fingerprint(at(&c1)).await.unwrap();
    let cold = session(Omnigraph::open(&d).await.unwrap());
    let (full, _) = cold.fingerprint_for_bench(at(&c1), FingerprintMode::Full).await.unwrap();
    assert_eq!(before.graph_digest, warm.graph_digest, "historical fingerprint changed after a schema apply (warm)");
    assert_eq!(before.graph_digest, full.graph_digest, "historical fingerprint changed after a schema apply (cold)");

    // A new property is part of the schema digest, so the head differs.
    let now = db.fingerprint(ReadTarget::branch("main")).await.unwrap();
    assert_ne!(now.schema_digest, before.schema_digest);
    assert_ne!(now.graph_digest, before.graph_digest);

    // read:6: a comparison across a schema change over a table that holds rows is refused.
    let r = diff(&db, &c1, &c2).await;
    println!("diff across a changed table with rows: {r:?}");
    assert!(r.is_err(), "diff across a schema change over rows answered {r:?}");

    let _ = std::fs::remove_dir_all(&d);
}

/// read:6: "Any two commits can be compared, except across a schema change over tables that
/// hold rows, which is refused." `Doc` holds no rows at either commit, and only it changes, so
/// the comparison must answer (empty), not refuse. Fails today with `ChangeSchemaBoundary`
/// (`changes/enumerate.rs` `plan_intervals`: an empty table is exempt only when it is added or
/// removed whole; a table kept across the apply refuses on any user-schema change).
#[tokio::test(flavor = "multi_thread")]
async fn diff_across_a_property_add_on_an_empty_type_answers() {
    let d = dir("c");
    let db = session(Omnigraph::init(&d, V2).await.unwrap());
    db.load("main", "{\"type\":\"Person\",\"data\":{\"name\":\"a\",\"age\":1}}\n", LoadMode::Append).await.unwrap();
    let before = head(&db).await;
    db.apply_schema(V3).await.unwrap();
    let after = head(&db).await;
    let r = diff(&db, &before, &after).await;
    let _ = std::fs::remove_dir_all(&d);
    assert_eq!(r.ok(), Some(0), "diff across a property add on the empty type Doc");
}

/// Two roots with the same schema text and the same rows, one reached through a schema apply:
/// the accepted schemas are equal, so the digests are (read:6).
#[tokio::test(flavor = "multi_thread")]
async fn equal_accepted_schema_through_apply_gives_equal_digest() {
    let (da, dbb) = (dir("b1"), dir("b2"));
    let a = session(Omnigraph::init(&da, V1).await.unwrap());
    a.apply_schema(V2).await.unwrap();
    let b = session(Omnigraph::init(&dbb, V2).await.unwrap());
    let rows = "{\"type\":\"Person\",\"data\":{\"name\":\"a\",\"age\":1,\"city\":\"x\"}}\n";
    a.load("main", rows, LoadMode::Append).await.unwrap();
    b.load("main", rows, LoadMode::Append).await.unwrap();
    let fa = a.fingerprint(ReadTarget::branch("main")).await.unwrap();
    let fb = b.fingerprint(ReadTarget::branch("main")).await.unwrap();
    println!("schema digests equal: {}", fa.schema_digest == fb.schema_digest);
    assert_eq!(fa.schema_digest, fb.schema_digest, "same accepted schema, different schema digests");
    assert_eq!(fa.graph_digest, fb.graph_digest, "same schema and rows, different graph digests");
    let _ = std::fs::remove_dir_all(&da);
    let _ = std::fs::remove_dir_all(&dbb);
}
