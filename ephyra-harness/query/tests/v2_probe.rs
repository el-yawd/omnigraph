//! Prints v2's rows for the subquery and bound-edge semantic points. Asserts nothing.
use std::sync::Arc;
use omnigraph::Session;
use omnigraph::db::{Omnigraph, ReadTarget};
use omnigraph::loader::LoadMode;
use omnigraph::settings::SessionSettings;
use omnigraph_compiler::ir::ParamMap;

const SCHEMA: &str = r#"
node Person { name: String @key  age: I64? }
edge Knows: Person -> Person { w: I64? }
edge Likes: Person -> Person { w: I64? }
"#;
const DATA: &str = r#"{"type":"Person","data":{"name":"a","age":1}}
{"type":"Person","data":{"name":"b","age":2}}
{"type":"Person","data":{"name":"c"}}
{"edge":"Knows","from":"a","to":"b","data":{"w":1}}
{"edge":"Knows","from":"a","to":"b","data":{"w":2}}
{"edge":"Likes","from":"a","to":"b","data":{"w":5}}
{"edge":"Likes","from":"b","to":"c"}
{"edge":"Knows","from":"c","to":"c","data":{"w":3}}
{"edge":"Knows","from":"b","to":"c"}"#;

#[test]
fn v2_probe() {
    let rt = tokio::runtime::Builder::new_multi_thread().enable_all().build().unwrap();
    rt.block_on(async {
        let dir = "/tmp/claude-1000/s/902107036247/scratchpad/query/probe/g";
        let _ = std::fs::remove_dir_all(dir);
        std::fs::create_dir_all(dir).unwrap();
        let s = Session::from_defaults(Arc::new(Omnigraph::init(dir, SCHEMA).await.unwrap()), SessionSettings::default());
        s.load_with_receipt("main", DATA, LoadMode::Append).await.unwrap();
        for q in [
            "query q() { match { $p: Person  exists { $p knows $x } } return { $p.name } }",
            "query q() { match { $p: Person  not exists { $p knows $x } } return { $p.name } }",
            "query q() { match { $p: Person  count { $p knows $x } >= 2 } return { $p.name } }",
            "query q() { match { $p: Person  count { $p knows $x } = 1 } return { $p.name } }",
            "query q() { match { $p: Person  count { $p knows $x } = 0 } return { $p.name } }",
            "query q() { match { $p: Person  count { $p $e: knows $x } = 2 } return { $p.name } }",
            "query q() { match { $p: Person  count { $p knows $x  $x.age > 1 } >= 1 } return { $p.name } }",
            "query q() { match { $p: Person  count { $x: Person { name: \"b\" }  $p knows $x } >= 1 } return { $p.name } }",
            "query q() { match { $p: Person  count { $p <knows> $x } >= 2 } return { $p.name } }",
            "query q() { match { $p: Person  count { $p knows{1,2} $x } >= 2 } return { $p.name } }",
            "query q() { match { $p: Person  sum($e.w) { $p $e: knows $x } >= 3 } return { $p.name } }",
            "query q() { match { $p: Person  min($e.w) { $p $e: knows $x } < 3 } return { $p.name } }",
            "query q() { match { $p: Person  max($x.age) { $p knows $x } >= 2 } return { $p.name } }",
            "query q() { match { $p: Person  avg($e.w) { $p $e: knows $x } > 1.0 } return { $p.name } }",
            "query q() { match { $p: Person  count($e.w) { $p $e: knows $x } >= 1 } return { $p.name } }",
            "query q() { match { $p: Person  exists { $p knows $x  not { $x knows $y } } } return { $p.name } }",
            "query q() { match { $p: Person  $p knows $f  exists { $f knows $p } } return { $p.name, $f.name } }",
            "query q() { match { $p: Person  $p $e: knows $f } return { $p.name, $f.name, $e.w } }",
            "query q() { match { $p: Person  $p $e: knows $f  $e.w > 1 } return { $p.name, $e.w } }",
            "query q() { match { $p: Person  $p $e: knows $f  $e.w is null } return { $p.name, $f.name } }",
            "query q() { match { $p: Person  $p $e: knows $f } return { $p.name, $e.w } order { $e.w desc, $p.name } }",
            "query q() { match { $p: Person  $p $e: knows $f } return { $p.name, count($e) as n, sum($e.w) as s, min($e.w) as mn, max($e.w) as mx, count($e.w) as nw } }",
            "query q() { match { $p: Person  $p $e: knows $f } return { count(distinct $e) as n, count(distinct $f) as m } }",
            "query q() { match { $p: Person  $p $e: <knows> $f } return { $p.name, $f.name, $e.w } }",
            "query q() { match { $p: Person  $f $e: knows $p } return { $p.name, $f.name, $e.@src, $e.@dst } }",
            "query q() { match { $p: Person  $p $e: knows{1,2} $f } return { $p.name } }",
            "query q() { match { $p: Person  $p $e: knows $f } return distinct { $e.w } }",
            "query q() { match { $p: Person  $p (knows | likes) $f } return { $p.name, $f.name } }",
            "query q() { match { $p: Person  $p $e: (knows | likes) $f } return { $p.name, $f.name, $e.@type, $e.w } }",
            "query q() { match { $p: Person  $p (knows | likes){1,2} $f } return { $p.name, $f.name } }",
            "query q() { match { $p: Person  $p <knows | likes> $f } return { $p.name, $f.name } }",
            "query q() { match { $p: Person  $f: Person  $p * $f } return { $p.name, $f.name } }",
        ] {
            let r = s.query(ReadTarget::branch("main"), q, "q", &ParamMap::new()).await;
            match r {
                Ok(r) => println!("OK  {q}\n    {}", r.to_rust_json().unwrap()),
                Err(e) => println!("ERR {q}\n    {e}"),
            }
        }
    });
}
