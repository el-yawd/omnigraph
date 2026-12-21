//! Crash and failure recovery against a differential twin. See `../NOTES.md`.
//!
//! Each case runs one random sequence of writes on two graphs: `A`, where one step is
//! faulted at an engine seam, and the twin `B`, which runs every step without a fault and
//! so says what a step does when it lands. Before the faulted step, `B` runs the step once
//! with every seam observed, which names the seams the step crosses and how often; the
//! fault is aimed at one of those crossings. After the fault, `A` (reopened when the fault
//! was a process kill) must hold either its state before the step or `B`'s state after it,
//! per branch and with the same commit count (E2); a success must have landed and a
//! failure that claims nothing was published must not have (E4). If it did not land, the
//! step is sent again without a fault and must then match `B` exactly (no residue; the
//! handle is still live). At the end every retained commit must read, maintenance and
//! cleanup must succeed and change no answer, and one more write must land on both.

use std::collections::{BTreeMap, BTreeSet};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex, OnceLock};

use ephyra::{Arbitrary, gens};
use omnigraph::Session;
use omnigraph::db::{CleanupPolicyOptions, MergeOutcome, Omnigraph, OptimizeRequest, ReadTarget, SnapshotId};
use omnigraph::error::{CompletionEvidence, OmniError};
use omnigraph::loader::LoadMode;
use omnigraph::seams::{Behavior, Decide, Decision, Effect, FailScenario, catalog};
use omnigraph::settings::SessionSettings;
use omnigraph_compiler::ir::ParamMap;
use omnigraph_compiler::query::ast::Literal;

pub const SCHEMA: &str = "node Person {\n  name: String @key\n  age: I32?\n}\n\
edge Knows: Person -> Person {\n  @key(@src, @dst)\n  w: I32?\n}\n";
/// The same graph with one optional property added: `schema:3` admits it, and dropping it
/// again is admitted too.
pub const SCHEMA_CITY: &str = "node Person {\n  name: String @key\n  age: I32?\n  city: String?\n}\n\
edge Knows: Person -> Person {\n  @key(@src, @dst)\n  w: I32?\n}\n";

pub const QUERIES: &str = r#"
query ins_age($n: String, $a: I32) { insert Person { name: $n, age: $a } }
query ups($n: String, $a: I32) { upsert Person { name: $n, age: $a } }
query set_age($n: String, $a: I32) { update Person set { age: $a } where name = $n }
query del($n: String) { delete Person where name = $n }
query link($f: String, $t: String) { insert Knows { from: $f, to: $t } }
query unlink($f: String) { delete Knows where from = $f }
query people() { match { $p: Person } return { $p.name, $p.age } }
query knows() { match { $a: Person $a knows $b } return { $a.name, $b.name } }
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
pub enum Kind {
    /// The seam returns an error in this process; the same handle goes on.
    Return,
    /// A child process runs the step and exits at the seam.
    Kill,
}

#[derive(Clone, Debug, Arbitrary)]
pub struct Case {
    #[ephyra(gen = gens::vec(ephyra::any::<Op>()).len(2..=10))]
    pub ops: Vec<Op>,
    /// Which step is faulted (modulo the length).
    #[ephyra(gen = gens::int(0u8..=255))]
    pub at: u8,
    /// Which crossed (seam, crossing) pair is the fault (modulo how many there are).
    #[ephyra(gen = gens::int(0u16..=1023))]
    pub pick: u16,
    pub kind: Kind,
}

// ---------- op encoding, for the child process ----------

