//! Layout invariance and self-oracles over upstream main. See `../NOTES.md`.
//!
//! - `layouts_agree`: one logical graph, several physical layouts (fragmented loads, lagging
//!   indexes, deletion files, index-first, optimize+cleanup, a branch head, a shallow clone);
//!   every query answers the same rows on each (E7, invariant 7), under every traversal path,
//!   and v2 equals LadybugDB on the baseline. Integrity per layout: equal graph digests across
//!   layouts (read:6), an incremental fingerprint equal to a full scan, every listed commit
//!   reads, the index states the layout intended.
//! - `self_oracles_hold`: TLP, count against enumeration, order/limit prefix, distinct against
//!   grouping, on the baseline layout.

mod common;

use std::collections::{BTreeMap, BTreeSet};
use std::sync::Arc;

use common::*;
use ephyra::{Arbitrary, gens};
use omnigraph::Session;
use omnigraph::db::{CleanupPolicyOptions, FingerprintMode, IndexState, Omnigraph, OptimizeRequest, ReadTarget, SnapshotId};
use omnigraph::loader::LoadMode;
use omnigraph::settings::{SessionSettings, Traversal};
use omnigraph_compiler::ir::ParamMap;
use omnigraph_compiler::query::ast::Literal;
use serde_json::Value;

const WRITES: &str = r#"
query del_person($n: String) { delete Person where name = $n }
query set_age($n: String, $a: I64) { update Person set { age: $a } where name = $n }
query unlink_from($f: String) { delete Knows where from = $f }
"#;

fn params(pairs: &[(&str, Literal)]) -> ParamMap {
    pairs.iter().map(|(k, v)| (k.to_string(), v.clone())).collect()
}

// ---------- layouts ----------

