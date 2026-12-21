//! Model-based test of graph writes, branches and merges. See `../NOTES.md` for the contract
//! statements each check comes from.

use std::collections::{BTreeMap, BTreeSet};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, OnceLock};

use ephyra::{gens, Arbitrary};
use omnigraph::Session;
use omnigraph::db::{MergeOutcome, Omnigraph, ReadTarget};
use omnigraph::loader::LoadMode;
use omnigraph::settings::SessionSettings;
use omnigraph_compiler::ir::ParamMap;
use omnigraph_compiler::query::ast::Literal;

pub const SCHEMA: &str = "node Person {\n  name: String @key\n  age: I32?\n}\n\
edge Knows: Person -> Person {\n  @key(@src, @dst)\n  w: I32?\n}\n";

pub const QUERIES: &str = r#"
query ins_age($n: String, $a: I32) { insert Person { name: $n, age: $a } }
query ins($n: String) { insert Person { name: $n } }
query ups($n: String, $a: I32) { upsert Person { name: $n, age: $a } }
query set_age($n: String, $a: I32) { update Person set { age: $a } where name = $n }
query del($n: String) { delete Person where name = $n }
query link($f: String, $t: String) { insert Knows { from: $f, to: $t } }
query unlink($f: String) { delete Knows where from = $f }
"#;

const NAMES: &[&str] = &["a", "b", "c", "d"];
const BRANCHES: &[&str] = &["main", "b1", "b2"];

fn name(i: u8) -> String {
    NAMES[i as usize % NAMES.len()].to_string()
}
fn branch(i: u8) -> String {
    BRANCHES[i as usize % BRANCHES.len()].to_string()
}

// ---------- generated input ----------