fn encode(op: &Op) -> String {
    let recs = |r: &[Rec]| {
        r.iter()
            .map(|r| match r {
                Rec::P(n, a) => format!("P{n}{}", a.map_or("_".into(), |a| a.to_string())),
                Rec::E(f, t) => format!("E{f}{t}"),
            })
            .collect::<Vec<_>>()
            .join(",")
    };
    match op {
        Op::Load(b, m, r) => format!("load {b} {m:?} {}", recs(r)),
        Op::Insert(b, n, a) => format!("insert {b} {n} {a}"),
        Op::Upsert(b, n, a) => format!("upsert {b} {n} {a}"),
        Op::SetAge(b, n, a) => format!("setage {b} {n} {a}"),
        Op::Delete(b, n) => format!("delete {b} {n}"),
        Op::Link(b, f, t) => format!("link {b} {f} {t}"),
        Op::Unlink(b, f) => format!("unlink {b} {f}"),
        Op::Create(nb, f) => format!("create {nb} {f}"),
        Op::DeleteBranch(b) => format!("deletebranch {b}"),
        Op::Merge(s, d) => format!("merge {s} {d}"),
        Op::Optimize => "optimize".into(),
        Op::Indexes => "indexes".into(),
        Op::Cleanup(x) => format!("cleanup {x}"),
        Op::Schema(x) => format!("schema {x}"),
    }
}

fn decode(s: &str) -> Op {
    let w: Vec<&str> = s.split(' ').collect();
    let u = |i: usize| w[i].parse::<u8>().unwrap();
    let n = |i: usize| w[i].parse::<i32>().unwrap();
    match w[0] {
        "load" => {
            let mode = match w[2] {
                "Append" => Mode::Append,
                "Upsert" => Mode::Upsert,
                "Replace" => Mode::Replace,
                _ => Mode::Overwrite,
            };
            let recs = w[3]
                .split(',')
                .map(|r| {
                    let c: Vec<char> = r.chars().collect();
                    let d = |i: usize| c[i].to_digit(10).unwrap() as u8;
                    if c[0] == 'P' {
                        Rec::P(d(1), (c[2] != '_').then(|| d(2) as i32))
                    } else {
                        Rec::E(d(1), d(2))
                    }
                })
                .collect();
            Op::Load(u(1), mode, recs)
        }
        "insert" => Op::Insert(u(1), u(2), n(3)),
        "upsert" => Op::Upsert(u(1), u(2), n(3)),
        "setage" => Op::SetAge(u(1), u(2), n(3)),
        "delete" => Op::Delete(u(1), u(2)),
        "link" => Op::Link(u(1), u(2), u(3)),
        "unlink" => Op::Unlink(u(1), u(2)),
        "create" => Op::Create(u(1), u(2)),
        "deletebranch" => Op::DeleteBranch(u(1)),
        "merge" => Op::Merge(u(1), u(2)),
        "optimize" => Op::Optimize,
        "indexes" => Op::Indexes,
        "cleanup" => Op::Cleanup(w[1] == "true"),
        "schema" => Op::Schema(w[1] == "true"),
        other => panic!("unknown op {other}"),
    }
}

// ---------- engine side ----------

fn scratch(tag: &str) -> String {
    static N: AtomicU64 = AtomicU64::new(0);
    let dir = format!(
        "/tmp/claude-1000/s/902107036247/scratchpad/recovery/{tag}-{}-{}",
        std::process::id(),
        N.fetch_add(1, Ordering::Relaxed)
    );
    let _ = std::fs::remove_dir_all(&dir);
    dir
}

fn session(db: Omnigraph) -> Session {
    Session::from_defaults(Arc::new(db), SessionSettings::default())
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

/// What a step answered, in the terms the oracle compares.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Answer {
    Ok,
    /// A refusal or a failure the error itself says published nothing.
    Unpublished(String),
    /// A failure that leaves the outcome open.
    Open(String),
}

fn classify(e: &OmniError) -> Answer {
    let text = format!("{e}");
    // The injected seam error is a `Manifest` `BadRequest`, a refusal by its type wherever the
    // seam sits, after publication too; its type claims nothing. Evidence the engine attached
    // over it still does.
    let injected = text.contains("injected failpoint triggered") || text.contains("injected retryable contention");
    let unpublished = (e.is_refusal() && !injected)
        || matches!(
            e.completion_evidence(),
            Some(CompletionEvidence::BeforeEffect | CompletionEvidence::Unpublished)
        );
    if unpublished { Answer::Unpublished(text) } else { Answer::Open(text) }
}

