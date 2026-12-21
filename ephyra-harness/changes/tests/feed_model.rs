//! Change feed against the graph's own history. See `../NOTES.md`.
//!
//! A case is a random sequence of graph operations over `main`, `b1` and `b2`, interleaved
//! with consumers that subscribe to a branch (baseline, `after:<commit>`, `beginning`, `now`)
//! and poll it with random page sizes. After every operation the harness records the export
//! of every branch head under that head's commit id, so the state at a commit is known
//! without a reference engine.
//!
//! Each consumer folds the blocks it receives onto its starting state. Checked per block:
//! - its first parent is the commit the consumer last applied (first-parent order, nothing
//!   skipped or repeated; `read:5`);
//! - every change is well formed against the folded state (insert of an absent entity with an
//!   `after`; update with `before` equal to the folded image and an `after`; delete with
//!   `before` equal to the folded image) (`read:5`, net change against the first parent);
//! - after applying it, the folded state equals the recorded state at that commit.
//!
//! A poll that reaches `caught_up` must end at the branch head. A baseline's snapshot must
//! equal the recorded state at its commit, and its cursor resume right after it (`read:7`).
//! Polling a saved cursor again must deliver the same blocks, byte for byte. A poll may
//! refuse only when the contract names a reason: history reclaimed by `cleanup`, a schema
//! change in range, or the branch deleted or recreated since the cursor; never a silent gap.

use std::collections::{BTreeMap, HashMap};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, OnceLock};

use ephyra::{Arbitrary, gens};
use omnigraph::Session;
use omnigraph::changes::{
    ChangeFeedContinuation, ChangeFeedPosition, ChangeFeedRequest, ChangeFeedScope, ChangeFeedStart, ChangeOpKind,
    GraphChangeBlock, GraphEntityChange,
};
use omnigraph::db::{CleanupPolicyOptions, Omnigraph, OptimizeRequest, ReadTarget};
use omnigraph::loader::LoadMode;
use omnigraph::settings::SessionSettings;
use omnigraph_compiler::ir::ParamMap;
use omnigraph_compiler::query::ast::Literal;
use serde_json::Value;

pub const SCHEMA: &str = "node Person {\n  name: String @key\n  age: I32?\n}\n\
edge Knows: Person -> Person {\n  @key(@src, @dst)\n  w: I32?\n}\n";
pub const SCHEMA_CITY: &str = "node Person {\n  name: String @key\n  age: I32?\n  city: String?\n}\n\
edge Knows: Person -> Person {\n  @key(@src, @dst)\n  w: I32?\n}\n";

pub const QUERIES: &str = r#"
query ins_age($n: String, $a: I32) { insert Person { name: $n, age: $a } }
query ups($n: String, $a: I32) { upsert Person { name: $n, age: $a } }
query set_age($n: String, $a: I32) { update Person set { age: $a } where name = $n }
query del($n: String) { delete Person where name = $n }
query link($f: String, $t: String) { insert Knows { from: $f, to: $t } }
query unlink($f: String) { delete Knows where from = $f }
"#;

const NAMES: &[&str] = &["a", "b", "c", "d"];
const BRANCHES: &[&str] = &["main", "b1", "b2"];

fn name(i: u8) -> &'static str {
    NAMES[i as usize % NAMES.len()]
}
fn branch(i: u8) -> &'static str {
    BRANCHES[i as usize % BRANCHES.len()]
}

// ---------- generated input ----------

#[derive(Clone, Copy, Debug, PartialEq, Eq, Arbitrary)]
pub enum Mode {
    Append,
    Upsert,
    Replace,
    Overwrite,
}

