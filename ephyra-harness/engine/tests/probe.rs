use omnigraph::db::Omnigraph;
use omnigraph::loader::LoadMode;
use omnigraph::Session;
use omnigraph::settings::SessionSettings;
use std::sync::Arc;

#[tokio::test]
async fn probe_export_shape() {
    let dir = format!("/tmp/claude-1000/s/902107036247/scratchpad/engine/probe-{}", std::process::id());
    let _ = std::fs::remove_dir_all(&dir);
    let schema = "node Person { name: String @key\n age: I32? }\nedge Knows: Person -> Person { @key(@src, @dst)\n w: I32? }\n";
    let db = Session::from_defaults(Arc::new(Omnigraph::init(&dir, schema).await.unwrap()), SessionSettings::default());
    db.load("main", "{\"type\":\"Person\",\"data\":{\"name\":\"a\",\"age\":1}}\n{\"type\":\"Person\",\"data\":{\"name\":\"b\"}}\n{\"edge\":\"Knows\",\"from\":\"a\",\"to\":\"b\",\"data\":{\"w\":3}}\n", LoadMode::Append).await.unwrap();
    println!("{}", db.export_jsonl("main", &[]).await.unwrap());
}