async fn run_op(db: &Session, op: &Op) -> Answer {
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
            Op::Merge(src, dst) => db.branch_merge(branch(*src), branch(*dst)).await.map(|r| {
                let _: MergeOutcome = r.outcome;
            }),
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
    match res {
        Ok(()) => Answer::Ok,
        Err(e) => classify(&e),
    }
}

/// One branch's rows and its commit count; `None` rows for a branch that refuses reads.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct BranchView {
    pub people: BTreeMap<String, Option<i64>>,
    pub knows: BTreeSet<(String, String)>,
    pub commits: usize,
}

pub type View = BTreeMap<String, Result<BranchView, String>>;

fn parse_export(text: &str) -> (BTreeMap<String, Option<i64>>, BTreeSet<(String, String)>) {
    let (mut people, mut knows) = (BTreeMap::new(), BTreeSet::new());
    for line in text.lines().filter(|l| !l.trim().is_empty()) {
        let v: serde_json::Value = serde_json::from_str(line).unwrap();
        if v.get("type").and_then(|t| t.as_str()) == Some("Person") {
            let n = v["data"]["name"].as_str().unwrap().to_string();
            assert!(people.insert(n.clone(), v["data"].get("age").and_then(|x| x.as_i64())).is_none(), "Person {n} exported twice");
        } else if v.get("edge").and_then(|t| t.as_str()) == Some("Knows") {
            let pair = (v["from"].as_str().unwrap().to_string(), v["to"].as_str().unwrap().to_string());
            assert!(knows.insert(pair.clone()), "Knows {pair:?} exported twice");
        } else {
            panic!("unexpected export line {line}");
        }
    }
    (people, knows)
}

async fn view(db: &Session) -> View {
    let mut out = View::new();
    let branches = db.branch_list().await.unwrap_or_else(|e| panic!("branch list: {e}"));
    for b in branches {
        let v = async {
            let text = db.export_jsonl(&b, &[]).await.map_err(|e| format!("{e}"))?;
            let commits = db.list_commits(Some(&b)).await.map_err(|e| format!("{e}"))?.len();
            let (people, knows) = parse_export(&text);
            Ok(BranchView { people, knows, commits })
        }
        .await;
        out.insert(b, v);
    }
    out
}

fn rt() -> &'static tokio::runtime::Runtime {
    static RT: OnceLock<tokio::runtime::Runtime> = OnceLock::new();
    RT.get_or_init(|| tokio::runtime::Builder::new_multi_thread().worker_threads(4).enable_all().build().unwrap())
}

// ---------- seams ----------

/// The decision seams that can fail.
fn fail_seams() -> Vec<&'static omnigraph::seams::DecideSeam> {
    catalog::ALL
        .iter()
        .filter(|e| e.effects().contains(&Effect::Fail))
        .filter_map(|e| catalog::decide(e.name()))
        .collect()
}

