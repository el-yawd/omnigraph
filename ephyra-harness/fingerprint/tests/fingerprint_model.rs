//! Fingerprint and diff against a logical model. See `../NOTES.md`.
//!
//! A case is a random sequence of logical writes, each sent by one of several routes (load
//! replace or upsert, a mutation, a delete then a reinsert, on `main` or on a work branch
//! merged back, with concurrent writes on `main` for a three-way merge), with maintenance
//! (optimize, index build, cleanup) in between. A plain model holds every recorded commit's
//! logical state. Checked:
//!
//! - `read:6`: graph digests are equal exactly when the logical states are equal, on one root
//!   and against a second root loaded directly with the final state in a shuffled order;
//! - the incremental fingerprint (a warm handle's `Reuse`) equals a `Full` scan and a cold
//!   handle, at heads and at historical commits read in a random order (`read:11`, `E7`);
//! - `read:6` diff: `diff(c1, c2)` applied to `c1`'s state gives `c2`'s, every image is exact,
//!   an equal pair is empty, and paginated pages concatenate to the one-page answer.

use std::collections::{BTreeMap, BTreeSet};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, OnceLock};

use ephyra::{Arbitrary, gens};
use omnigraph::Session;
use omnigraph::changes::{ChangeFeedScope, ChangeOpKind, GraphDiffRequest, GraphDiffSides, GraphEntityChange};
use omnigraph::db::{CleanupPolicyOptions, FingerprintMode, GraphFingerprint, Omnigraph, OptimizeRequest, ReadTarget, SnapshotId};
use omnigraph::loader::LoadMode;
use omnigraph::settings::SessionSettings;
use omnigraph_compiler::ir::ParamMap;
use omnigraph_compiler::query::ast::Literal;
use serde_json::{Value, json};

pub const SCHEMA: &str = r#"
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

const QUERIES: &str = r#"
query del_person($n: String) { delete Person where name = $n }
query set_age($n: String, $v: I32) { update Person set { age: $v } where name = $n }
query set_score($n: String, $v: F64) { update Person set { score: $v } where name = $n }
query set_big($n: String, $v: I64) { update Person set { big: $v } where name = $n }
query set_ok($n: String, $v: Bool) { update Person set { ok: $v } where name = $n }
query ins_person($n: String) { insert Person { name: $n } }
query link($f: String, $t: String, $w: I32) { insert Knows { from: $f, to: $t, w: $w } }
query link0($f: String, $t: String) { insert Knows { from: $f, to: $t } }
query unlink($f: String) { delete Knows where from = $f }
query del_ref($t: String) { delete Ref where tag = $t }
query del_doc($t: String) { delete Doc where tag = $t }
"#;

// Precomposed and decomposed é are different keys (Definitions, Value: no Unicode folding).
const NAMES: &[&str] = &["a", "b", "\u{e9}", "e\u{301}"];
const AGES: &[i32] = &[-1, 0, 7, i32::MAX];
const SCORES: &[f64] = &[0.0, 1.5, -2.25, 1e300];
const BIGS: &[i64] = &[i64::MIN, 0, 5, i64::MAX];
const WHENS: &[&str] = &["2024-01-02T03:04:05.678", "1970-01-01T00:00:00", "2024-01-02T03:04:05.679"];
const DAYS: &[&str] = &["2024-02-29", "1999-12-31"];
const TAGS: &[&[&str]] = &[&[], &["x"], &["x", "y"], &["y", "x"]];
const PICS: &[&str] = &["", "SGk=", "SGVsbG8="];
const NOTES: &[&str] = &["", "n", "N"];
const DOC_NS: [u32; 3] = [0, 1, u32::MAX];

fn name(i: u8) -> &'static str {
    NAMES[i as usize % NAMES.len()]
}

// ---------- generated input ----------

/// A Person row: each property an index into its value table, or absent (null).
#[derive(Clone, Debug, PartialEq, Eq, Arbitrary)]
pub struct Row {
    #[ephyra(gen = gens::option(gens::int(0u8..=3)))]
    age: Option<u8>,
    #[ephyra(gen = gens::option(gens::int(0u8..=3)))]
    score: Option<u8>,
    #[ephyra(gen = gens::option(gens::int(0u8..=3)))]
    big: Option<u8>,
    #[ephyra(gen = gens::option(gens::int(0u8..=2)))]
    when: Option<u8>,
    #[ephyra(gen = gens::option(gens::int(0u8..=1)))]
    day: Option<u8>,
    #[ephyra(gen = gens::option(gens::int(0u8..=3)))]
    tags: Option<u8>,
    #[ephyra(gen = gens::option(gens::int(0u8..=1)))]
    ok: Option<u8>,
    #[ephyra(gen = gens::option(gens::int(0u8..=2)))]
    pic: Option<u8>,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Arbitrary)]
