//! Learn the encodings: export, diff images, snapshot query rows, fingerprint types.
use std::sync::Arc;
use omnigraph::Session;
use omnigraph::changes::{ChangeFeedScope, GraphDiffRequest, GraphDiffSides};
use omnigraph::db::{Omnigraph, ReadTarget, SnapshotId};
use omnigraph::loader::LoadMode;
use omnigraph::settings::SessionSettings;
use omnigraph_compiler::ir::ParamMap;

const SCHEMA: &str = r#"
node Person {
  name: String @key
  age: I32?
  score: F64?
  big: I64?
  when: DateTime?
  day: Date?
  tags: [String]?
  ok: Bool?
  pic: Blob?
}
node Doc {
  tag: String
  n: U32?
}
edge Knows: Person -> Person {
  @key(@src, @dst)
  w: I32?
}
edge Ref: Person -> Person {
  tag: String
  note: String?
}
"#;

const Q: &str = r#"
query people() { match { $p: Person } return { $p.name, $p.age, $p.score, $p.big, $p.when, $p.day, $p.tags, $p.ok } }
query refs() { match { $a: Person $a ref $b } return { $a.name, $b.name } }
"#;

#[tokio::test(flavor = "multi_thread")]
async fn probe() {
    let dir = "/tmp/claude-1000/s/902107036247/scratchpad/fp-probe";
    let _ = std::fs::remove_dir_all(dir);
    let db = Session::from_defaults(Arc::new(Omnigraph::init(dir, SCHEMA).await.unwrap()), SessionSettings::default());
    let c0 = db.fingerprint(ReadTarget::branch("main")).await.unwrap();
    let data = r#"{"type":"Person","data":{"name":"a","age":1,"score":-0.0,"big":-9223372036854775808,"when":"2024-01-02T03:04:05.678Z","day":"2024-02-29","tags":["x","é"],"ok":true,"pic":"base64:SGVsbG8="}}
{"type":"Person","data":{"name":"é"}}
{"type":"Doc","id":"d1","data":{"tag":"d1","n":4294967295}}
{"edge":"Knows","from":"a","to":"é","data":{"w":3}}
{"edge":"Ref","id":"r1","from":"a","to":"a","data":{"tag":"r1","note":null}}
"#;
    db.load("main", data, LoadMode::Append).await.unwrap();
    println!("EXPORT:\n{}", db.export_jsonl("main", &[]).await.unwrap());
    let commits = db.list_commits(Some("main")).await.unwrap();
    println!("commits {:?}", commits.iter().map(|c| &c.graph_commit_id).collect::<Vec<_>>());
    let head = commits[0].graph_commit_id.clone();
    let first = commits.last().unwrap().graph_commit_id.clone();
    let page = db.diff_page(&GraphDiffRequest { sides: GraphDiffSides::Between { from: first.clone(), to: head.clone() }, scope: ChangeFeedScope::default(), page_token: None, max_changes: None, max_bytes: None }).await.unwrap();
    for c in &page.changes { println!("CHANGE {}", serde_json::to_string(c).unwrap()); }
    let rows = db.query(ReadTarget::snapshot(SnapshotId::new(head.clone())), Q, "people", &ParamMap::new()).await.unwrap();
    println!("ROWS {:?}", rows);
    let f = db.fingerprint(ReadTarget::branch("main")).await.unwrap();
    println!("FP0 {:?}\nFP1 types {:?}", c0.graph_digest, f.types.iter().map(|t| (&t.name, t.row_count)).collect::<Vec<_>>());
}

/// Does the warm handle take the incremental path in the harness's write patterns?
#[tokio::test(flavor = "multi_thread")]
async fn reuse_path_is_exercised() {
    use omnigraph::db::FingerprintMode;
    let dir = "/tmp/claude-1000/s/902107036247/scratchpad/fp-probe2";
    let _ = std::fs::remove_dir_all(dir);
    let db = Session::from_defaults(Arc::new(Omnigraph::init(dir, SCHEMA).await.unwrap()), SessionSettings::default());
    let main = || ReadTarget::branch("main");
    db.load("main", "{\"type\":\"Person\",\"data\":{\"name\":\"a\",\"age\":1}}\n{\"type\":\"Person\",\"data\":{\"name\":\"b\"}}\n", LoadMode::Append).await.unwrap();
    let (_, s0) = db.fingerprint_for_bench(main(), FingerprintMode::Reuse).await.unwrap();
    db.load("main", "{\"type\":\"Person\",\"data\":{\"name\":\"a\",\"age\":2}}\n", LoadMode::Upsert).await.unwrap();
    let (_, s1) = db.fingerprint_for_bench(main(), FingerprintMode::Reuse).await.unwrap();
    db.branch_create_from(main(), "w").await.unwrap();
    db.load("w", "{\"type\":\"Person\",\"data\":{\"name\":\"c\"}}\n", LoadMode::Append).await.unwrap();
    db.branch_merge("w", "main").await.unwrap();
    let (_, s2) = db.fingerprint_for_bench(main(), FingerprintMode::Reuse).await.unwrap();
    db.optimize_as(None, omnigraph::db::OptimizeRequest::default()).await.unwrap();
    let (_, s3) = db.fingerprint_for_bench(main(), FingerprintMode::Reuse).await.unwrap();
    for (k, s) in [s0, s1, s2, s3].iter().enumerate() {
        println!("STATS {k}: reused {} incremental {} fallbacks {} lineage {}", s.reused_types, s.incremental_types, s.fallbacks, s.lineage_checks);
    }
}