struct Count(Arc<Mutex<BTreeMap<&'static str, u64>>>);
impl Behavior for Count {}
impl Decide for Count {
    fn decide(&self, name: &'static str) -> Decision {
        *self.0.lock().unwrap().entry(name).or_default() += 1;
        Decision::Pass
    }
}

/// Run `op` on `db` with every fail seam counted; the crossings, in a fixed order.
async fn crossings(db: &Session, op: &Op) -> (Answer, Vec<(&'static str, u64)>) {
    let counts = Arc::new(Mutex::new(BTreeMap::new()));
    let guards: Vec<_> = fail_seams().into_iter().map(|s| s.install(Arc::new(Count(counts.clone())))).collect();
    let answer = run_op(db, op).await;
    drop(guards);
    let counts = counts.lock().unwrap().clone();
    let mut out = Vec::new();
    for (name, n) in counts {
        for hit in 1..=n.min(3) {
            out.push((name, hit));
        }
    }
    (answer, out)
}

/// Exits the process at the n-th crossing: a kill at that point of the write.
struct ExitAt {
    target: u64,
    seen: AtomicU64,
}
impl Behavior for ExitAt {}
impl Decide for ExitAt {
    fn decide(&self, _: &'static str) -> Decision {
        if self.seen.fetch_add(1, Ordering::SeqCst) + 1 == self.target {
            std::process::exit(86);
        }
        Decision::Pass
    }
}

const CHILD_ENV: &str = "OG_RECOVERY_CHILD";

/// Subprocess half: opens the root, arms the exit, runs the step, reports its answer.
#[test]
#[ignore = "subprocess helper of recovery_matches_the_twin"]
fn recovery_child() {
    if std::env::var_os(CHILD_ENV).is_none() {
        return;
    }
    let root = std::env::var("OG_RECOVERY_ROOT").unwrap();
    let op = decode(&std::env::var("OG_RECOVERY_OP").unwrap());
    let seam = std::env::var("OG_RECOVERY_SEAM").unwrap();
    let hit: u64 = std::env::var("OG_RECOVERY_HIT").unwrap().parse().unwrap();
    let _scenario = FailScenario::setup();
    let _exit = catalog::decide(&seam).unwrap().install(Arc::new(ExitAt { target: hit, seen: AtomicU64::new(0) }));
    let answer = rt().block_on(async {
        let db = session(Omnigraph::open(&root).await.unwrap());
        run_op(&db, &op).await
    });
    println!("OG_RECOVERY_ANSWER {answer:?}");
    std::process::exit(0);
}

/// Runs the step in a child that exits at the seam. `Some(answer)` when the step finished
/// before reaching it.
fn run_killed(root: &str, op: &Op, seam: &str, hit: u64) -> Option<String> {
    let out = std::process::Command::new(std::env::current_exe().unwrap())
        .args(["--exact", "recovery_child", "--include-ignored", "--nocapture", "--test-threads=1"])
        .env(CHILD_ENV, "1")
        .env("OG_RECOVERY_ROOT", root)
        .env("OG_RECOVERY_OP", encode(op))
        .env("OG_RECOVERY_SEAM", seam)
        .env("OG_RECOVERY_HIT", hit.to_string())
        .output()
        .unwrap();
    match out.status.code() {
        Some(86) => None,
        Some(0) => {
            let text = String::from_utf8_lossy(&out.stdout);
            Some(text.lines().find_map(|l| l.strip_prefix("OG_RECOVERY_ANSWER ")).unwrap_or("?").to_string())
        }
        other => panic!(
            "child exited {other:?}\nstdout:\n{}\nstderr:\n{}",
            String::from_utf8_lossy(&out.stdout),
            String::from_utf8_lossy(&out.stderr)
        ),
    }
}

// ---------- the property ----------

/// Appends a coverage label to `$OG_RECOVERY_LABELS`, when set.
fn record(label: &str) {
    if let Some(path) = std::env::var_os("OG_RECOVERY_LABELS") {
        use std::io::Write;
        let mut f = std::fs::OpenOptions::new().create(true).append(true).open(path).unwrap();
        writeln!(f, "{label}").unwrap();
    }
}

/// Read every commit each branch lists, at its snapshot. The head must read; an older
/// commit may fail only as reclaimed (`cleanup` removes history, `reclaim:1`; the engine
/// answers `HistoricalVersionReclaimed`, pinned by `point_in_time.rs`
/// `historical_read_of_reclaimed_version_is_typed`).
async fn read_history(db: &Session, at: &str) {
    for b in db.branch_list().await.unwrap() {
        let Ok(commits) = db.list_commits(Some(&b)).await else { continue };
        for (k, c) in commits.iter().enumerate() {
            let target = ReadTarget::snapshot(SnapshotId::new(c.graph_commit_id.clone()));
            match db.query(target, QUERIES, "people", &ParamMap::new()).await {
                Ok(_) => {}
                Err(e) if k > 0 && (format!("{e}").contains("was reclaimed") || format!("{e}").contains("cleanup released")) => {
                    record("old commit reclaimed")
                }
                Err(e) => panic!("{at}: commit {} (#{k} newest first) of {b} does not read: {e} (refusal: {})", c.graph_commit_id, e.is_refusal()),
            }
        }
    }
}

type Rows = BTreeMap<String, Result<(BTreeMap<String, Option<i64>>, BTreeSet<(String, String)>), String>>;

fn rows_of(v: &View) -> Rows {
    v.iter().map(|(k, x)| (k.clone(), x.clone().map(|x| (x.people, x.knows)))).collect()
}

/// Each branch's change in commit count from `from` to `to`, for branches that read in both.
fn deltas(from: &View, to: &View) -> BTreeMap<String, isize> {
    to.iter()
        .filter_map(|(k, t)| match (from.get(k), t) {
            (Some(Ok(f)), Ok(t)) => Some((k.clone(), t.commits as isize - f.commits as isize)),
            _ => None,
        })
        .collect()
}

/// `optimize` and `index build` publish whatever index and layout work is pending, and a faulted
/// run legitimately leaves different work pending (invariant 7; `optimize.rs`: "the next run plans
/// the remaining index work again"). Once their commit counts have diverged, `A` and the twin are
/// compared by rows, and the commit counts by each data step's own delta.
fn is_maintenance(op: &Op) -> bool {
    matches!(op, Op::Optimize | Op::Indexes)
}

/// A step whose commit delta does not depend on how much history the branch already has.
fn has_fixed_delta(op: &Op) -> bool {
    !matches!(op, Op::Optimize | Op::Indexes | Op::Merge(..) | Op::Create(..) | Op::Cleanup(_))
}

fn agree(skewed: bool, x: &View, y: &View) -> bool {
    if skewed { rows_of(x) == rows_of(y) } else { x == y }
}

/// A branch delete publishes a tombstone on the branch's chain, then the retired row on `main`;
/// a crash between them leaves the branch listed and refusing reads with `branch_deleted`, and
/// the next `branch delete` finishes it (`docs/dev/recovery.md`, branch existence).
fn delete_pending(op: &Op, before: &View, now: &View) -> bool {
    let Op::DeleteBranch(i) = op else { return false };
    let name = branch(*i);
    let refused = matches!(now.get(name), Some(Err(e)) if e.contains("was deleted"));
    let rest = |v: &View| -> View { v.iter().filter(|(k, _)| k.as_str() != name).map(|(k, x)| (k.clone(), x.clone())).collect() };
    refused && rest(before) == rest(now)
}

/// A branch create publishes its row on `main`, then the native ref and the clone; a crash before
/// the clone leaves the branch listed and refusing with `branch_not_ready`, and recovery is to
/// delete it and create it again (`docs/dev/recovery.md`, branch existence).
fn create_pending(op: &Op, before: &View, now: &View) -> bool {
    let Op::Create(i, _) = op else { return false };
    let name = branch(*i);
    let refused = matches!(now.get(name), Some(Err(e)) if e.contains("is not ready"));
    let rest: View = now.iter().filter(|(k, _)| k.as_str() != name).map(|(k, x)| (k.clone(), x.clone())).collect();
    refused && !before.contains_key(name) && rest == *before
}

async fn run_case(case: Case) {
    let _scenario = FailScenario::setup();
    let (dir_a, dir_b) = (scratch("a"), scratch("b"));
    let mut a = session(Omnigraph::init(&dir_a, SCHEMA).await.unwrap());
    let b = session(Omnigraph::init(&dir_b, SCHEMA).await.unwrap());
    // A fixed start, so merges have history: a, b, c and a->b on main; b1 and b2 forked.
    let seed = "{\"type\":\"Person\",\"data\":{\"name\":\"a\",\"age\":1}}\n{\"type\":\"Person\",\"data\":{\"name\":\"b\"}}\n\
{\"type\":\"Person\",\"data\":{\"name\":\"c\",\"age\":2}}\n{\"edge\":\"Knows\",\"from\":\"a\",\"to\":\"b\",\"data\":{}}\n";
    for db in [&a, &b] {
        db.load("main", seed, LoadMode::Upsert).await.unwrap();
        for nb in ["b1", "b2"] {
            db.branch_create_from(ReadTarget::branch("main"), nb).await.unwrap();
        }
    }
    // Every step is faulted; the kind and the crossing vary per step. Without `OG_ONE_FAULT`,
    // that is; with it, only step `at`.
    let one_fault = std::env::var_os("OG_ONE_FAULT").is_some();
    let faulted = case.at as usize % case.ops.len();
    let mut skewed = false;
    for (step, op) in case.ops.iter().enumerate() {
        let at = format!("step {step} {op:?}");
        let before = view(&a).await;
        let before_b = view(&b).await;
        assert!(agree(skewed, &before, &before_b), "{at}: A and the twin differ before the step\nA {before:#?}\ntwin {before_b:#?}");
        if one_fault && step != faulted {
            let (ga, gb) = (run_op(&a, op).await, run_op(&b, op).await);
            assert_eq!(std::mem::discriminant(&ga), std::mem::discriminant(&gb), "{at}: A answered {ga:?}, the twin {gb:?}");
            continue;
        }
        let (twin, sites) = crossings(&b, op).await;
        let after = view(&b).await;
        if sites.is_empty() {
            record("no seam crossed");
            run_op(&a, op).await;
            continue;
        }
        let pick = (case.pick as usize).wrapping_mul(31).wrapping_add(step * 977 + case.at as usize);
        // Gate seams are crossed most often; prefer the write-path seams three times in four.
        let write_path: Vec<_> = sites.iter().copied().filter(|(n, _)| !n.starts_with("gate.")).collect();
        let pool = if !write_path.is_empty() && pick % 4 != 0 { &write_path } else { &sites };
        let (seam, hit) = pool[(pick / 4) % pool.len()];
        let kind = if one_fault { case.kind } else if (pick / 7 + (case.kind == Kind::Kill) as usize) % 2 == 0 { Kind::Return } else { Kind::Kill };
        let label = format!("{kind:?} {seam}#{hit}");
        record(&format!("seam {label}"));
        let ctx = format!("{at} fault {label} (twin answered {twin:?})");
        let answer = match kind {
            Kind::Return => {
                let (guard, counted) = catalog::decide(seam).unwrap().count_and_fire_at_with(hit, Effect::Fail);
                let got = run_op(&a, op).await;
                drop(guard);
                if !counted.fired() {
                    record("fault not reached");
                }
                // A fresh handle must agree with the live one.
                let fresh = session(Omnigraph::open(&dir_a).await.unwrap_or_else(|e| panic!("{ctx}: reopen: {e}")));
                assert_eq!(view(&a).await, view(&fresh).await, "{ctx}: the live handle and a fresh one disagree");
                Some(got)
            }
            Kind::Kill => {
                drop(a);
                let got = run_killed(&dir_a, op, seam, hit);
                if got.is_some() {
                    record("kill not reached");
                }
                a = session(Omnigraph::open(&dir_a).await.unwrap_or_else(|e| panic!("{ctx}: reopen after kill: {e}")));
                got.map(|text| if text == "Ok" { Answer::Ok } else { Answer::Open(text) })
            }
        };
        let now = view(&a).await;
        let same_delta = !skewed || !has_fixed_delta(op) || deltas(&before, &now) == deltas(&before_b, &after);
        let landed = agree(skewed, &now, &after) && same_delta
            || is_maintenance(op) && rows_of(&now) == rows_of(&after);
        let unchanged = now == before;
        let half_created = create_pending(op, &before, &now);
        let pending = half_created || delete_pending(op, &before, &now);
        record(&format!(
            "{:?} {}",
            kind,
            if landed && unchanged { "no-op" } else if landed { "landed" } else if unchanged { "not landed" } else if half_created { "create pending" } else if pending { "delete pending" } else { "OTHER" }
        ));
        if landed && is_maintenance(op) && !agree(skewed, &now, &after) {
            record("maintenance commit skew");
            skewed = true;
        }
        assert!(
            landed || unchanged || pending,
            "{ctx}: E2: the graph is neither as before nor as the twin after; answer {answer:?}\nbefore {before:#?}\nafter (twin) {after:#?}\nnow {now:#?}"
        );
        match &answer {
            Some(Answer::Ok) => assert!(landed, "{ctx}: E4: the step succeeded but did not land\nnow {now:#?}\ntwin {after:#?}"),
            Some(Answer::Unpublished(e)) => assert!(
                unchanged,
                "{ctx}: E4: the error says nothing was published, but the graph moved: {e}\nbefore {before:#?}\nnow {now:#?}"
            ),
            _ => {}
        }
        if !landed {
            // Send it again with no fault: it must land as on the twin, and leave no residue.
            if half_created {
                let Op::Create(i, _) = op else { unreachable!() };
                a.branch_delete(branch(*i)).await.unwrap_or_else(|e| panic!("{ctx}: deleting the not-ready branch: {e}"));
            }
            let again = run_op(&a, op).await;
            let re = view(&a).await;
            if is_maintenance(op) && rows_of(&re) == rows_of(&after) && re != after {
                record("maintenance commit skew");
                skewed = true;
            }
            let re_delta = !skewed || !has_fixed_delta(op) || deltas(&before, &re) == deltas(&before_b, &after);
            assert!(
                agree(skewed, &re, &after) && re_delta,
                "{ctx}: the step sent again after the fault ({again:?}) differs from the twin\nnow {re:#?}\ntwin {after:#?}"
            );
        }
        read_history(&a, &ctx).await;
    }
    let (end, end_b) = (view(&a).await, view(&b).await);
    assert!(agree(skewed, &end, &end_b), "A and the twin differ at the end\nA {end:#?}\ntwin {end_b:#?}");
    read_history(&a, "end").await;
    for db in [&a, &b] {
        db.ensure_indices_as(None).await.unwrap_or_else(|e| panic!("index build at the end: {e}"));
        db.optimize_as(None, OptimizeRequest::default()).await.unwrap_or_else(|e| panic!("optimize at the end: {e}"));
        db.cleanup_as(CleanupPolicyOptions { keep_versions: Some(1), older_than: Some(std::time::Duration::ZERO) }, None)
            .await
            .unwrap_or_else(|e| panic!("cleanup at the end: {e}"));
        db.load("main", "{\"type\":\"Person\",\"data\":{\"name\":\"z\",\"age\":9}}\n", LoadMode::Upsert)
            .await
            .unwrap_or_else(|e| panic!("write after cleanup: {e}"));
    }
    let (va, vb) = (view(&a).await, view(&b).await);
    assert_eq!(rows_of(&va), rows_of(&vb), "after maintenance, cleanup and a write, A and the twin differ");
    read_history(&a, "after cleanup").await;
    let _ = std::fs::remove_dir_all(&dir_a);
    let _ = std::fs::remove_dir_all(&dir_b);
}

#[ephyra::test(tests = 200)]
fn recovery_matches_the_twin(case: Case) {
    rt().block_on(run_case(case));
}