pub enum Field {
    Age,
    Score,
    Big,
    When,
    Day,
    Tags,
    Ok,
    Pic,
}

/// One logical write. The `route` byte picks how it is sent.
#[derive(Clone, Debug, PartialEq, Eq, Arbitrary)]
pub enum W {
    PutPerson(#[ephyra(gen = gens::int(0u8..=3))] u8, Row, #[ephyra(gen = gens::int(0u8..=3))] u8),
    SetField(#[ephyra(gen = gens::int(0u8..=3))] u8, Field, #[ephyra(gen = gens::int(0u8..=3))] u8, #[ephyra(gen = gens::int(0u8..=1))] u8),
    DelPerson(#[ephyra(gen = gens::int(0u8..=3))] u8),
    Link(#[ephyra(gen = gens::int(0u8..=3))] u8, #[ephyra(gen = gens::int(0u8..=3))] u8, #[ephyra(gen = gens::option(gens::int(0u8..=3)))] Option<u8>, #[ephyra(gen = gens::int(0u8..=1))] u8),
    UnlinkFrom(#[ephyra(gen = gens::int(0u8..=3))] u8),
    PutRef(#[ephyra(gen = gens::int(0u8..=2))] u8, #[ephyra(gen = gens::int(0u8..=3))] u8, #[ephyra(gen = gens::int(0u8..=3))] u8, #[ephyra(gen = gens::option(gens::int(0u8..=2)))] Option<u8>),
    DelRef(#[ephyra(gen = gens::int(0u8..=2))] u8),
    PutDoc(#[ephyra(gen = gens::int(0u8..=2))] u8, #[ephyra(gen = gens::option(gens::int(0u8..=2)))] Option<u8>),
    DelDoc(#[ephyra(gen = gens::int(0u8..=2))] u8),
}

#[derive(Clone, Debug, PartialEq, Eq, Arbitrary)]
pub enum Step {
    Main(W),
    /// Writes on a fresh branch from `main`, writes on `main` meanwhile, then merge into `main`.
    Branch(#[ephyra(gen = gens::vec(ephyra::any::<W>()).len(1..=3))] Vec<W>, #[ephyra(gen = gens::vec(ephyra::any::<W>()).len(0..=2))] Vec<W>),
    Optimize,
    Indexes,
    Cleanup(bool),
}

#[derive(Clone, Debug, PartialEq, Eq, Arbitrary)]
pub struct Case {
    #[ephyra(gen = gens::vec(ephyra::any::<Step>()).len(1..=8))]
    steps: Vec<Step>,
    shuffle: u32,
    #[ephyra(gen = gens::int(1u8..=6))]
    page: u8,
}

// ---------- the model ----------

#[derive(Clone, Debug, PartialEq, Eq)]
struct Entity {
    kind: &'static str,
    props: BTreeMap<String, Value>,
    ends: Option<(String, String)>,
}

/// (type, id) -> entity. Null properties are absent.
type State = BTreeMap<(String, String), Entity>;

fn value(f: Field, v: u8) -> Value {
    let v = v as usize;
    match f {
        Field::Age => json!(AGES[v % AGES.len()]),
        Field::Score => json!(SCORES[v % SCORES.len()]),
        Field::Big => json!(BIGS[v % BIGS.len()]),
        Field::When => json!(WHENS[v % WHENS.len()]),
        Field::Day => json!(DAYS[v % DAYS.len()]),
        Field::Tags => json!(TAGS[v % TAGS.len()]),
        Field::Ok => json!(v % 2 == 0),
        Field::Pic => json!(format!("base64:{}", PICS[v % PICS.len()])),
    }
}

fn field_name(f: Field) -> &'static str {
    match f {
        Field::Age => "age",
        Field::Score => "score",
        Field::Big => "big",
        Field::When => "when",
        Field::Day => "day",
        Field::Tags => "tags",
        Field::Ok => "ok",
        Field::Pic => "pic",
    }
}

fn row_props(n: &str, r: &Row) -> BTreeMap<String, Value> {
    let mut m = BTreeMap::new();
    m.insert("name".to_string(), json!(n));
    for (f, v) in [
        (Field::Age, r.age),
        (Field::Score, r.score),
        (Field::Big, r.big),
        (Field::When, r.when),
        (Field::Day, r.day),
        (Field::Tags, r.tags),
        (Field::Ok, r.ok),
        (Field::Pic, r.pic),
    ] {
        if let Some(v) = v {
            m.insert(field_name(f).to_string(), value(f, v));
        }
    }
    m
}

fn pkey(n: &str) -> (String, String) {
    ("Person".into(), n.into())
}
fn knows_id(f: &str, t: &str) -> String {
    serde_json::to_string(&json!([f, t])).unwrap()
}
fn ref_id(i: u8) -> String {
    format!("r{i}")
}
fn doc_id(i: u8) -> String {
    format!("d{i}")
}

/// Remove every edge touching `n` (a node delete cascades both directions, `write:6`).
fn cascade(s: &mut State, n: &str) {
    s.retain(|_, e| e.ends.as_ref().is_none_or(|(f, t)| f != n && t != n));
}

/// The state after `w`, or `None` when the write must be refused.
fn apply(s: &State, w: &W) -> Option<State> {
    let mut s = s.clone();
    match w {
        W::PutPerson(n, r, route) => {
            let n = name(*n);
            // The delete-then-reinsert route deletes first, which cascades to the edges.
            if route % 3 == 1 {
                cascade(&mut s, n);
            }
            s.insert(pkey(n), Entity { kind: "node", props: row_props(n, r), ends: None });
        }
        W::SetField(n, f, v, route) => {
            let n = name(*n);
            let mutation = *route == 1 && matches!(f, Field::Age | Field::Score | Field::Big | Field::Ok);
            match s.get_mut(&pkey(n)) {
                Some(e) => {
                    e.props.insert(field_name(*f).into(), value(*f, *v));
                }
                // A mutation update matches nothing; a load upsert creates the row.
                None if mutation => {}
                None => {
                    let mut props = BTreeMap::from([("name".to_string(), json!(n))]);
                    props.insert(field_name(*f).into(), value(*f, *v));
                    s.insert(pkey(n), Entity { kind: "node", props, ends: None });
                }
            }
        }
        W::DelPerson(n) => {
            let n = name(*n);
            s.remove(&pkey(n));
            cascade(&mut s, n);
        }
        W::Link(f, t, w, route) => {
            let (f, t) = (name(*f), name(*t));
            if !s.contains_key(&pkey(f)) || !s.contains_key(&pkey(t)) {
                return None;
            }
            let key = ("Knows".to_string(), knows_id(f, t));
            if *route == 1 && s.contains_key(&key) {
                // A mutation `insert` refuses an existing key (`write:2`).
                return None;
            }
            let props = w.map(|w| BTreeMap::from([("w".to_string(), json!(AGES[w as usize % AGES.len()]))])).unwrap_or_default();
            s.insert(key, Entity { kind: "edge", props, ends: Some((f.into(), t.into())) });
        }
        W::UnlinkFrom(f) => {
            let f = name(*f);
            s.retain(|(ty, _), e| !(ty == "Knows" && e.ends.as_ref().is_some_and(|(a, _)| a == f)));
        }
        W::PutRef(i, f, t, note) => {
            let (f, t) = (name(*f), name(*t));
            if !s.contains_key(&pkey(f)) || !s.contains_key(&pkey(t)) {
                return None;
            }
            let mut props = BTreeMap::from([("tag".to_string(), json!(ref_id(*i)))]);
            if let Some(nt) = note {
                props.insert("note".into(), json!(NOTES[*nt as usize % NOTES.len()]));
            }
            s.insert(("Ref".into(), ref_id(*i)), Entity { kind: "edge", props, ends: Some((f.into(), t.into())) });
        }
        W::DelRef(i) => {
            s.remove(&("Ref".to_string(), ref_id(*i)));
        }
        W::PutDoc(i, n) => {
            let mut props = BTreeMap::from([("tag".to_string(), json!(doc_id(*i)))]);
            if let Some(n) = n {
                props.insert("n".into(), json!(DOC_NS[*n as usize % 3]));
            }
            s.insert(("Doc".into(), doc_id(*i)), Entity { kind: "node", props, ends: None });
        }
        W::DelDoc(i) => {
            s.remove(&("Doc".to_string(), doc_id(*i)));
        }
    }
    Some(s)
}

/// Keyed three-way merge (`merge:1`–`merge:3`): `None` when it must be refused.
fn merge3(base: &State, src: &State, tgt: &State) -> Option<State> {
    let keys: BTreeSet<_> = base.keys().chain(src.keys()).chain(tgt.keys()).cloned().collect();
    let mut out = State::new();
    for k in keys {
        let (b, s, t) = (base.get(&k), src.get(&k), tgt.get(&k));
        let pick = if s == b {
            t
        } else if t == b || s == t {
            s
        } else {
            return None;
        };
        if let Some(e) = pick {
            out.insert(k, e.clone());
        }
    }
    let orphan = out.values().any(|e| e.ends.as_ref().is_some_and(|(f, t)| !out.contains_key(&pkey(f)) || !out.contains_key(&pkey(t))));
    (!orphan).then_some(out)
}

// ---------- sending a write ----------

fn p(pairs: &[(&str, Literal)]) -> ParamMap {
    pairs.iter().map(|(k, v)| (k.to_string(), v.clone())).collect()
}
fn s(x: &str) -> Literal {
    Literal::String(x.into())
}

fn person_line(props: &BTreeMap<String, Value>) -> String {
    json!({"type": "Person", "data": props}).to_string() + "\n"
}

async fn send(db: &Session, b: &str, w: &W) -> omnigraph::error::Result<()> {
    match w {
        W::PutPerson(n, r, route) => {
            let n = name(*n);
            let props = row_props(n, r);
            match route % 3 {
                // Replace writes the entire row (`write:2`, `write:5`).
                0 => db.load(b, &person_line(&props), LoadMode::Replace).await.map(|_| ()),
                // Delete and insert again, in two commits: a delete then an equal reinsert.
                1 => {
                    db.mutate_with_receipt(b, QUERIES, "del_person", &p(&[("n", s(n))])).await?;
                    db.load(b, &person_line(&props), LoadMode::Append).await.map(|_| ())
                }
                // Upsert with every property given, nulls explicit.
                _ => {
                    let mut full = props.clone();
                    for f in ["age", "score", "big", "when", "day", "tags", "ok", "pic"] {
                        full.entry(f.to_string()).or_insert(Value::Null);
                    }
                    db.load(b, &person_line(&full), LoadMode::Upsert).await.map(|_| ())
                }
            }
        }
        W::SetField(n, f, v, route) => {
            let n = name(*n);
            let val = value(*f, *v);
            let lit = match f {
                Field::Age | Field::Big => Some(Literal::Integer(val.as_i64().unwrap() as i128)),
                Field::Score => Some(Literal::Float(val.as_f64().unwrap())),
                Field::Ok => Some(Literal::Bool(val.as_bool().unwrap())),
                _ => None,
            };
            match (route, lit) {
                (1, Some(lit)) => {
                    let q = format!("set_{}", field_name(*f));
                    db.mutate_with_receipt(b, QUERIES, &q, &p(&[("n", s(n)), ("v", lit)])).await.map(|_| ())
                }
                _ => {
                    let line = json!({"type": "Person", "data": {"name": n, field_name(*f): val}}).to_string() + "\n";
                    db.load(b, &line, LoadMode::Upsert).await.map(|_| ())
                }
            }
        }
        W::DelPerson(n) => db.mutate_with_receipt(b, QUERIES, "del_person", &p(&[("n", s(name(*n)))])).await.map(|_| ()),
        W::Link(f, t, w, route) => {
            let (f, t) = (name(*f), name(*t));
            let wv = w.map(|w| AGES[w as usize % AGES.len()]);
            if *route == 1 {
                match wv {
                    Some(w) => db.mutate_with_receipt(b, QUERIES, "link", &p(&[("f", s(f)), ("t", s(t)), ("w", Literal::Integer(w as i128))])).await.map(|_| ()),
                    None => db.mutate_with_receipt(b, QUERIES, "link0", &p(&[("f", s(f)), ("t", s(t))])).await.map(|_| ()),
                }
            } else {
                let data = match wv {
                    Some(w) => json!({"w": w}),
                    None => json!({"w": null}),
                };
                let line = json!({"edge": "Knows", "from": f, "to": t, "data": data}).to_string() + "\n";
                db.load(b, &line, LoadMode::Upsert).await.map(|_| ())
            }
        }
        W::UnlinkFrom(f) => db.mutate_with_receipt(b, QUERIES, "unlink", &p(&[("f", s(name(*f)))])).await.map(|_| ()),
        W::PutRef(i, f, t, note) => {
            let data = match note {
                Some(nt) => json!({"tag": ref_id(*i), "note": NOTES[*nt as usize % NOTES.len()]}),
                None => json!({"tag": ref_id(*i), "note": null}),
            };
            let line = json!({"edge": "Ref", "id": ref_id(*i), "from": name(*f), "to": name(*t), "data": data}).to_string() + "\n";
            db.load(b, &line, LoadMode::Replace).await.map(|_| ())
        }
        W::DelRef(i) => db.mutate_with_receipt(b, QUERIES, "del_ref", &p(&[("t", s(&ref_id(*i)))])).await.map(|_| ()),
        W::PutDoc(i, n) => {
            let data = match n {
                Some(n) => json!({"tag": doc_id(*i), "n": DOC_NS[*n as usize % 3]}),
                None => json!({"tag": doc_id(*i), "n": null}),
            };
            let line = json!({"type": "Doc", "id": doc_id(*i), "data": data}).to_string() + "\n";
            db.load(b, &line, LoadMode::Replace).await.map(|_| ())
        }
        W::DelDoc(i) => db.mutate_with_receipt(b, QUERIES, "del_doc", &p(&[("t", s(&doc_id(*i)))])).await.map(|_| ()),
    }
}

// ---------- reading state ----------

fn strip_nulls(m: &serde_json::Map<String, Value>) -> BTreeMap<String, Value> {
    m.iter().filter(|(_, v)| !v.is_null()).map(|(k, v)| (k.clone(), v.clone())).collect()
}

fn parse_export(text: &str) -> State {
    let mut out = State::new();
    for line in text.lines().filter(|l| !l.trim().is_empty()) {
        let v: Value = serde_json::from_str(line).unwrap();
        let id = v["id"].as_str().unwrap().to_string();
        let props = strip_nulls(v["data"].as_object().unwrap());
        let (ty, e) = if let Some(t) = v.get("type").and_then(Value::as_str) {
            (t.to_string(), Entity { kind: "node", props, ends: None })
        } else {
            let t = v["edge"].as_str().unwrap().to_string();
            let ends = (v["from"].as_str().unwrap().to_string(), v["to"].as_str().unwrap().to_string());
            (t, Entity { kind: "edge", props, ends: Some(ends) })
        };
        assert!(out.insert((ty, id), e).is_none(), "export lists an entity twice: {line}");
    }
    out
}

fn image(c: &GraphEntityChange, after: bool) -> Option<Entity> {
    let img = if after { c.after.as_ref() } else { c.before.as_ref() }?;
    let kind = match c.kind {
        omnigraph::changes::ChangeEntityKind::Node => "node",
        omnigraph::changes::ChangeEntityKind::Edge => "edge",
    };
    Some(Entity { kind, props: strip_nulls(&img.properties), ends: img.endpoints.as_ref().map(|e| (e.from.clone(), e.to.clone())) })
}

async fn diff_all(db: &Session, from: &str, to: &str, page: Option<usize>) -> Result<Vec<GraphEntityChange>, String> {
    let mut req = GraphDiffRequest {
        sides: GraphDiffSides::Between { from: from.into(), to: to.into() },
        scope: ChangeFeedScope::default(),
        page_token: None,
        max_changes: page,
        max_bytes: None,
    };
    let mut out = Vec::new();
    for _ in 0..10_000 {
        let pg = db.diff_page(&req).await.map_err(|e| format!("{e}"))?;
        assert_eq!((pg.from_commit_id.as_str(), pg.to_commit_id.as_str()), (from, to), "diff resolved other commits");
        out.extend(pg.changes);
        match pg.next_page_token {
            Some(t) => req.page_token = Some(t),
            None => return Ok(out),
        }
    }
    panic!("diff {from} -> {to} did not end");
}

fn reclaimed(e: &str) -> bool {
    e.contains("reclaimed") || e.contains("cleanup released") || e.contains("was deleted") || e.contains("not found")
}

// ---------- harness ----------

/// Appends a coverage label to `$FP_LABELS`, when set.
fn record(label: &str) {
    if let Some(path) = std::env::var_os("FP_LABELS") {
        use std::io::Write;
        let mut f = std::fs::OpenOptions::new().create(true).append(true).open(path).unwrap();
        writeln!(f, "{label}").unwrap();
    }
}

fn scratch(tag: &str) -> String {
    static N: AtomicU64 = AtomicU64::new(0);
    let dir = format!("/tmp/claude-1000/s/902107036247/scratchpad/fingerprint/{tag}-{}-{}", std::process::id(), N.fetch_add(1, Ordering::Relaxed));
    let _ = std::fs::remove_dir_all(&dir);
    dir
}

fn session(db: Omnigraph) -> Session {
    Session::from_defaults(Arc::new(db), SessionSettings::default())
}

fn rt() -> &'static tokio::runtime::Runtime {
    static RT: OnceLock<tokio::runtime::Runtime> = OnceLock::new();
    RT.get_or_init(|| tokio::runtime::Builder::new_multi_thread().worker_threads(4).enable_all().build().unwrap())
}

async fn head(db: &Session, b: &str) -> String {
    db.list_commits(Some(b)).await.unwrap()[0].graph_commit_id.clone()
}

async fn check_head(db: &Session, b: &str, want: &State, at: &str) {
    let got = parse_export(&db.export_jsonl(b, &[]).await.unwrap());
    assert_eq!(&got, want, "{at}: export of {b} differs from the model");
}

fn target(id: &str) -> ReadTarget {
    ReadTarget::snapshot(SnapshotId::new(id.to_string()))
}

/// Send `w` on branch `b`; the model says whether it must land. Returns the new state.
async fn write(db: &Session, b: &str, st: &State, w: &W, at: &str) -> State {
    let want = apply(st, w);
    let got = send(db, b, w).await;
    let tag = format!("{w:?}");
    record(&format!("write {} {}", tag.split('(').next().unwrap(), if want.is_some() { "lands" } else { "refused" }));
    match (&want, &got) {
        (Some(n), Ok(())) => n.clone(),
        (None, Err(_)) => st.clone(),
        (Some(_), Err(e)) => panic!("{at}: {w:?} on {b} refused: {e}"),
        (None, Ok(())) => panic!("{at}: {w:?} on {b} should have been refused"),
    }
}

fn lines_of(st: &State, shuffle: u32) -> String {
    let mut lines: Vec<String> = st
        .iter()
        .map(|((ty, id), e)| match &e.ends {
            None => json!({"type": ty, "id": id, "data": e.props}).to_string(),
            Some((f, t)) => json!({"edge": ty, "id": id, "from": f, "to": t, "data": e.props}).to_string(),
        })
        .collect();
    lines.sort_by_key(|l| (!l.starts_with("{\"type\""), (l.len() as u64).wrapping_mul(shuffle as u64 | 1) % 97));
    lines.iter().map(|l| l.clone() + "\n").collect()
}

/// Every person, two Knows, one Ref and one Doc, so edges and updates have something to act on.
fn seed() -> State {
    let mut st = State::new();
    let rows = [
        Row { age: Some(0), score: Some(1), big: Some(0), when: Some(0), day: Some(0), tags: Some(2), ok: Some(0), pic: Some(1) },
        Row { age: Some(1), score: None, big: Some(3), when: None, day: None, tags: Some(0), ok: Some(1), pic: Some(0) },
        Row { age: None, score: Some(3), big: None, when: Some(1), day: Some(1), tags: None, ok: None, pic: None },
        Row { age: Some(3), score: Some(0), big: Some(1), when: Some(2), day: None, tags: Some(3), ok: None, pic: Some(2) },
    ];
    for (i, r) in rows.iter().enumerate() {
        st = apply(&st, &W::PutPerson(i as u8, r.clone(), 0)).unwrap();
    }
    for w in [W::Link(0, 1, Some(1), 0), W::Link(1, 2, None, 0), W::PutRef(0, 0, 0, Some(1)), W::PutDoc(0, Some(2))] {
        st = apply(&st, &w).unwrap();
    }
    st
}

async fn run_case(case: Case) {
    let dir = scratch("a");
    let db = session(Omnigraph::init(&dir, SCHEMA).await.unwrap());
    // Every commit we can name, with its logical state.
    let mut states: Vec<(String, State)> = vec![(head(&db, "main").await, State::new())];
    let mut main = seed();
    db.load("main", &lines_of(&main, case.shuffle), LoadMode::Append).await.unwrap();
    check_head(&db, "main", &main, "seed").await;
    states.push((head(&db, "main").await, main.clone()));
    let mut fps: BTreeMap<String, GraphFingerprint> = BTreeMap::new();
    for (k, step) in case.steps.iter().enumerate() {
        let at = format!("step {k} {step:?}");
        match step {
            Step::Main(w) => {
                main = write(&db, "main", &main, w, &at).await;
            }
            Step::Branch(ws, mains) => {
                let br = format!("w{k}");
                db.branch_create_from(ReadTarget::branch("main"), &br).await.unwrap();
                let base = main.clone();
                let mut src = base.clone();
                for w in ws {
                    src = write(&db, &br, &src, w, &at).await;
                    states.push((head(&db, &br).await, src.clone()));
                }
                check_head(&db, &br, &src, &at).await;
                for w in mains {
                    main = write(&db, "main", &main, w, &at).await;
                    states.push((head(&db, "main").await, main.clone()));
                }
                let want = merge3(&base, &src, &main);
                let got = db.branch_merge(&br, "main").await;
                record(&format!("merge {}", if want.is_some() { "lands" } else { "refused" }));
                if let Ok(r) = &got {
                    record(&format!("merge outcome {:?}", r.outcome));
                }
                match (want, got) {
                    (Some(m), Ok(_)) => main = m,
                    (None, Err(e)) => record(&format!("merge refusal {}", format!("{e}").chars().take(40).collect::<String>())),
                    (Some(_), Err(e)) => panic!("{at}: merge refused: {e}\nbase {base:#?}\nsrc {src:#?}\ntgt {main:#?}"),
                    (None, Ok(r)) => panic!("{at}: merge should be refused, answered {:?}\nnow {:#?}", r.outcome, parse_export(&db.export_jsonl("main", &[]).await.unwrap())),
                }
            }
            Step::Optimize => {
                db.optimize_as(None, OptimizeRequest::default()).await.unwrap_or_else(|e| panic!("{at}: {e}"));
            }
            Step::Indexes => {
                db.ensure_indices_as(None).await.unwrap_or_else(|e| panic!("{at}: {e}"));
            }
            Step::Cleanup(aggressive) => {
                let opts = if *aggressive {
                    CleanupPolicyOptions { keep_versions: Some(1), older_than: Some(std::time::Duration::ZERO) }
                } else {
                    CleanupPolicyOptions { keep_versions: Some(3), older_than: None }
                };
                db.cleanup_as(opts, None).await.unwrap_or_else(|e| panic!("{at}: {e}"));
            }
        }
        check_head(&db, "main", &main, &at).await;
        let h = head(&db, "main").await;
        states.push((h.clone(), main.clone()));
        // The warm handle's incremental fingerprint at every head equals a full scan.
        let warm = db.fingerprint(ReadTarget::branch("main")).await.unwrap_or_else(|e| panic!("{at}: fingerprint: {e}"));
        let (full, _) = db.fingerprint_for_bench(target(&h), FingerprintMode::Full).await.unwrap_or_else(|e| panic!("{at}: full fingerprint: {e}"));
        assert_eq!(warm.commit_id, h, "{at}: fingerprint read another commit");
        assert_eq!((warm.graph_digest, &warm.types), (full.graph_digest, &full.types), "{at}: incremental and full fingerprints differ at the head");
        fps.insert(h, full);
    }
    // One commit id, one state.
    let mut by_id: BTreeMap<String, State> = BTreeMap::new();
    states.retain(|(id, st)| match by_id.get(id) {
        Some(prev) => {
            assert_eq!(prev, st, "commit {id} recorded with two states");
            false
        }
        None => {
            by_id.insert(id.clone(), st.clone());
            true
        }
    });

    // Historical fingerprints on the warm handle, in a shuffled order, against a cold full scan.
    let cold = session(Omnigraph::open(&dir).await.unwrap());
    let mut order: Vec<usize> = (0..states.len()).collect();
    let mut x = case.shuffle as u64 | 1;
    for i in (1..order.len()).rev() {
        x ^= x << 13;
        x ^= x >> 7;
        x ^= x << 17;
        order.swap(i, (x % (i as u64 + 1)) as usize);
    }
    let mut readable: Vec<(String, State, [u8; 32])> = Vec::new();
    for &i in &order {
        let (id, st) = &states[i];
        let warm = db.fingerprint(target(id)).await;
        let full = cold.fingerprint_for_bench(target(id), FingerprintMode::Full).await;
        match (warm, full) {
            (Ok(w), Ok((f, _))) => {
                assert_eq!((w.graph_digest, &w.types), (f.graph_digest, &f.types), "commit {id}: warm incremental and cold full fingerprints differ");
                if let Some(prev) = fps.get(id) {
                    assert_eq!(prev.graph_digest, f.graph_digest, "commit {id}: fingerprint changed since the step (read:11)");
                }
                readable.push((id.clone(), st.clone(), f.graph_digest));
            }
            (Err(a), Err(b)) if reclaimed(&format!("{a}")) && reclaimed(&format!("{b}")) => record(&format!("historical fingerprint refused: {}", format!("{a}").chars().take(60).collect::<String>())),
            (a, b) => panic!("commit {id}: warm {:?} cold {:?}", a.map(|r| r.graph_digest), b.map(|r| r.0.graph_digest)),
        }
    }

    record(&format!("readable commits {}", readable.len().min(20)));
    // read:6: equal digests exactly when the logical states are equal.
    for (i, (ia, sa, da)) in readable.iter().enumerate() {
        for (ib, sb, db_) in &readable[i + 1..] {
            record(if sa == sb { "pair equal state" } else { "pair different state" });
            assert_eq!(sa == sb, da == db_, "commits {ia} and {ib}: states equal {} but digests equal {}\nA {sa:#?}\nB {sb:#?}", sa == sb, da == db_);
        }
    }

    // A second root, loaded directly with the final state in a shuffled order.
    let dir_b = scratch("b");
    let other = session(Omnigraph::init(&dir_b, SCHEMA).await.unwrap());
    let text = lines_of(&main, case.shuffle.rotate_left(7));
    if !text.is_empty() {
        other.load("main", &text, LoadMode::Append).await.unwrap_or_else(|e| panic!("direct load: {e}\n{text}"));
    }
    check_head(&other, "main", &main, "direct load").await;
    let fa = db.fingerprint(ReadTarget::branch("main")).await.unwrap();
    let fb = other.fingerprint(ReadTarget::branch("main")).await.unwrap();
    assert_eq!((fa.schema_digest, &fa.types, fa.graph_digest), (fb.schema_digest, &fb.types, fb.graph_digest), "the same state on two roots has different digests");

    // Diff: applied to `from` it gives `to`; images exact; paging is invisible.
    let n = readable.len().max(1);
    let mut pairs: Vec<(usize, usize)> = Vec::new();
    for i in 0..readable.len() {
        pairs.push((i, i));
        pairs.push((0, i));
        pairs.push((i, 0));
        if i + 1 < readable.len() {
            pairs.push((i, i + 1));
            pairs.push((i + 1, i));
        }
        pairs.push((i, (i * 7 + case.shuffle as usize) % n));
    }
    pairs.sort();
    pairs.dedup();
    for (i, j) in pairs {
        let (ia, sa, _) = &readable[i];
        let (ib, sb, _) = &readable[j];
        let ctx = format!("diff {ia} -> {ib}");
        let changes = match diff_all(&db, ia, ib, None).await {
            Ok(c) => c,
            Err(e) if reclaimed(&e) => {
                record(&format!("diff refused: {}", e.chars().take(60).collect::<String>()));
                continue;
            }
            Err(e) => panic!("{ctx}: {e}"),
        };
        let paged = diff_all(&db, ia, ib, Some(case.page as usize)).await.unwrap_or_else(|e| panic!("{ctx} paged: {e}"));
        assert_eq!(changes, paged, "{ctx}: pages of {} concatenate to a different answer", case.page);
        let mut st = sa.clone();
        let mut seen = BTreeSet::new();
        for c in &changes {
            let key = (c.entity_type.name.clone(), c.id.clone());
            assert!(seen.insert(key.clone()), "{ctx}: {key:?} changes twice");
            let (before, after) = (image(c, false), image(c, true));
            assert_eq!(before.as_ref(), sa.get(&key), "{ctx}: {:?} {key:?} before-image differs from the model", c.op);
            assert_eq!(after.as_ref(), sb.get(&key), "{ctx}: {:?} {key:?} after-image differs from the model", c.op);
            match c.op {
                ChangeOpKind::Insert => assert!(before.is_none() && after.is_some(), "{ctx}: malformed insert"),
                ChangeOpKind::Delete => assert!(before.is_some() && after.is_none(), "{ctx}: malformed delete"),
                ChangeOpKind::Update => {
                    assert!(before.is_some() && after.is_some(), "{ctx}: malformed update");
                    assert_ne!(before, after, "{ctx}: an update that changes nothing for {key:?}");
                }
            }
            match after {
                Some(e) => st.insert(key, e),
                None => st.remove(&key),
            };
        }
        record(if changes.is_empty() { "diff empty" } else { "diff nonempty" });
        for c in &changes {
            record(&format!("diff {:?}", c.op));
        }
        assert_eq!(&st, sb, "{ctx}: the diff applied to `from` is not `to`");
    }
    let _ = std::fs::remove_dir_all(&dir);
    let _ = std::fs::remove_dir_all(&dir_b);
}

#[ephyra::test(tests = 100)]
fn fingerprint_and_diff_match_the_model(case: Case) {
    rt().block_on(run_case(case));
}