#[derive(Clone, Copy, Debug, PartialEq, Eq, Arbitrary)]
pub enum Spec {
    Omit,
    Null,
    Val(#[ephyra(gen = gens::int(0i32..=3))] i32),
}

#[derive(Clone, Debug, Arbitrary)]
pub enum Rec {
    P(#[ephyra(gen = gens::int(0u8..=3))] u8, Spec),
    E(#[ephyra(gen = gens::int(0u8..=3))] u8, #[ephyra(gen = gens::int(0u8..=3))] u8, Spec),
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Arbitrary)]
pub enum Mode {
    Append,
    Upsert,
    Replace,
    Overwrite,
}

#[derive(Clone, Debug, Arbitrary)]
pub enum Op {
    Load(
        #[ephyra(gen = gens::int(0u8..=2))] u8,
        Mode,
        #[ephyra(gen = gens::vec(ephyra::any::<Rec>()).len(1..=4))] Vec<Rec>,
    ),
    Insert(#[ephyra(gen = gens::int(0u8..=2))] u8, #[ephyra(gen = gens::int(0u8..=3))] u8, #[ephyra(gen = gens::option(gens::int(0i32..=3)))] Option<i32>),
    Upsert(#[ephyra(gen = gens::int(0u8..=2))] u8, #[ephyra(gen = gens::int(0u8..=3))] u8, #[ephyra(gen = gens::int(0i32..=3))] i32),
    SetAge(#[ephyra(gen = gens::int(0u8..=2))] u8, #[ephyra(gen = gens::int(0u8..=3))] u8, #[ephyra(gen = gens::int(0i32..=3))] i32),
    Delete(#[ephyra(gen = gens::int(0u8..=2))] u8, #[ephyra(gen = gens::int(0u8..=3))] u8),
    Link(#[ephyra(gen = gens::int(0u8..=2))] u8, #[ephyra(gen = gens::int(0u8..=3))] u8, #[ephyra(gen = gens::int(0u8..=3))] u8),
    Unlink(#[ephyra(gen = gens::int(0u8..=2))] u8, #[ephyra(gen = gens::int(0u8..=3))] u8),
    /// Create branch b1/b2 from a branch.
    Create(#[ephyra(gen = gens::int(1u8..=2))] u8, #[ephyra(gen = gens::int(0u8..=2))] u8),
    Merge(#[ephyra(gen = gens::int(0u8..=2))] u8, #[ephyra(gen = gens::int(0u8..=2))] u8),
    DeleteBranch(#[ephyra(gen = gens::int(1u8..=2))] u8),
}

#[derive(Clone, Debug, Arbitrary)]
pub struct Case {
    #[ephyra(gen = gens::vec(ephyra::any::<Op>()).len(3..=14))]
    pub ops: Vec<Op>,
}

// ---------- model ----------

#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct State {
    pub p: BTreeMap<String, Option<i32>>,
    pub k: BTreeMap<(String, String), Option<i32>>,
}

impl State {
    fn orphans(&self) -> bool {
        self.k.keys().any(|(f, t)| !self.p.contains_key(f) || !self.p.contains_key(t))
    }
    fn delete_person(&mut self, n: &str) {
        self.p.remove(n);
        self.k.retain(|(f, t), _| f != n && t != n);
    }
}

#[derive(Default)]
pub struct Model {
    /// Commit DAG: parents and state.
    commits: Vec<(Vec<usize>, State)>,
    heads: BTreeMap<String, usize>,
}

impl Model {
    fn new() -> Self {
        let mut m = Model::default();
        m.commits.push((vec![], State::default()));
        m.heads.insert("main".into(), 0);
        m
    }
    fn state(&self, b: &str) -> &State {
        &self.commits[self.heads[b]].1
    }
    fn commit(&mut self, b: &str, parents: Vec<usize>, s: State) {
        self.commits.push((parents, s));
        self.heads.insert(b.into(), self.commits.len() - 1);
    }
    /// write.changes: a write publishes one commit, or none when no value would
    /// change. A write the engine reports as publishing nothing must leave the state.
    fn step(&mut self, b: &str, s: State, committed: bool, at: &str) {
        if committed {
            self.advance(b, s);
        } else {
            assert_eq!(&s, self.state(b), "{at}: no commit published, but the model's state changed");
        }
    }

    fn advance(&mut self, b: &str, s: State) {
        let h = self.heads[b];
        self.commit(b, vec![h], s);
    }
    fn ancestors(&self, c: usize) -> BTreeSet<usize> {
        let mut out = BTreeSet::new();
        let mut stack = vec![c];
        while let Some(x) = stack.pop() {
            if out.insert(x) {
                stack.extend(self.commits[x].0.iter().copied());
            }
        }
        out
    }
    /// The best common ancestors: common ancestors no other common ancestor descends from.
    fn lcas(&self, a: usize, b: usize) -> Vec<usize> {
        let common: BTreeSet<usize> = self.ancestors(a).intersection(&self.ancestors(b)).copied().collect();
        common
            .iter()
            .copied()
            .filter(|c| !common.iter().any(|o| o != c && self.ancestors(*o).contains(c)))
            .collect()
    }
}

/// The model's answer to a load: the new state, or `None` for a refusal.
fn model_load(s: &State, mode: Mode, recs: &[Rec]) -> Option<State> {
    let mut seen_p = BTreeSet::new();
    let mut seen_e = BTreeSet::new();
    for r in recs {
        let fresh = match r {
            Rec::P(n, _) => seen_p.insert(name(*n)),
            Rec::E(f, t, _) => seen_e.insert((name(*f), name(*t))),
        };
        if !fresh {
            return None; // write:5 "Duplicate declared keys in one input are refused."
        }
    }
    let mut out = s.clone();
    let has_p = recs.iter().any(|r| matches!(r, Rec::P(..)));
    let has_e = recs.iter().any(|r| matches!(r, Rec::E(..)));
    if mode == Mode::Overwrite {
        if has_p {
            out.p.clear();
        }
        if has_e {
            out.k.clear();
        }
    }
    let value = |spec: Spec, old: Option<Option<i32>>| match (mode, spec) {
        (Mode::Upsert, Spec::Omit) => old.flatten(),
        (_, Spec::Val(v)) => Some(v),
        _ => None,
    };
    for r in recs {
        match r {
            Rec::P(n, spec) => {
                let key = name(*n);
                let old = out.p.get(&key).copied();
                if mode == Mode::Append && old.is_some() {
                    return None;
                }
                out.p.insert(key, value(*spec, old));
            }
            Rec::E(f, t, spec) => {
                let key = (name(*f), name(*t));
                let old = out.k.get(&key).copied();
                if mode == Mode::Append && old.is_some() {
                    return None;
                }
                out.k.insert(key, value(*spec, old));
            }
        }
    }
    // write:6: an edge without an endpoint is refused, kept or loaded.
    if out.orphans() {
        return None;
    }
    Some(out)
}

pub enum MergeModel {
    UpToDate,
    FastForward(usize),
    Merged(State),
    Refused,
    /// More than one best common ancestor: the rule picks one; only the result's validity is checked.
    Unpredicted,
}

fn model_merge(m: &Model, src: &str, dst: &str) -> MergeModel {
    let (s, d) = (m.heads[src], m.heads[dst]);
    if s == d || m.ancestors(d).contains(&s) {
        return MergeModel::UpToDate;
    }
    if m.ancestors(s).contains(&d) {
        return MergeModel::FastForward(s);
    }
    let lcas = m.lcas(s, d);
    if lcas.len() != 1 {
        return MergeModel::Unpredicted;
    }
    let (b, ss, ds) = (&m.commits[lcas[0]].1, &m.commits[s].1, &m.commits[d].1);
    fn three<K: Ord + Clone, V: PartialEq + Clone>(
        b: &BTreeMap<K, V>,
        s: &BTreeMap<K, V>,
        d: &BTreeMap<K, V>,
    ) -> Option<BTreeMap<K, V>> {
        let keys: BTreeSet<K> = b.keys().chain(s.keys()).chain(d.keys()).cloned().collect();
        let mut out = BTreeMap::new();
        for k in keys {
            let (bv, sv, dv) = (b.get(&k), s.get(&k), d.get(&k));
            let v = if sv == dv {
                sv
            } else if sv == bv {
                dv
            } else if dv == bv {
                sv
            } else {
                return None; // merge:2 divergent change
            };
            if let Some(v) = v {
                out.insert(k, v.clone());
            }
        }
        Some(out)
    }
    let (Some(p), Some(k)) = (three(&b.p, &ss.p, &ds.p), three(&b.k, &ss.k, &ds.k)) else {
        return MergeModel::Refused;
    };
    let merged = State { p, k };
    if merged.orphans() {
        return MergeModel::Refused; // merge:3 orphan_edge
    }
    MergeModel::Merged(merged)
}

// ---------- engine side ----------

pub fn rt() -> &'static tokio::runtime::Runtime {
    static RT: OnceLock<tokio::runtime::Runtime> = OnceLock::new();
    RT.get_or_init(|| tokio::runtime::Builder::new_multi_thread().worker_threads(4).enable_all().build().unwrap())
}

pub fn scratch(tag: &str) -> String {
    static N: AtomicU64 = AtomicU64::new(0);
    let dir = format!(
        "/tmp/claude-1000/s/902107036247/scratchpad/engine/{tag}-{}-{}",
        std::process::id(),
        N.fetch_add(1, Ordering::Relaxed)
    );
    let _ = std::fs::remove_dir_all(&dir);
    dir
}

pub async fn open(dir: &str) -> Session {
    Session::from_defaults(Arc::new(Omnigraph::init(dir, SCHEMA).await.unwrap()), SessionSettings::default())
}

pub fn record_json(r: &Rec) -> String {
    let data = |spec: &Spec, field: &str, mut obj: serde_json::Map<String, serde_json::Value>| {
        match spec {
            Spec::Omit => {}
            Spec::Null => {
                obj.insert(field.into(), serde_json::Value::Null);
            }
            Spec::Val(v) => {
                obj.insert(field.into(), (*v).into());
            }
        }
        serde_json::Value::Object(obj)
    };
    match r {
        Rec::P(n, spec) => {
            let mut obj = serde_json::Map::new();
            obj.insert("name".into(), name(*n).into());
            serde_json::json!({"type": "Person", "data": data(spec, "age", obj)}).to_string()
        }
        Rec::E(f, t, spec) => serde_json::json!({
            "edge": "Knows", "from": name(*f), "to": name(*t),
            "data": data(spec, "w", serde_json::Map::new())
        })
        .to_string(),
    }
}

/// The branch's rows, read through `export`.
pub async fn read_state(db: &Session, b: &str) -> State {
    let text = db.export_jsonl(b, &[]).await.unwrap_or_else(|e| panic!("export of {b} failed: {e}"));
    parse_export(&text)
}

pub fn parse_export(text: &str) -> State {
    let mut s = State::default();
    for line in text.lines().filter(|l| !l.trim().is_empty()) {
        let v: serde_json::Value = serde_json::from_str(line).unwrap();
        let int = |x: Option<&serde_json::Value>| x.and_then(|x| x.as_i64()).map(|x| x as i32);
        if v.get("type").and_then(|t| t.as_str()) == Some("Person") {
            let n = v["data"]["name"].as_str().unwrap().to_string();
            assert!(s.p.insert(n.clone(), int(v["data"].get("age"))).is_none(), "Person {n} exported twice: {text}");
        } else if v.get("edge").and_then(|t| t.as_str()) == Some("Knows") {
            let f = v["from"].as_str().unwrap_or_else(|| panic!("edge line without from: {line}")).to_string();
            let t = v["to"].as_str().unwrap().to_string();
            assert!(s.k.insert((f.clone(), t.clone()), int(v["data"].get("w"))).is_none(), "Knows {f}->{t} exported twice");
        } else {
            panic!("unexpected export line {line}");
        }
    }
    s
}

pub fn p(pairs: &[(&str, Literal)]) -> ParamMap {
    pairs.iter().map(|(k, v)| (k.to_string(), v.clone())).collect()
}
pub fn s(x: &str) -> Literal {
    Literal::String(x.into())
}
pub fn i(x: i32) -> Literal {
    Literal::Integer(i128::from(x))
}

async fn mutate(db: &Session, b: &str, q: &str, params: &ParamMap) -> omnigraph::error::Result<bool> {
    Ok(db.mutate_with_receipt(b, QUERIES, q, params).await?.commit.is_some())
}

async fn replay_feed(db: &Session, b: &str, page: usize) -> State {
    use omnigraph::changes::*;
    let mut st = State::default();
    let mut position = ChangeFeedPosition::Start(ChangeFeedStart::Beginning);
    let mut last_commit: Option<String> = None;
    let mut ids = BTreeSet::new();
    for _ in 0..10_000 {
        let got = db
            .poll_change_feed(ChangeFeedRequest {
                branch: (b != "main").then(|| b.to_string()),
                position: position.clone(),
                scope: ChangeFeedScope::default(),
                max_changes: Some(page),
                max_bytes: None,
                max_commits: None,
            })
            .await
            .unwrap_or_else(|e| panic!("poll of {b} failed: {e}"));
        for block in &got.blocks {
            let id = block.cause.graph_commit_id.clone();
            // A block cut by MidBlock continues under the same commit id.
            if last_commit.as_deref() != Some(id.as_str()) {
                assert!(ids.insert(id.clone()), "feed of {b} delivered commit {id} twice");
                if let Some(prev) = &last_commit {
                    assert_eq!(
                        block.cause.parent_commit_id.as_deref(),
                        Some(prev.as_str()),
                        "feed of {b} skipped a commit: block {id} does not follow {prev}"
                    );
                }
                last_commit = Some(id);
            }
            for c in &block.changes {
                let img = |i: &Option<EntityImage>| {
                    i.as_ref().map(|i| i.properties.clone()).unwrap_or_default()
                };
                let int = |m: &serde_json::Map<String, serde_json::Value>, k: &str| {
                    m.get(k).and_then(|v| v.as_i64()).map(|v| v as i32)
                };
                match c.kind {
                    ChangeEntityKind::Node => match c.op {
                        ChangeOpKind::Delete => {
                            st.p.remove(&c.id);
                        }
                        _ => {
                            st.p.insert(c.id.clone(), int(&img(&c.after), "age"));
                        }
                    },
                    ChangeEntityKind::Edge => {
                        let ends = c.after.as_ref().or(c.before.as_ref()).and_then(|i| i.endpoints.clone())
                            .unwrap_or_else(|| panic!("edge change without endpoints: {c:?}"));
                        let key = (ends.from, ends.to);
                        match c.op {
                            ChangeOpKind::Delete => {
                                st.k.remove(&key);
                            }
                            _ => {
                                st.k.insert(key, int(&img(&c.after), "w"));
                            }
                        }
                    }
                }
            }
        }
        match got.continuation {
            ChangeFeedContinuation::MidBlock { page_token } => position = ChangeFeedPosition::PageToken(page_token),
            ChangeFeedContinuation::AtBlockBoundary { cursor, caught_up } => {
                if caught_up {
                    return st;
                }
                position = ChangeFeedPosition::Cursor(cursor);
            }
        }
    }
    panic!("feed of {b} never caught up");
}

async fn run_case(case: Case) {
    let mut seen: BTreeSet<&str> = BTreeSet::new();
    let dir = scratch("model");
    let db = open(&dir).await;
    let mut m = Model::new();
    // A fixed start, so merges have history on both sides: a, b, c and a->b on main, and
    // b1, b2 forked from it.
    let seed = [Rec::P(0, Spec::Val(1)), Rec::P(1, Spec::Omit), Rec::P(2, Spec::Val(2)), Rec::E(0, 1, Spec::Val(0))];
    let data: String = seed.iter().map(|r| record_json(r) + "\n").collect();
    db.load("main", &data, LoadMode::Upsert).await.expect("seed load");
    let st = model_load(m.state("main"), Mode::Upsert, &seed).unwrap();
    m.advance("main", st);
    for b in ["b1", "b2"] {
        db.branch_create_from(ReadTarget::branch("main"), b).await.expect("seed branch");
        let h = m.heads["main"];
        m.heads.insert(b.into(), h);
    }
    for (step, op) in case.ops.iter().enumerate() {
        let at = format!("step {step} {op:?}");
        // The branches whose state the op may change.
        let mut touched: Vec<String> = vec!["main".into()];
        match op {
            Op::Load(b, mode, recs) => {
                let b = branch(*b);
                if !m.heads.contains_key(&b) {
                    continue;
                }
                let data: String = recs.iter().map(|r| record_json(r) + "\n").collect();
                let mode_e = match mode {
                    Mode::Append => LoadMode::Append,
                    Mode::Upsert => LoadMode::Upsert,
                    Mode::Replace => LoadMode::Replace,
                    Mode::Overwrite => LoadMode::Overwrite,
                };
                let got = db.load(&b, &data, mode_e).await;
                let want = model_load(m.state(&b), *mode, recs);
                match (&got, want) {
                    (Ok(_), Some(st)) => {
                        seen.insert("load ok");
                        m.advance(&b, st)
                    }
                    (Err(_), None) => {
                        seen.insert("load refused");
                    }
                    (Ok(_), None) => panic!("{at}: load succeeded, the model refuses it:\n{data}"),
                    (Err(e), Some(_)) => panic!("{at}: load refused, the model accepts it: {e}\n{data}"),
                }
                touched.push(b);
            }
            Op::Insert(b, n, age) => {
                let (b, n) = (branch(*b), name(*n));
                if !m.heads.contains_key(&b) {
                    continue;
                }
                let got = match age {
                    Some(a) => mutate(&db, &b, "ins_age", &p(&[("n", s(&n)), ("a", i(*a))])).await,
                    None => mutate(&db, &b, "ins", &p(&[("n", s(&n))])).await,
                };
                let exists = m.state(&b).p.contains_key(&n);
                match (&got, exists) {
                    (Ok(committed), false) => {
                        let mut st = m.state(&b).clone();
                        st.p.insert(n, *age);
                        m.step(&b, st, *committed, &at);
                    }
                    (Err(_), true) => {}
                    (Ok(_), true) => panic!("{at}: insert of an existing key succeeded"),
                    (Err(e), false) => panic!("{at}: insert refused: {e}"),
                }
                touched.push(b);
            }
            Op::Upsert(b, n, a) => {
                let (b, n) = (branch(*b), name(*n));
                if !m.heads.contains_key(&b) {
                    continue;
                }
                let committed = mutate(&db, &b, "ups", &p(&[("n", s(&n)), ("a", i(*a))])).await.unwrap_or_else(|e| panic!("{at}: {e}"));
                let mut st = m.state(&b).clone();
                st.p.insert(n, Some(*a));
                m.step(&b, st, committed, &at);
                touched.push(b);
            }
            Op::SetAge(b, n, a) => {
                let (b, n) = (branch(*b), name(*n));
                if !m.heads.contains_key(&b) {
                    continue;
                }
                let committed = mutate(&db, &b, "set_age", &p(&[("n", s(&n)), ("a", i(*a))])).await.unwrap_or_else(|e| panic!("{at}: {e}"));
                let mut st = m.state(&b).clone();
                if let Some(slot) = st.p.get_mut(&n) {
                    *slot = Some(*a);
                }
                m.step(&b, st, committed, &at);
                touched.push(b);
            }
            Op::Delete(b, n) => {
                let (b, n) = (branch(*b), name(*n));
                if !m.heads.contains_key(&b) {
                    continue;
                }
                let committed = mutate(&db, &b, "del", &p(&[("n", s(&n))])).await.unwrap_or_else(|e| panic!("{at}: {e}"));
                let mut st = m.state(&b).clone();
                st.delete_person(&n);
                m.step(&b, st, committed, &at);
                touched.push(b);
            }
            Op::Link(b, f, t) => {
                let (b, f, t) = (branch(*b), name(*f), name(*t));
                if !m.heads.contains_key(&b) {
                    continue;
                }
                let got = mutate(&db, &b, "link", &p(&[("f", s(&f)), ("t", s(&t))])).await;
                let st0 = m.state(&b);
                let ok = st0.p.contains_key(&f) && st0.p.contains_key(&t) && !st0.k.contains_key(&(f.clone(), t.clone()));
                match (&got, ok) {
                    (Ok(committed), true) => {
                        let mut st = st0.clone();
                        st.k.insert((f, t), None);
                        m.step(&b, st, *committed, &at);
                    }
                    (Err(_), false) => {}
                    (Ok(_), false) => panic!("{at}: edge insert succeeded, the model refuses it"),
                    (Err(e), true) => panic!("{at}: edge insert refused: {e}"),
                }
                touched.push(b);
            }
            Op::Unlink(b, f) => {
                let (b, f) = (branch(*b), name(*f));
                if !m.heads.contains_key(&b) {
                    continue;
                }
                let committed = mutate(&db, &b, "unlink", &p(&[("f", s(&f))])).await.unwrap_or_else(|e| panic!("{at}: {e}"));
                let mut st = m.state(&b).clone();
                st.k.retain(|(x, _), _| *x != f);
                m.step(&b, st, committed, &at);
                touched.push(b);
            }
            Op::Create(nb, from) => {
                let (nb, from) = (branch(*nb), branch(*from));
                if !m.heads.contains_key(&from) {
                    continue;
                }
                let got = db.branch_create_from(ReadTarget::branch(from.clone()), &nb).await;
                match (&got, m.heads.contains_key(&nb)) {
                    (Ok(_), false) => {
                        let h = m.heads[&from];
                        m.heads.insert(nb.clone(), h);
                    }
                    (Err(_), true) => {}
                    (Ok(_), true) => panic!("{at}: created a branch that exists"),
                    (Err(e), false) => panic!("{at}: branch create refused: {e}"),
                }
                touched.push(nb);
            }
            Op::DeleteBranch(b) => {
                let b = branch(*b);
                if !m.heads.contains_key(&b) {
                    continue;
                }
                db.branch_delete(&b).await.unwrap_or_else(|e| panic!("{at}: {e}"));
                m.heads.remove(&b);
            }
            Op::Merge(src, dst) => {
                let (src, dst) = (branch(*src), branch(*dst));
                if src == dst || !m.heads.contains_key(&src) || !m.heads.contains_key(&dst) {
                    continue;
                }
                let want = model_merge(&m, &src, &dst);
                let before = read_state(&db, &dst).await;
                let got = db.branch_merge(&src, &dst).await;
                match (want, got) {
                    (MergeModel::UpToDate, Ok(r)) => {
                        seen.insert("merge up to date");
                        assert_eq!(r.outcome, MergeOutcome::AlreadyUpToDate, "{at}");
                    }
                    (MergeModel::FastForward(h), Ok(r)) => {
                        let (d, st) = (m.heads[&dst], m.commits[h].1.clone());
                        if &st == m.state(&dst) {
                            // Contract merge.changes "or none"; merge.md "Already up to
                            // date: the target already contains the source changes". The
                            // engine fast-forwards and publishes an identical commit
                            // (repro_fast_forward_back_publishes_empty_commit). Accepted
                            // under its own label so the search keeps going.
                            seen.insert("KNOWN ff with no change");
                            assert!(
                                r.outcome == MergeOutcome::AlreadyUpToDate
                                    || (r.outcome == MergeOutcome::FastForward && r.commit.is_some()),
                                "{at}: {:?}",
                                r.outcome
                            );
                            if r.commit.is_some() {
                                m.commit(&dst, vec![d, h], st);
                            }
                        } else {
                            seen.insert("merge fast forward");
                            assert_eq!(r.outcome, MergeOutcome::FastForward, "{at}");
                            // merge.md: every publishing merge, a fast forward included,
                            // writes its own commit, whose merged parent is the source head.
                            m.commit(&dst, vec![d, h], st);
                        }
                    }
                    (MergeModel::Merged(st), Ok(r))
                        if r.outcome == MergeOutcome::AlreadyUpToDate && &st == m.state(&dst) =>
                    {
                        // write.changes: "none when no value would change". The source's
                        // commits changed nothing the target lacks, so no merge commit.
                        seen.insert("merge net zero");
                    }
                    (MergeModel::Merged(st), Ok(r)) => {
                        // merge.md: fast forward is decided by the target's state, not
                        // its head, so a diverged target whose state equals the base may
                        // fast-forward; the resulting state is checked below either way.
                        seen.insert(if r.outcome == MergeOutcome::FastForward { "merge ff by state" } else { "merge three-way" });
                        assert!(matches!(r.outcome, MergeOutcome::Merged | MergeOutcome::FastForward), "{at}: {:?}", r.outcome);
                        let (d, sh) = (m.heads[&dst], m.heads[&src]);
                        m.commit(&dst, vec![d, sh], st);
                    }
                    (MergeModel::Refused, Err(_)) => {
                        seen.insert("merge refused");
                    }
                    (MergeModel::Unpredicted, Ok(r)) => {
                        seen.insert("merge unpredicted");
                        let actual = read_state(&db, &dst).await;
                        assert!(!actual.orphans(), "{at}: merge left an orphan edge");
                        let (d, sh) = (m.heads[&dst], m.heads[&src]);
                        match r.outcome {
                            MergeOutcome::AlreadyUpToDate => {}
                            _ => m.commit(&dst, vec![d, sh], actual),
                        }
                    }
                    (MergeModel::Unpredicted, Err(_)) => {}
                    (MergeModel::Refused, Ok(r)) => {
                        let actual = read_state(&db, &dst).await;
                        panic!("{at}: merge {:?}, the model refuses it; before {before:?}, after {actual:?}", r.outcome)
                    }
                    (_, Err(e)) => panic!("{at}: merge refused, the model accepts it: {e}"),
                }
                touched.push(dst);
            }
        }
        touched.sort();
        touched.dedup();
        for b in touched.iter().filter(|b| m.heads.contains_key(*b)) {
            let got = read_state(&db, b).await;
            assert_eq!(&got, m.state(b), "{at}: state of {b}");
        }
    }
    // read:5: the feed follows first-parent history from the beginning, never skips a
    // commit, and each block is its commit's net change; replaying every block from an
    // empty graph rebuilds the head. Small pages exercise the page token.
    for b in m.heads.keys().cloned().collect::<Vec<_>>() {
        let replayed = replay_feed(&db, &b, (case.ops.len() % 3) + 1).await;
        assert_eq!(&replayed, m.state(&b), "change feed replay of {b}");
    }
    // Boundary, Copies: "`export` followed by `load` reproduces the ids, values and edges of
    // one branch at one commit."
    for b in m.heads.keys().cloned().collect::<Vec<_>>() {
        let text = db.export_jsonl(&b, &[]).await.unwrap();
        let copy_dir = scratch("copy");
        let copy = open(&copy_dir).await;
        if !text.trim().is_empty() {
            copy.load("main", &text, LoadMode::Overwrite)
                .await
                .unwrap_or_else(|e| panic!("reloading the export of {b} failed: {e}\n{text}"));
        }
        let again = copy.export_jsonl("main", &[]).await.unwrap();
        let mut a: Vec<&str> = text.lines().collect();
        let mut c: Vec<&str> = again.lines().collect();
        a.sort();
        c.sort();
        assert_eq!(c, a, "export/load round trip of {b} changed lines");
        let _ = std::fs::remove_dir_all(&copy_dir);
    }
    // E7: maintenance never changes an answer.
    if std::env::var("OG_MAINTAIN").map_or(true, |v| v != "0") {
        db.ensure_indices_as(None).await.unwrap_or_else(|e| panic!("index build: {e}"));
        db.optimize_as(None, omnigraph::db::OptimizeRequest::default())
            .await
            .unwrap_or_else(|e| panic!("optimize: {e}"));
        for b in m.heads.keys() {
            assert_eq!(&read_state(&db, b).await, m.state(b), "state of {b} after maintenance");
        }
    }
    for label in ["load ok", "load refused", "merge up to date", "merge fast forward", "merge three-way", "merge refused", "merge unpredicted", "merge net zero", "KNOWN ff with no change", "merge ff by state"] {
        ephyra::classify(seen.contains(label), label);
    }
    let _ = std::fs::remove_dir_all(&dir);
}

#[ephyra::test(tests = 300)]
fn branches_and_merges_match_the_model(case: Case) {
    rt().block_on(run_case(case));
}