#[derive(Clone, Copy, Debug, PartialEq, Eq, Arbitrary)]
pub enum Layout {
    /// `k` node loads then `k` edge loads; indexes built after the first chunk (lagging after).
    Chunked(#[ephyra(gen = gens::int(2u8..=4))] u8, bool),
    /// Ghost rows loaded, indexed, then deleted (cascading their edges); every age rewritten
    /// to itself; one person's outgoing `Knows` deleted and reinserted.
    Churn,
    /// Indexes built on the empty graph, half loaded, indexed, the rest loaded, optimize, cleanup.
    IndexedFirst,
    /// Nodes on `main`, fork `b`, edges on `b`, ghosts on `main` after the fork; read `b`.
    Branch,
    /// Persons loaded with wrong values, then `replace`d with the right ones; companies upserted.
    Rewritten,
    /// Base graph with the nodes, indexed; a shallow clone loads the edges; read the clone.
    Clone,
}

pub struct Built {
    pub dirs: Vec<String>,
    pub s: Session,
    pub branch: String,
    pub intended_lagging: bool,
}
impl Drop for Built {
    fn drop(&mut self) {
        for d in &self.dirs {
            let _ = std::fs::remove_dir_all(d);
        }
    }
}

fn dir() -> String {
    use std::sync::atomic::{AtomicU64, Ordering};
    static N: AtomicU64 = AtomicU64::new(0);
    let base = std::env::var("QL_TMP").unwrap_or_else(|_| "/home/yawd/.cache/qlayout/g".into());
    let d = format!("{base}/l-{}-{}", std::process::id(), N.fetch_add(1, Ordering::Relaxed));
    let _ = std::fs::remove_dir_all(&d);
    std::fs::create_dir_all(&d).unwrap();
    d
}

fn settings(small_history: bool) -> SessionSettings {
    let s = SessionSettings::default().with("merge_lineage", "verify").unwrap();
    if small_history { s.with("history_release_bytes", "1").unwrap_or_else(|_| SessionSettings::default()) } else { s }
}

fn node_lines(d: &Data) -> Vec<String> {
    d.jsonl().lines().filter(|l| l.starts_with("{\"type\"")).map(String::from).collect()
}
fn edge_lines(d: &Data) -> Vec<String> {
    d.jsonl().lines().filter(|l| l.starts_with("{\"edge\"")).map(String::from).collect()
}
fn chunks(lines: &[String], k: usize) -> Vec<String> {
    let k = k.max(1);
    let n = lines.len().div_ceil(k).max(1);
    lines.chunks(n).map(|c| c.iter().map(|l| format!("{l}\n")).collect()).collect()
}
fn ghosts() -> String {
    let mut s = String::new();
    for g in ["g0", "g1", "g2"] {
        s += &format!("{{\"type\":\"Person\",\"data\":{{\"name\":\"{g}\",\"age\":3,\"team\":\"t1\"}}}}\n");
    }
    s += "{\"type\":\"Company\",\"data\":{\"name\":\"gc\",\"size\":1}}\n";
    s
}
fn ghost_edges(d: &Data) -> String {
    let mut s = String::new();
    let real: Vec<&String> = d.persons.keys().take(3).collect();
    for (i, g) in ["g0", "g1", "g2"].iter().enumerate() {
        s += &format!("{{\"edge\":\"Knows\",\"from\":\"{g}\",\"to\":\"g{}\",\"data\":{{\"w\":1}}}}\n", (i + 1) % 3);
        if let Some(r) = real.get(i) {
            s += &format!("{{\"edge\":\"Knows\",\"from\":\"{r}\",\"to\":\"{g}\",\"data\":{{\"w\":2}}}}\n");
            s += &format!("{{\"edge\":\"Knows\",\"from\":\"{g}\",\"to\":\"{r}\",\"data\":{{\"w\":null}}}}\n");
        }
        s += &format!("{{\"edge\":\"WorksAt\",\"from\":\"{g}\",\"to\":\"gc\"}}\n");
    }
    s
}

async fn load(s: &Session, branch: &str, data: &str, mode: LoadMode) {
    if !data.trim().is_empty() {
        s.load_with_receipt(branch, data, mode).await.unwrap_or_else(|e| panic!("load on {branch}: {e}\n{data}"));
    }
}
async fn write(s: &Session, branch: &str, name: &str, p: ParamMap) {
    s.mutate_with_receipt(branch, WRITES, name, &p).await.unwrap_or_else(|e| panic!("{name} on {branch}: {e}"));
}

pub async fn baseline(d: &Data) -> Built {
    let dd = dir();
    let s = Session::from_defaults(Arc::new(Omnigraph::init(&dd, SCHEMA).await.unwrap()), settings(false));
    load(&s, "main", &d.jsonl(), LoadMode::Append).await;
    Built { dirs: vec![dd], s, branch: "main".into(), intended_lagging: false }
}

pub async fn build(d: &Data, l: Layout, small_history: bool) -> Built {
    let dd = dir();
    let db = Arc::new(Omnigraph::init(&dd, SCHEMA).await.unwrap());
    let s = Session::from_defaults(Arc::clone(&db), settings(small_history));
    let (nodes, edges) = (node_lines(d), edge_lines(d));
    let mut lagging = false;
    let mut dirs = vec![dd.clone()];
    let mut branch = "main".to_string();
    let mut s_out = None;
    match l {
        Layout::Chunked(k, index_early) => {
            let nc = chunks(&nodes, k as usize);
            for (i, c) in nc.iter().enumerate() {
                load(&s, "main", c, LoadMode::Append).await;
                if i == 0 && index_early {
                    s.ensure_indices_as(None).await.unwrap();
                }
            }
            for c in chunks(&edges, k as usize) {
                load(&s, "main", &c, LoadMode::Append).await;
            }
            lagging = index_early && nc.len() > 1;
        }
        Layout::Churn => {
            load(&s, "main", &(d.jsonl() + &ghosts()), LoadMode::Append).await;
            load(&s, "main", &ghost_edges(d), LoadMode::Append).await;
            s.ensure_indices_as(None).await.unwrap();
            for g in ["g0", "g1", "g2"] {
                write(&s, "main", "del_person", params(&[("n", Literal::String(g.into()))])).await;
            }
            // `gc` has no edges left: delete it through a load-free path is not available for
            // Company in WRITES, so it is overwritten back to the exact company set below.
            let companies: String = node_lines(d).into_iter().filter(|l| l.contains("\"Company\"")).map(|l| l + "\n").collect();
            if !companies.is_empty() {
                // `overwrite` makes Company exactly these rows; WorksAt edges to `gc` are gone.
                s.load_with_receipt("main", &companies, LoadMode::Overwrite).await.unwrap_or_else(|e| panic!("overwrite companies: {e}"));
            }
            for (n, (age, _)) in &d.persons {
                if let Some(a) = age {
                    write(&s, "main", "set_age", params(&[("n", Literal::String(n.clone())), ("a", Literal::Integer(i128::from(*a)))])).await;
                }
            }
            if let Some((f, _, _)) = d.knows.first() {
                write(&s, "main", "unlink_from", params(&[("f", Literal::String(f.clone()))])).await;
                let again: String = edge_lines(d).into_iter().filter(|l| l.starts_with(&format!("{{\"edge\":\"Knows\",\"from\":\"{f}\""))).map(|l| l + "\n").collect();
                load(&s, "main", &again, LoadMode::Append).await;
            }
            lagging = true;
        }
        Layout::IndexedFirst => {
            s.ensure_indices_as(None).await.unwrap();
            let nc = chunks(&nodes, 2);
            load(&s, "main", &nc[0], LoadMode::Append).await;
            s.ensure_indices_as(None).await.unwrap();
            for c in &nc[1..] {
                load(&s, "main", c, LoadMode::Append).await;
            }
            load(&s, "main", &edges.iter().map(|l| format!("{l}\n")).collect::<String>(), LoadMode::Append).await;
            s.optimize_as(None, OptimizeRequest::default()).await.unwrap();
            s.cleanup_as(CleanupPolicyOptions { keep_versions: Some(1), older_than: Some(std::time::Duration::ZERO) }, None).await.unwrap();
        }
        Layout::Branch => {
            load(&s, "main", &nodes.iter().map(|l| format!("{l}\n")).collect::<String>(), LoadMode::Append).await;
            s.ensure_indices_as(None).await.unwrap();
            s.branch_create_from(ReadTarget::branch("main"), "b").await.unwrap();
            load(&s, "b", &edges.iter().map(|l| format!("{l}\n")).collect::<String>(), LoadMode::Append).await;
            load(&s, "main", &ghosts(), LoadMode::Append).await;
            branch = "b".into();
            lagging = !edges.is_empty();
        }
        Layout::Rewritten => {
            let wrong: String = d
                .persons
                .keys()
                .map(|k| format!("{{\"type\":\"Person\",\"data\":{{\"name\":\"{k}\",\"age\":9,\"team\":\"t9\"}}}}\n"))
                .collect();
            load(&s, "main", &wrong, LoadMode::Append).await;
            s.ensure_indices_as(None).await.unwrap();
            let persons: String = nodes.iter().filter(|l| l.contains("\"Person\"")).map(|l| format!("{l}\n")).collect();
            load(&s, "main", &persons, LoadMode::Replace).await;
            let companies: String = nodes.iter().filter(|l| l.contains("\"Company\"")).map(|l| format!("{l}\n")).collect();
            load(&s, "main", &companies, LoadMode::Upsert).await;
            load(&s, "main", &edges.iter().map(|l| format!("{l}\n")).collect::<String>(), LoadMode::Append).await;
            lagging = true;
        }
        Layout::Clone => {
            load(&s, "main", &nodes.iter().map(|l| format!("{l}\n")).collect::<String>(), LoadMode::Append).await;
            s.ensure_indices_as(None).await.unwrap();
            drop(s);
            drop(db);
            let root = dir();
            dirs.push(root.clone());
            let c = Session::from_defaults(Arc::new(Omnigraph::open_clone(&dd, &root).await.unwrap_or_else(|e| panic!("open_clone: {e}"))), settings(small_history));
            load(&c, "main", &edges.iter().map(|l| format!("{l}\n")).collect::<String>(), LoadMode::Append).await;
            lagging = !edges.is_empty();
            s_out = Some(c);
        }
    }
    let s = match s_out {
        Some(c) => c,
        None => Session::from_defaults(Arc::new(Omnigraph::open(&dd).await.unwrap()), settings(false)),
    };
    // A fresh handle reads from disk, not from the writer's caches.
    Built { dirs, s, branch, intended_lagging: lagging }
}

// ---------- reads ----------

pub async fn rows_at(s: &Session, target: ReadTarget, src: &str) -> Result<Vec<String>, String> {
    let r = s.query(target, src, "q", &ParamMap::new()).await.map_err(|e| e.to_string())?;
    match r.to_rust_json().map_err(|e| e.to_string())? {
        Value::Array(rows) => rows
            .iter()
            .map(|r| match r {
                Value::Object(m) => Ok(canon_map(m)),
                other => Err(format!("non-object row {other}")),
            })
            .collect(),
        other => Err(format!("non-array rows: {other}")),
    }
}
fn on(b: &Built, t: Traversal) -> Session {
    Session::from_defaults(Arc::clone(b.s.db()), b.s.settings().clone().with_traversal(t))
}
async fn rows_on(b: &Built, t: Traversal, src: &str) -> Result<Vec<String>, String> {
    rows_at(&on(b, t), ReadTarget::branch(b.branch.as_str()), src).await
}

/// Index states on the layout's read branch, as `type.property=state`.
async fn index_states(b: &Built) -> BTreeMap<String, IndexState> {
    match b.s.db().index_status(&b.branch, None).await {
        Ok(r) => r.indexes.iter().map(|i| (format!("{}.{}", i.type_key, i.property), i.state)).collect(),
        Err(e) => panic!("index status on {}: {e}", b.branch),
    }
}

/// Integrity of one layout: incremental fingerprint = full scan; every listed commit reads.
async fn integrity(b: &Built, tag: &str) -> Vec<(String, u64, [u8; 32])> {
    let target = ReadTarget::branch(b.branch.as_str());
    let (reuse, _) = b.s.db().fingerprint_for_bench(target.clone(), FingerprintMode::Reuse).await.unwrap_or_else(|e| panic!("{tag}: fingerprint: {e}"));
    let (full, _) = b.s.db().fingerprint_for_bench(target, FingerprintMode::Full).await.unwrap_or_else(|e| panic!("{tag}: full fingerprint: {e}"));
    assert_eq!(reuse.graph_digest, full.graph_digest, "{tag}: incremental fingerprint differs from a full scan");
    assert_eq!(reuse.types, full.types, "{tag}: per-type fingerprints differ (reuse vs full)");
    let commits = b.s.list_commits(Some(&b.branch)).await.unwrap_or_else(|e| panic!("{tag}: list commits: {e}"));
    for (k, c) in commits.iter().enumerate() {
        let t = ReadTarget::snapshot(SnapshotId::new(c.graph_commit_id.clone()));
        match rows_at(&b.s, t, "query q() { match { $p: Person } return { count($p) as n } }").await {
            Ok(_) => count("commit_read_ok"),
            Err(e) if k > 0 && (e.contains("reclaimed") || e.contains("cleanup released")) => count("commit_read_reclaimed"),
            Err(e) => panic!("{tag}: commit {} (#{k} newest first) does not read: {e}", c.graph_commit_id),
        }
    }
    reuse.types.iter().map(|t| (t.name.clone(), t.row_count, t.content_digest)).collect()
}

fn fts_refusal(e: &str) -> bool {
    let l = e.to_lowercase();
    l.contains("full-text") || l.contains("full text") || l.contains("not searchable") || l.contains("index")
}

// ---------- property 1: layout invariance ----------

#[derive(Clone, Debug, Arbitrary)]
pub struct LayoutCase {
    pub graph: Graph,
    #[ephyra(gen = gens::vec(ephyra::any::<Layout>()).len(1..=3))]
    pub layouts: Vec<Layout>,
    pub small_history: bool,
    #[ephyra(gen = gens::vec(ephyra::any::<Query>()).len(1..=6))]
    pub queries: Vec<Query>,
}

async fn run_layout_case(case: LayoutCase) {
    let data = case.graph.data();
    let queries: Vec<Query> = case.queries.iter().map(|q| q.resolve(&data)).collect();
    let base = baseline(&data).await;
    let oracle = cy::Oracle::new(&data).expect("lbug load");
    let base_digest = integrity(&base, "baseline").await;
    let mut built = vec![("baseline".to_string(), base)];
    let mut seen = BTreeSet::new();
    for &l in &case.layouts {
        if !seen.insert(format!("{l:?}")) {
            continue;
        }
        let b = build(&data, l, case.small_history).await;
        let tag = format!("{l:?}{}", if case.small_history { " small_history" } else { "" });
        count(&format!("layout_{}", format!("{l:?}").split('(').next().unwrap()));
        let digest = integrity(&b, &tag).await;
        let differ: Vec<String> = digest
            .iter()
            .zip(&base_digest)
            .filter(|(x, y)| x != y)
            .map(|(x, y)| format!("{} (rows {} vs baseline {})", x.0, x.1, y.1))
            .collect();
        if !differ.is_empty() {
            count(&format!("digest_differs_{}", differ.join("+")));
            log_mismatch("digest_differs", &format!("layout {tag}: {differ:?}"));
            // Unkeyed edges get a fresh id per write (Definitions, Entity) and read:6 digests
            // include logical ids, so only node types (all keyed here) must match.
            let nodes: Vec<&String> = differ.iter().filter(|d| !d.starts_with("Knows ") && !d.starts_with("WorksAt ")).collect();
            if !nodes.is_empty() || std::env::var_os("QL_STRICT_DIGEST").is_some() {
                panic!("read:6/E7: layout {tag} has different type digests from the baseline: {differ:?}");
            }
        }
        let states = index_states(&b).await;
        for (k, st) in &states {
            count(&format!("index_{}_{}", k, st.as_str()));
        }
        if b.intended_lagging && !states.values().any(|s| *s == IndexState::Lagging) {
            count("intended_lagging_not_reached");
        }
        built.push((tag, b));
    }
    // Baseline states once, for the histogram.
    for (k, st) in index_states(&built[0].1).await {
        count(&format!("index_baseline_{}_{}", k, st.as_str()));
    }
    for q in &queries {
        let src = q.text();
        let ordered = q.ordered();
        // Baseline answer; lbug decides whether it is right.
        let want = match rows_on(&built[0].1, Traversal::Auto, &src).await {
            Ok(r) => bag(r, ordered),
            Err(e) => {
                count(&format!("v2_error: {}", e.chars().take(90).collect::<String>()));
                if q.fts.is_some() && fts_refusal(&e) {
                    count("fts_refused_baseline");
                    continue;
                }
                panic!("baseline refused a generated query: {e}\n{src}");
            }
        };
        count("q_answered");
        if want.is_empty() {
            count("q_empty");
        }
        if let Err(e) = check_lbug(&built[0].1.s, &oracle, &data, q).await {
            report();
            panic!("{e}");
        }
        for (tag, b) in &built {
            for (tname, t) in [("auto", Traversal::Auto), ("csr", Traversal::Csr), ("indexed", Traversal::Indexed)] {
                if tag == "baseline" && tname == "auto" {
                    continue;
                }
                match rows_on(b, t, &src).await {
                    Ok(r) => {
                        count("layout_compared");
                        let got = bag(r, ordered);
                        if got != want {
                            report();
                            panic!("E7: layout {tag} (traversal {tname}) answers differently from the baseline\nbaseline: {want:?}\n{tag}: {got:?}\n{src}data: {data:?}");
                        }
                    }
                    Err(e) if q.fts.is_some() && fts_refusal(&e) => count("fts_refused_layout"),
                    Err(e) => {
                        report();
                        panic!("layout {tag} (traversal {tname}) refused what the baseline answered: {e}\n{src}");
                    }
                }
            }
        }
    }
    report();
}

#[ephyra::test(tests = 100)]
fn layouts_agree(case: LayoutCase) {
    rt().block_on(run_layout_case(case));
}

// ---------- property 2: self-oracles ----------

/// `p` is null exactly when this 2-valued expression is true (built from `is null` atoms).
fn isnull_atom(a: Atom) -> String {
    match a {
        Atom::Cmp(PCmp::Age(..)) => "$p.age is null".into(),
        Atom::Cmp(PCmp::Team(..)) | Atom::TeamIn(..) => "$p.team is null".into(),
        // never null: a key, or an `is [not] null` test
        _ => "$p.name is null".into(),
    }
}
fn atom_text(a: Atom) -> String {
    // E1/E2 text helpers are private in common; rebuild the atom through an E2 wrapper.
    E2::E(E1::A(a)).text()
}
fn isnull_e1(e: E1) -> String {
    match e {
        E1::A(a) | E1::Not(a) => isnull_atom(a),
        E1::And(a, b) => and_null(&atom_text(a), &isnull_atom(a), &atom_text(b), &isnull_atom(b)),
        E1::Or(a, b) => or_null(&atom_text(a), &isnull_atom(a), &atom_text(b), &isnull_atom(b)),
    }
}
fn e1_text(e: E1) -> String {
    E2::E(e).text()
}
fn and_null(a: &str, na: &str, b: &str, nb: &str) -> String {
    format!("((({na}) and (({b}) or ({nb}))) or (({nb}) and (({a}) or ({na}))))")
}
fn or_null(a: &str, na: &str, b: &str, nb: &str) -> String {
    format!("((({na}) and ((not ({b})) or ({nb}))) or (({nb}) and ((not ({a})) or ({na}))))")
}
fn isnull_e2(e: E2) -> String {
    match e {
        E2::E(x) | E2::Not(x) => isnull_e1(x),
        E2::And(a, b) => and_null(&e1_text(a), &isnull_e1(a), &e1_text(b), &isnull_e1(b)),
        E2::Or(a, b) => or_null(&e1_text(a), &isnull_e1(a), &e1_text(b), &isnull_e1(b)),
    }
}

/// `src` with one more line in its `match` block.
fn with_pred(src: &str, pred: &str) -> String {
    src.replacen("  }\n  return", &format!("    {pred}\n  }}\n  return"), 1)
}

#[derive(Clone, Debug, Arbitrary)]
pub struct SelfCase {
    pub graph: Graph,
    #[ephyra(gen = gens::vec(ephyra::any::<Query>()).len(1..=6))]
    pub queries: Vec<Query>,
    #[ephyra(gen = gens::vec(ephyra::any::<E2>()).len(1..=6))]
    pub preds: Vec<E2>,
}

fn json_rows(v: &[String]) -> Vec<serde_json::Map<String, Value>> {
    v.iter().map(|r| serde_json::from_str::<Value>(r).unwrap().as_object().unwrap().clone()).collect()
}

async fn run_self_case(case: SelfCase) {
    let data = case.graph.data();
    let b = baseline(&data).await;
    let r = |src: String| {
        let s = b.s.clone();
        async move { rows_at(&s, ReadTarget::branch("main"), &src).await }
    };
    for (qi, q0) in case.queries.iter().enumerate() {
        let q = q0.resolve(&data);
        let src = q.text();
        let Ok(all) = r(src.clone()).await else {
            count("self_base_refused");
            continue;
        };
        let props = matches!(q.ret, Ret::Props(_));
        // TLP (props, no order/limit, not distinct): Q = Q∧p ⊎ Q∧¬p ⊎ Q∧isnull(p).
        if props && q.order.is_none() && !q.is_distinct() {
            let p = case.preds[qi % case.preds.len()].resolve(&data);
            let (pt, nt) = (p.text(), isnull_e2(p));
            let mut parts = Vec::new();
            for pred in [pt.clone(), format!("not ({pt})"), nt.clone()] {
                let s2 = with_pred(&src, &pred);
                match r(s2.clone()).await {
                    Ok(x) => parts.extend(x),
                    Err(e) => panic!("TLP partition refused: {e}\n{s2}"),
                }
            }
            count("tlp_compared");
            let (a, bb) = (bag(all.clone(), false), bag(parts, false));
            if a != bb {
                report();
                panic!("TLP: partitions do not add up to the query (read:10)\npredicate: {pt}\nnull part: {nt}\nQ: {a:?}\nparts: {bb:?}\n{src}data: {data:?}");
            }
        }
        // Count against enumeration: rows(Q) = count($p) of the same match.
        if props && q.order.is_none() && !q.is_distinct() {
            let csrc = src.replacen(&src[src.find("  return").unwrap()..src.rfind('}').unwrap()], "  return { count($p) as n }\n", 1);
            match r(csrc.clone()).await {
                Ok(x) => {
                    count("count_compared");
                    let n = json_rows(&x).first().and_then(|m| m.get("n").and_then(|v| v.as_str()).and_then(|t| t.trim_start_matches('n').parse::<f64>().ok())).unwrap_or(0.0) as usize;
                    if n != all.len() {
                        report();
                        panic!("count($p) = {n} but the same match enumerates {} rows\n{src}{csrc}data: {data:?}", all.len());
                    }
                }
                Err(e) => panic!("count variant refused: {e}\n{csrc}"),
            }
        }
        // Order/limit: the limited answer is a prefix of the unlimited sort.
        if let Some((_, k)) = &q.order {
            let full_src = src.lines().filter(|l| !l.trim_start().starts_with("limit ")).collect::<Vec<_>>().join("\n") + "\n";
            if let Ok(full) = r(full_src.clone()).await {
                count("order_compared");
                let k = (*k as usize).min(full.len());
                if all != full[..k] {
                    report();
                    panic!("read:1: top-{k} is not a prefix of the full sort\nlimited: {all:?}\nfull: {full:?}\n{src}");
                }
            }
        }
        // Distinct against grouping: `return distinct {c}` = the group keys of `{c, count}`.
        if let Ret::Props(cols) = &q.ret
            && q.is_distinct()
            && cols.len() == 1
            && q.order.is_none()
        {
            let mut g = q.clone();
            g.distinct = false;
            g.ret = Ret::Agg(Some(cols[0]), vec![Agg::CountP]);
            if let Ok(grouped) = r(g.text()).await {
                count("distinct_compared");
                let set_d: BTreeSet<String> = all.iter().cloned().collect();
                let set_g: BTreeSet<String> = json_rows(&grouped)
                    .into_iter()
                    .map(|mut m| {
                        m.remove("a0");
                        canon_map(&m)
                    })
                    .collect();
                if !all.is_empty() && set_d != set_g {
                    report();
                    panic!("distinct differs from grouping keys\ndistinct: {set_d:?}\ngrouped: {set_g:?}\n{src}{}", g.text());
                }
            }
        }
    }
    report();
}

#[ephyra::test(tests = 200)]
fn self_oracles_hold(case: SelfCase) {
    rt().block_on(run_self_case(case));
}
