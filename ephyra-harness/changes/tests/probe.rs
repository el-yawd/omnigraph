use std::sync::Arc;
use omnigraph::Session;
use omnigraph::changes::*;
use omnigraph::db::{Omnigraph, ReadTarget};
use omnigraph::loader::LoadMode;
use omnigraph::settings::SessionSettings;

const SCHEMA: &str = "node Person {\n  name: String @key\n  age: I32?\n}\n\
edge Knows: Person -> Person {\n  @key(@src, @dst)\n  w: I32?\n}\n";

#[tokio::test]
async fn probe() {
    let dir = "/tmp/claude-1000/s/902107036247/scratchpad/chprobe";
    let _ = std::fs::remove_dir_all(dir);
    let db = Session::from_defaults(Arc::new(Omnigraph::init(dir, SCHEMA).await.unwrap()), SessionSettings::default());
    db.load("main", "{\"type\":\"Person\",\"data\":{\"name\":\"a\",\"age\":1}}\n{\"type\":\"Person\",\"data\":{\"name\":\"b\"}}\n{\"edge\":\"Knows\",\"from\":\"a\",\"to\":\"b\",\"data\":{}}\n", LoadMode::Upsert).await.unwrap();
    println!("EXPORT:\n{}", db.export_jsonl("main", &[]).await.unwrap());
    let mut snap = Vec::new();
    let bl = db.capture_change_baseline("main", &ChangeFeedScope::default(), &mut snap).await.unwrap();
    println!("BASELINE {bl:?}\n{}", String::from_utf8(snap).unwrap());
    let commits = db.list_commits(Some("main")).await.unwrap();
    for c in &commits { println!("commit {} parent {:?} merged {:?}", c.graph_commit_id, c.parent_commit_id, c.merged_parent_commit_id); }
    let page = db.poll_change_feed(ChangeFeedRequest { branch: None, position: ChangeFeedPosition::Start(ChangeFeedStart::Beginning), scope: Default::default(), max_changes: None, max_bytes: None, max_commits: None }).await.unwrap();
    for b in &page.blocks { println!("BLOCK {}", serde_json::to_string(b).unwrap()); }
    println!("{:?}", page.continuation);
    db.apply_schema(&SCHEMA.replace("age: I32?\n", "age: I32?\n  city: String?\n")).await.unwrap();
    db.branch_create_from(ReadTarget::branch("main"), "b1").await.unwrap();
    let page = db.poll_change_feed(ChangeFeedRequest { branch: Some("b1".into()), position: ChangeFeedPosition::Start(ChangeFeedStart::Beginning), scope: Default::default(), max_changes: None, max_bytes: None, max_commits: None }).await;
    match page { Ok(p) => { for b in &p.blocks { println!("B1 BLOCK {}", serde_json::to_string(b).unwrap()); } println!("{:?}", p.continuation);} Err(e) => println!("B1 ERR {e} refusal={}", e.is_refusal()) }
}