#[derive(Clone, Debug, PartialEq, Eq, Arbitrary)]
pub enum Rec {
    P(#[ephyra(gen = gens::int(0u8..=3))] u8, #[ephyra(gen = gens::option(gens::int(0i32..=3)))] Option<i32>),
    E(#[ephyra(gen = gens::int(0u8..=3))] u8, #[ephyra(gen = gens::int(0u8..=3))] u8),
}

#[derive(Clone, Debug, PartialEq, Eq, Arbitrary)]
pub enum Op {
    Load(
        #[ephyra(gen = gens::int(0u8..=2))] u8,
        Mode,
        #[ephyra(gen = gens::vec(ephyra::any::<Rec>()).len(1..=4))] Vec<Rec>,
    ),
    Insert(#[ephyra(gen = gens::int(0u8..=2))] u8, #[ephyra(gen = gens::int(0u8..=3))] u8, #[ephyra(gen = gens::int(0i32..=3))] i32),
    Upsert(#[ephyra(gen = gens::int(0u8..=2))] u8, #[ephyra(gen = gens::int(0u8..=3))] u8, #[ephyra(gen = gens::int(0i32..=3))] i32),
    SetAge(#[ephyra(gen = gens::int(0u8..=2))] u8, #[ephyra(gen = gens::int(0u8..=3))] u8, #[ephyra(gen = gens::int(0i32..=3))] i32),
    Delete(#[ephyra(gen = gens::int(0u8..=2))] u8, #[ephyra(gen = gens::int(0u8..=3))] u8),
    Link(#[ephyra(gen = gens::int(0u8..=2))] u8, #[ephyra(gen = gens::int(0u8..=3))] u8, #[ephyra(gen = gens::int(0u8..=3))] u8),
    Unlink(#[ephyra(gen = gens::int(0u8..=2))] u8, #[ephyra(gen = gens::int(0u8..=3))] u8),
    Create(#[ephyra(gen = gens::int(1u8..=2))] u8, #[ephyra(gen = gens::int(0u8..=2))] u8),
    DeleteBranch(#[ephyra(gen = gens::int(1u8..=2))] u8),
    Merge(#[ephyra(gen = gens::int(0u8..=2))] u8, #[ephyra(gen = gens::int(0u8..=2))] u8),
    Optimize,
    Indexes,
    /// `false`: keep every version; `true`: keep one, no age.
    Cleanup(bool),
    /// Apply the schema without (`false`) or with (`true`) `city`.
    Schema(bool),
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Arbitrary)]
pub enum Start {
    Baseline,
    /// After the n-th newest commit of the branch's first-parent list (modulo its length).
    After(#[ephyra(gen = gens::int(0u8..=7))] u8),
    Beginning,
    Now,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Arbitrary)]
pub struct Paging {
    #[ephyra(gen = gens::option(gens::int(1usize..=4)))]
    pub max_changes: Option<usize>,
    #[ephyra(gen = gens::option(gens::int(1usize..=3)))]
    pub max_commits: Option<usize>,
}

#[derive(Clone, Debug, PartialEq, Eq, Arbitrary)]
pub enum Step {
    Op(Op),
    /// A second door to operations, so they make up about half the steps.
    Write(Op),
    Subscribe(#[ephyra(gen = gens::int(0u8..=2))] u8, Start),
    Poll(#[ephyra(gen = gens::int(0u8..=7))] u8, Paging),
    /// Poll a consumer's previous starting cursor again; the overlap must be identical.
    Repoll(#[ephyra(gen = gens::int(0u8..=7))] u8, Paging),
}

#[derive(Clone, Debug, Arbitrary)]
pub struct Case {
    #[ephyra(gen = gens::vec(ephyra::any::<Step>()).len(3..=18))]
    pub steps: Vec<Step>,
    pub end_paging: Paging,
    /// Start with `b1` and `b2` forked. Without them a schema apply is admitted (`D6`).
    pub forks: bool,
}

// ---------- engine side ----------

fn scratch(tag: &str) -> String {
    static N: AtomicU64 = AtomicU64::new(0);
    let dir = format!(
        "/tmp/claude-1000/s/902107036247/scratchpad/changes/{tag}-{}-{}",
        std::process::id(),
        N.fetch_add(1, Ordering::Relaxed)
    );
    let _ = std::fs::remove_dir_all(&dir);
    dir
}

fn record_json(r: &Rec) -> String {
    match r {
        Rec::P(n, a) => {
            let mut data = serde_json::Map::new();
            data.insert("name".into(), name(*n).into());
            if let Some(a) = a {
                data.insert("age".into(), (*a).into());
            }
            serde_json::json!({"type": "Person", "data": data}).to_string()
        }
        Rec::E(f, t) => serde_json::json!({"edge": "Knows", "from": name(*f), "to": name(*t), "data": {}}).to_string(),
    }
}

fn p(pairs: &[(&str, Literal)]) -> ParamMap {
    pairs.iter().map(|(k, v)| (k.to_string(), v.clone())).collect()
}
fn s(x: &str) -> Literal {
    Literal::String(x.into())
}
fn i(x: i32) -> Literal {
    Literal::Integer(i128::from(x))
}

async fn run_op(db: &Session, op: &Op) -> Result<(), String> {
    let res: omnigraph::error::Result<()> = async {
        match op {
            Op::Load(b, mode, recs) => {
                let data: String = recs.iter().map(|r| record_json(r) + "\n").collect();
                let mode = match mode {
                    Mode::Append => LoadMode::Append,
                    Mode::Upsert => LoadMode::Upsert,
                    Mode::Replace => LoadMode::Replace,
                    Mode::Overwrite => LoadMode::Overwrite,
                };
                db.load(branch(*b), &data, mode).await.map(|_| ())
            }
            Op::Insert(b, n, a) => db.mutate_with_receipt(branch(*b), QUERIES, "ins_age", &p(&[("n", s(name(*n))), ("a", i(*a))])).await.map(|_| ()),
            Op::Upsert(b, n, a) => db.mutate_with_receipt(branch(*b), QUERIES, "ups", &p(&[("n", s(name(*n))), ("a", i(*a))])).await.map(|_| ()),
            Op::SetAge(b, n, a) => db.mutate_with_receipt(branch(*b), QUERIES, "set_age", &p(&[("n", s(name(*n))), ("a", i(*a))])).await.map(|_| ()),
            Op::Delete(b, n) => db.mutate_with_receipt(branch(*b), QUERIES, "del", &p(&[("n", s(name(*n)))])).await.map(|_| ()),
            Op::Link(b, f, t) => db.mutate_with_receipt(branch(*b), QUERIES, "link", &p(&[("f", s(name(*f))), ("t", s(name(*t)))])).await.map(|_| ()),
            Op::Unlink(b, f) => db.mutate_with_receipt(branch(*b), QUERIES, "unlink", &p(&[("f", s(name(*f)))])).await.map(|_| ()),
            Op::Create(nb, f) => db.branch_create_from(ReadTarget::branch(branch(*f)), branch(*nb)).await.map(|_| ()),
            Op::DeleteBranch(b) => db.branch_delete(branch(*b)).await.map(|_| ()),
            Op::Merge(src, dst) => db.branch_merge(branch(*src), branch(*dst)).await.map(|_| ()),
            Op::Optimize => db.optimize_as(None, OptimizeRequest::default()).await.map(|_| ()),
            Op::Indexes => db.ensure_indices_as(None).await.map(|_| ()),
            Op::Cleanup(aggressive) => {
                let opts = if *aggressive {
                    CleanupPolicyOptions { keep_versions: Some(1), older_than: Some(std::time::Duration::ZERO) }
                } else {
                    CleanupPolicyOptions { keep_versions: None, older_than: None }
                };
                db.cleanup_as(opts, None).await.map(|_| ())
            }
            Op::Schema(city) => db.apply_schema(if *city { SCHEMA_CITY } else { SCHEMA }).await.map(|_| ()),
        }
    }
    .await;
    res.map_err(|e| format!("{e}"))
}

// ---------- logical state ----------

/// (kind, type name, logical id).
type Key = (String, String, String);
/// Non-null properties and, for an edge, its endpoints.
type Image = (BTreeMap<String, Value>, Option<(String, String)>);
type State = BTreeMap<Key, Image>;

fn non_null(m: &serde_json::Map<String, Value>) -> BTreeMap<String, Value> {
    m.iter().filter(|(_, v)| !v.is_null()).map(|(k, v)| (k.clone(), v.clone())).collect()
}

/// Parse export (or baseline snapshot) lines.
fn parse_snapshot(text: &str) -> State {
    let mut out = State::new();
    for line in text.lines().filter(|l| !l.trim().is_empty()) {
        let v: Value = serde_json::from_str(line).unwrap();
        let id = v["id"].as_str().unwrap_or_else(|| panic!("no id in {line}")).to_string();
        let data = non_null(v["data"].as_object().unwrap());
        let (key, img) = if let Some(t) = v.get("type").and_then(|t| t.as_str()) {
            (("node".to_string(), t.to_string(), id), (data, None))
        } else {
            let t = v["edge"].as_str().unwrap().to_string();
            let ends = (v["from"].as_str().unwrap().to_string(), v["to"].as_str().unwrap().to_string());
            (("edge".to_string(), t, id), (data, Some(ends)))
        };
        assert!(out.insert(key.clone(), img).is_none(), "{key:?} twice in a snapshot");
    }
    out
}

fn image_of(img: &omnigraph::changes::EntityImage) -> Image {
    (non_null(&img.properties), img.endpoints.as_ref().map(|e| (e.from.clone(), e.to.clone())))
}

fn key_of(c: &GraphEntityChange) -> Key {
    let kind = serde_json::to_value(c.kind).unwrap().as_str().unwrap().to_string();
    (kind, c.entity_type.name.clone(), c.id.clone())
}

/// Apply one block, checking each change against the folded state.
fn apply_block(state: &mut State, block: &GraphChangeBlock) -> Result<(), String> {
    let mut seen = std::collections::BTreeSet::new();
    for c in &block.changes {
        let key = key_of(c);
        if !seen.insert(key.clone()) {
            return Err(format!("{key:?} changed twice in one block"));
        }
        match c.op {
            ChangeOpKind::Insert => {
                if c.before.is_some() {
                    return Err(format!("insert of {key:?} carries a before image"));
                }
                let after = c.after.as_ref().ok_or_else(|| format!("insert of {key:?} has no after image"))?;
                if let Some(old) = state.get(&key) {
                    return Err(format!("insert of {key:?}, which the folded state already holds as {old:?}"));
                }
                state.insert(key, image_of(after));
            }
            ChangeOpKind::Update => {
                let before = c.before.as_ref().ok_or_else(|| format!("update of {key:?} has no before image"))?;
                let after = c.after.as_ref().ok_or_else(|| format!("update of {key:?} has no after image"))?;
                let held = state.get(&key).ok_or_else(|| format!("update of {key:?}, which the folded state lacks"))?;
                if *held != image_of(before) {
                    return Err(format!("update of {key:?}: before {:?}, folded {held:?}", image_of(before)));
                }
                if image_of(before) == image_of(after) {
                    return Err(format!("update of {key:?} whose before equals its after"));
                }
                state.insert(key, image_of(after));
            }
            ChangeOpKind::Delete => {
                if c.after.is_some() {
                    return Err(format!("delete of {key:?} carries an after image"));
                }
                let before = c.before.as_ref().ok_or_else(|| format!("delete of {key:?} has no before image"))?;
                let held = state.remove(&key).ok_or_else(|| format!("delete of {key:?}, which the folded state lacks"))?;
                if held != image_of(before) {
                    return Err(format!("delete of {key:?}: before {:?}, folded {held:?}", image_of(before)));
                }
            }
        }
    }
    Ok(())
}

fn record(label: &str) {
    if let Some(path) = std::env::var_os("OG_CHANGES_LABELS") {
        use std::io::Write;
        let mut f = std::fs::OpenOptions::new().create(true).append(true).open(path).unwrap();
        writeln!(f, "{label}").unwrap();
    }
}

// ---------- the model ----------

struct World {
    db: Session,
    /// Logical state at every commit seen as a branch head.
    states: HashMap<String, State>,
    /// Commits a schema apply published.
    schema_commits: std::collections::HashSet<String>,
    /// Lifetime counter per branch name: bumped on every create.
    lifetime: HashMap<String, u32>,
    /// Aggressive cleanups so far.
    reclaims: u32,
    /// `reclaims` when each commit was first seen as a head.
    seen_at: HashMap<String, u32>,
}

struct Consumer {
    branch: String,
    lifetime: u32,
    label: String,
    position: ChangeFeedPosition,
    state: State,
    /// The commit whose state `state` is.
    at: String,
    /// `reclaims` when the consumer last read successfully.
    reclaims_seen: u32,
    /// A previous poll: its starting cursor and the blocks it delivered, serialized.
    last_poll: Option<(String, Vec<String>)>,
    dead: bool,
}

impl World {
    async fn head(&self, b: &str) -> Option<String> {
        let commits = self.db.list_commits(Some(b)).await.ok()?;
        commits.first().map(|c| c.graph_commit_id.clone())
    }

    /// Record every live branch head's state; a commit seen again must read the same.
    async fn observe(&mut self, at: &str) {
        for b in self.db.branch_list().await.unwrap() {
            let Some(head) = self.head(&b).await else { continue };
            let Ok(text) = self.db.export_jsonl(&b, &[]).await else { continue };
            let st = parse_snapshot(&text);
            if let Some(old) = self.states.get(&head) {
                assert_eq!(*old, st, "{at}: commit {head} (head of {b}) reads differently from before");
            } else {
                self.seen_at.insert(head.clone(), self.reclaims);
                self.states.insert(head, st);
            }
        }
    }

    async fn subscribe(&mut self, b: &str, start: Start, at: &str) -> Option<Consumer> {
        let live = self.db.branch_list().await.unwrap();
        if !live.iter().any(|x| x == b) {
            return None;
        }
        let lifetime = *self.lifetime.get(b).unwrap_or(&0);
        let base = |label: String, position, state, at_commit| Consumer {
            branch: b.to_string(),
            lifetime,
            label,
            position,
            state,
            at: at_commit,
            reclaims_seen: self.reclaims,
            last_poll: None,
            dead: false,
        };
        match start {
            Start::Baseline => {
                let mut snap = Vec::new();
                let bl = match self.db.capture_change_baseline(b, &ChangeFeedScope::default(), &mut snap).await {
                    Ok(bl) => bl,
                    Err(e) => panic!("{at}: baseline of {b} failed: {e}"),
                };
                let st = parse_snapshot(&String::from_utf8(snap).unwrap());
                let head = self.head(b).await.unwrap();
                assert_eq!(bl.snapshot_commit_id, head, "{at}: the baseline of {b} is not at its head");
                assert_eq!(Some(&st), self.states.get(&head), "{at}: the baseline snapshot of {b} differs from the head's export");
                record("subscribe baseline");
                Some(base(format!("baseline {b}@{head}"), ChangeFeedPosition::Cursor(bl.resume_cursor), st, head))
            }
            Start::Now => {
                let head = self.head(b).await.unwrap();
                let st = self.states.get(&head)?.clone();
                // `Now` captures the head when it is polled, so it is polled here, at subscription.
                let page = self
                    .db
                    .poll_change_feed(ChangeFeedRequest {
                        branch: (b != "main").then(|| b.to_string()),
                        position: ChangeFeedPosition::Start(ChangeFeedStart::Now),
                        scope: ChangeFeedScope::default(),
                        max_changes: None,
                        max_bytes: None,
                        max_commits: None,
                    })
                    .await
                    .unwrap_or_else(|e| panic!("{at}: a `now` poll of {b} failed: {e}"));
                assert!(page.blocks.is_empty(), "{at}: a `now` poll of {b} delivered blocks");
                let ChangeFeedContinuation::AtBlockBoundary { cursor, caught_up: true } = page.continuation else {
                    panic!("{at}: a `now` poll of {b} did not end caught up: {:?}", page.continuation)
                };
                record("subscribe now");
                Some(base(format!("now {b}@{head}"), ChangeFeedPosition::Cursor(cursor), st, head))
            }
            Start::Beginning | Start::After(_) => {
                let commits = self.db.list_commits(Some(b)).await.unwrap();
                let k = match start {
                    Start::After(k) => k as usize % commits.len(),
                    _ => commits.len() - 1,
                };
                let c = commits[k].graph_commit_id.clone();
                let Some(st) = self.states.get(&c).cloned() else {
                    record("subscribe skipped: commit never seen as a head");
                    return None;
                };
                let position = match start {
                    Start::Beginning => ChangeFeedPosition::Start(ChangeFeedStart::Beginning),
                    _ => ChangeFeedPosition::Start(ChangeFeedStart::AfterCommit(c.clone())),
                };
                record(if matches!(start, Start::Beginning) { "subscribe beginning" } else { "subscribe after" });
                Some(base(format!("{start:?} {b}@{c}"), position, st, c))
            }
        }
    }

    /// Why a refusal is allowed for this consumer now, if it is.
    async fn refusal_reason(&self, c: &Consumer, err: &str) -> Option<&'static str> {
        let live = self.db.branch_list().await.unwrap();
        if !live.iter().any(|x| *x == c.branch) {
            return Some("branch deleted");
        }
        if self.lifetime.get(&c.branch).copied().unwrap_or(0) != c.lifetime {
            return Some("branch recreated");
        }
        // `reclaim:1`: a cursor retains nothing; a consumer behind the keep rule is refused. Allowed
        // once an aggressive cleanup ran after the consumer's position was first a head.
        let behind = self.reclaims > c.reclaims_seen || self.reclaims > self.seen_at.get(&c.at).copied().unwrap_or(0);
        if behind && (err.contains("reclaim") || err.contains("gap") || err.contains("cleanup")) {
            return Some("history reclaimed");
        }
        if err.contains("schema") {
            // A schema change in range: some commit after `at` on the branch is a schema commit.
            let commits = self.db.list_commits(Some(&c.branch)).await.ok()?;
            let newer: Vec<_> = commits.iter().take_while(|x| x.graph_commit_id != c.at).collect();
            if newer.iter().any(|x| self.schema_commits.contains(&x.graph_commit_id)) {
                return Some("schema change in range");
            }
        }
        None
    }

    /// Poll until caught up (or refused). Returns the blocks delivered, serialized.
    async fn poll(&self, c: &mut Consumer, paging: Paging, at: &str) -> Result<Vec<String>, String> {
        let head = self.head(&c.branch).await;
        let mut delivered = Vec::new();
        let mut partial: Option<GraphChangeBlock> = None;
        let mut empty_pages = 0;
        loop {
            let req = ChangeFeedRequest {
                branch: (c.branch != "main").then(|| c.branch.clone()),
                position: c.position.clone(),
                scope: ChangeFeedScope::default(),
                max_changes: paging.max_changes,
                max_bytes: None,
                max_commits: paging.max_commits,
            };
            let page = self.db.poll_change_feed(req).await.map_err(|e| format!("{e}"))?;
            let n = page.blocks.len();
            let mid = matches!(page.continuation, ChangeFeedContinuation::MidBlock { .. });
            for (k, mut block) in page.blocks.into_iter().enumerate() {
                if let Some(prev) = partial.take() {
                    assert_eq!(
                        prev.cause, block.cause,
                        "{at} [{}]: a page continued a partial block with a different commit",
                        c.label
                    );
                    let mut changes = prev.changes;
                    changes.extend(block.changes);
                    block.changes = changes;
                }
                if mid && k + 1 == n {
                    partial = Some(block);
                    continue;
                }
                let id = block.cause.graph_commit_id.clone();
                assert_eq!(
                    block.cause.parent_commit_id.as_deref(),
                    Some(c.at.as_str()),
                    "{at} [{}]: block {id} does not follow the last applied commit (first parent {:?})",
                    c.label,
                    block.cause.parent_commit_id
                );
                if let Err(e) = apply_block(&mut c.state, &block) {
                    panic!("{at} [{}]: block {id}: {e}\nblock {}", c.label, serde_json::to_string_pretty(&block).unwrap());
                }
                match self.states.get(&id) {
                    Some(expected) => assert_eq!(
                        &c.state, expected,
                        "{at} [{}]: folded state after {id} differs from the commit's export\nblock {}",
                        c.label,
                        serde_json::to_string_pretty(&block).unwrap()
                    ),
                    None => record("block for a commit never seen as a head"),
                }
                if block.cause.merged_parent_commit_id.is_some() {
                    record("merge block");
                }
                if self.schema_commits.contains(&id) {
                    record("schema commit delivered");
                }
                c.at = id;
                delivered.push(serde_json::to_string(&block).unwrap());
            }
            match page.continuation {
                ChangeFeedContinuation::MidBlock { page_token } => {
                    record("mid-block page");
                    c.position = ChangeFeedPosition::PageToken(page_token);
                }
                ChangeFeedContinuation::AtBlockBoundary { cursor, caught_up } => {
                    c.position = ChangeFeedPosition::Cursor(cursor);
                    if caught_up {
                        assert_eq!(Some(&c.at), head.as_ref(), "{at} [{}]: caught up, but not at the head", c.label);
                        return Ok(delivered);
                    }
                    if n == 0 {
                        empty_pages += 1;
                        // A page that is neither caught up nor progressing: the next poll must refuse.
                        if empty_pages > 1 {
                            return Err(format!("{at} [{}]: two empty pages, not caught up, no error", c.label));
                        }
                    }
                }
            }
        }
    }
}

fn rt() -> &'static tokio::runtime::Runtime {
    static RT: OnceLock<tokio::runtime::Runtime> = OnceLock::new();
    RT.get_or_init(|| tokio::runtime::Builder::new_multi_thread().worker_threads(4).enable_all().build().unwrap())
}

async fn poll_consumer(w: &World, c: &mut Consumer, paging: Paging, at: &str) {
    if c.dead {
        return;
    }
    let start = match &c.position {
        ChangeFeedPosition::Cursor(x) => Some(x.clone()),
        _ => None,
    };
    match w.poll(c, paging, at).await {
        Ok(blocks) => {
            record(if blocks.is_empty() { "poll: nothing new" } else { "poll: blocks" });
            c.reclaims_seen = w.reclaims;
            if let Some(start) = start {
                if !blocks.is_empty() {
                    c.last_poll = Some((start, blocks));
                }
            }
        }
        Err(e) => match w.refusal_reason(c, &e).await {
            Some(reason) => {
                record(&format!("refused: {reason}"));
                c.dead = true;
            }
            None => panic!("{at} [{}]: poll refused with no reason the contract names: {e}", c.label),
        },
    }
}

async fn run_case(case: Case) {
    let dir = scratch("g");
    let db = Session::from_defaults(Arc::new(Omnigraph::init(&dir, SCHEMA).await.unwrap()), SessionSettings::default());
    let mut w = World { db, states: HashMap::new(), schema_commits: Default::default(), lifetime: HashMap::new(), reclaims: 0, seen_at: HashMap::new() };
    w.observe("init").await;
    let seed = "{\"type\":\"Person\",\"data\":{\"name\":\"a\",\"age\":1}}\n{\"type\":\"Person\",\"data\":{\"name\":\"b\"}}\n\
{\"type\":\"Person\",\"data\":{\"name\":\"c\",\"age\":2}}\n{\"edge\":\"Knows\",\"from\":\"a\",\"to\":\"b\",\"data\":{}}\n";
    w.db.load("main", seed, LoadMode::Upsert).await.unwrap();
    w.observe("seed").await;
    for nb in if case.forks { &["b1", "b2"][..] } else { &[][..] } {
        w.db.branch_create_from(ReadTarget::branch("main"), nb).await.unwrap();
        *w.lifetime.entry(nb.to_string()).or_default() += 1;
    }
    w.observe("forks").await;
    let mut consumers: Vec<Consumer> = Vec::new();
    for (step, st) in case.steps.iter().enumerate() {
        let at = format!("step {step} {st:?}");
        match st {
            Step::Op(op) | Step::Write(op) => {
                let main_before = w.head("main").await;
                let res = run_op(&w.db, op).await;
                record(&format!("op {} {}", format!("{op:?}").split('(').next().unwrap(), if res.is_ok() { "ok" } else { "refused" }));
                if res.is_ok() {
                    match op {
                        Op::Create(nb, _) => *w.lifetime.entry(branch(*nb).to_string()).or_default() += 1,
                        Op::Cleanup(true) => w.reclaims += 1,
                        Op::Schema(_) => {
                            if let Some(h) = w.head("main").await {
                                if Some(&h) != main_before.as_ref() {
                                    w.schema_commits.insert(h);
                                }
                            }
                        }
                        _ => {}
                    }
                }
                w.observe(&at).await;
            }
            Step::Subscribe(b, start) => {
                if consumers.len() < 8 {
                    if let Some(c) = w.subscribe(branch(*b), *start, &at).await {
                        consumers.push(c);
                    }
                }
            }
            Step::Poll(k, paging) => {
                if !consumers.is_empty() {
                    let idx = *k as usize % consumers.len();
                    let mut c = consumers.remove(idx);
                    poll_consumer(&w, &mut c, *paging, &at).await;
                    consumers.insert(idx, c);
                }
            }
            Step::Repoll(k, paging) => {
                if consumers.is_empty() {
                    continue;
                }
                let idx = *k as usize % consumers.len();
                let Some((cursor, blocks)) = consumers[idx].last_poll.clone() else { continue };
                if consumers[idx].dead {
                    continue;
                }
                let req = ChangeFeedRequest {
                    branch: (consumers[idx].branch != "main").then(|| consumers[idx].branch.clone()),
                    position: ChangeFeedPosition::Cursor(cursor),
                    scope: ChangeFeedScope::default(),
                    max_changes: None,
                    max_bytes: None,
                    max_commits: None,
                };
                let _ = paging;
                match w.db.poll_change_feed(req).await {
                    Ok(page) => {
                        // Compare only complete blocks; a page may stop earlier than the first poll did.
                        let complete = match page.continuation {
                            ChangeFeedContinuation::MidBlock { .. } => page.blocks.len().saturating_sub(1),
                            _ => page.blocks.len(),
                        };
                        for (k, b) in page.blocks.iter().take(complete.min(blocks.len())).enumerate() {
                            assert_eq!(
                                serde_json::to_string(b).unwrap(),
                                blocks[k],
                                "{at} [{}]: a block delivered again differs",
                                consumers[idx].label
                            );
                        }
                        record("repoll identical");
                    }
                    Err(e) => {
                        let reason = w.refusal_reason(&consumers[idx], &format!("{e}")).await;
                        match reason {
                            Some(r) => record(&format!("repoll refused: {r}")),
                            None if w.reclaims > 0 => record("repoll refused after a cleanup"),
                            None => panic!("{at} [{}]: polling a saved cursor again refused: {e}", consumers[idx].label),
                        }
                    }
                }
            }
        }
    }
    // At the end: fresh consumers from a baseline and from the beginning of every branch, and
    // every consumer polled to its head.
    for b in BRANCHES {
        for start in [Start::Baseline, Start::Beginning] {
            if let Some(c) = w.subscribe(b, start, "end").await {
                consumers.push(c);
            }
        }
    }
    for c in consumers.iter_mut() {
        poll_consumer(&w, c, case.end_paging, "end").await;
    }
    let _ = std::fs::remove_dir_all(&dir);
}

#[ephyra::test(tests = 300)]
fn feed_folds_to_every_head(case: Case) {
    rt().block_on(run_case(case));
}
