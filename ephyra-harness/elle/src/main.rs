//! Elle list-append histories recorded from real Omnigraph processes. See `NOTES.md`.
//!
//! `run` creates a graph, spawns worker processes (each with several clients sharing one
//! handle), injects SIGKILL / SIGSTOP faults, assembles the history and runs elle-cli.
//! `worker` is one such process.
//!
//! A transaction is a list of micro-ops over registers `Reg { k, v: [I64] }`: `r k` reads the
//! list, `append k x` appends a unique `x`. It runs as one read (`query_with_head`, one
//! snapshot at commit C, `E1`) and, when it appends, one mutation that upserts every appended
//! list and applies only if the head is still C (`write:3`). `PreconditionFailed` (nothing
//! written, contract `E4`) is a `fail`; any other error, and any transaction a kill cut short,
//! is `info` (outcome unknown), which Elle treats as possibly applied.

use std::collections::BTreeMap;
use std::fs::OpenOptions;
use std::io::Write;
use std::path::Path;
use std::process::{Child, Command};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use omnigraph::Session;
use omnigraph::db::{Omnigraph, ReadTarget};
use omnigraph::error::OmniError;
use omnigraph::loader::LoadMode;
use omnigraph::settings::SessionSettings;
use omnigraph_compiler::ir::ParamMap;
use omnigraph_compiler::query::ast::Literal;
use serde_json::{Value, json};

const SCHEMA: &str = "node Reg {\n  k: I32 @key\n  v: [I64]?\n}\n";
const MAX_MOPS: usize = 4;

fn queries() -> String {
    let mut q = String::from("query regs() { match { $r: Reg } return { $r.k, $r.v } }\n");
    for n in 1..=MAX_MOPS {
        let params: Vec<String> = (0..n).map(|i| format!("$k{i}: I32, $v{i}: [I64]")).collect();
        let stmts: Vec<String> = (0..n).map(|i| format!("upsert Reg {{ k: $k{i}, v: $v{i} }}")).collect();
        q.push_str(&format!("query up{n}({}) {{ {} }}\n", params.join(", "), stmts.join(" ")));
    }
    q
}

struct Rng(u64);
impl Rng {
    fn next(&mut self) -> u64 {
        self.0 ^= self.0 << 13;
        self.0 ^= self.0 >> 7;
        self.0 ^= self.0 << 17;
        self.0
    }
    fn below(&mut self, n: u64) -> u64 {
        self.next() % n
    }
}

#[derive(Clone, Debug)]
enum Mop {
    R(i64),
    A(i64, i64),
}

fn mops_json(t: &[Mop], reads: Option<&[Option<Vec<i64>>]>) -> Value {
    Value::Array(
        t.iter()
            .enumerate()
            .map(|(i, m)| match m {
                Mop::R(k) => json!(["r", k, reads.and_then(|r| r[i].clone())]),
                Mop::A(k, x) => json!(["append", k, x]),
            })
            .collect(),
    )
}

fn session(db: Omnigraph) -> Session {
    Session::from_defaults(Arc::new(db), SessionSettings::default())
}

fn parse_regs(v: &Value) -> BTreeMap<i64, Vec<i64>> {
    let mut out = BTreeMap::new();
    for row in v.as_array().into_iter().flatten() {
        let Some(obj) = row.as_object() else { continue };
        let field = |suffix: &str| obj.iter().find(|(name, _)| name.ends_with(suffix)).map(|(_, x)| x);
        let Some(k) = field(".k").and_then(|x| x.as_i64()) else { continue };
        let list = field(".v").and_then(|x| x.as_array()).map(|a| a.iter().filter_map(|e| e.as_i64()).collect()).unwrap_or_default();
        out.insert(k, list);
    }
    out
}

enum Outcome {
    Ok(Vec<Option<Vec<i64>>>),
    Fail,
    Info(String),
}

async fn read_regs(s: &Session, q: &str) -> Result<(BTreeMap<i64, Vec<i64>>, Option<String>), String> {
    let (r, head) = s.query_with_head(ReadTarget::branch("main"), q, "regs", &ParamMap::new()).await.map_err(|e| format!("read: {e}"))?;
    let v = r.to_rust_json().map_err(|e| format!("read json: {e}"))?;
    Ok((parse_regs(&v), head))
}

async fn exec(s: &Session, q: &str, t: &[Mop]) -> Outcome {
    let (state, head) = match read_regs(s, q).await {
        Ok(x) => x,
        // A read that failed published nothing; the transaction did nothing.
        Err(e) if !t.iter().any(|m| matches!(m, Mop::A(..))) => return Outcome::Info(e),
        Err(e) => return Outcome::Info(e),
    };
    let mut local = state;
    let mut reads = Vec::with_capacity(t.len());
    let mut written: BTreeMap<i64, Vec<i64>> = BTreeMap::new();
    for m in t {
        match m {
            Mop::R(k) => reads.push(Some(local.get(k).cloned().unwrap_or_default())),
            Mop::A(k, x) => {
                let l = local.entry(*k).or_default();
                l.push(*x);
                written.insert(*k, l.clone());
                reads.push(None);
            }
        }
    }
    if written.is_empty() {
        return Outcome::Ok(reads);
    }
    let Some(head) = head else { return Outcome::Info("read returned no head".into()) };
    let mut params = ParamMap::new();
    for (i, (k, l)) in written.iter().enumerate() {
        params.insert(format!("k{i}"), Literal::Integer(i128::from(*k)));
        params.insert(format!("v{i}"), Literal::List(l.iter().map(|x| Literal::Integer(i128::from(*x))).collect()));
    }
    // `ELLE_PLANT_NO_CAS=1` drops the named head: a planted lost-update bug, to check that the
    // checker catches one.
    let expected = if std::env::var_os("ELLE_PLANT_NO_CAS").is_some() { None } else { Some(head.as_str()) };
    match s.mutate_as_with_expected_head("main", q, &format!("up{}", written.len()), &params, None, expected).await {
        Ok(_) => Outcome::Ok(reads),
        Err(OmniError::PreconditionFailed { .. }) => Outcome::Fail,
        Err(e) => Outcome::Info(format!("write: {e}")),
    }
}

struct Log(Mutex<std::fs::File>);
impl Log {
    fn open(path: &str) -> Self {
        Log(Mutex::new(OpenOptions::new().create(true).append(true).open(path).unwrap()))
    }
    /// One `write` of a whole line on an `O_APPEND` file: lines from concurrent processes do not
    /// interleave, and file order is real-time order of the events.
    fn line(&self, v: &Value) {
        let mut s = v.to_string();
        s.push('\n');
        self.0.lock().unwrap().write_all(s.as_bytes()).unwrap();
    }
}

fn worker(args: &[String]) {
    let [root, base, clients, seed, ops, hist, keys] = args else { panic!("worker ROOT BASE CLIENTS SEED OPS HIST KEYS") };
    let (base, clients, seed, ops, keys): (i64, usize, u64, usize, u64) =
        (base.parse().unwrap(), clients.parse().unwrap(), seed.parse().unwrap(), ops.parse().unwrap(), keys.parse().unwrap());
    let rt = tokio::runtime::Builder::new_multi_thread().worker_threads(clients.clamp(2, 8)).enable_all().build().unwrap();
    rt.block_on(async {
        let s = Arc::new(session(Omnigraph::open(root).await.unwrap_or_else(|e| panic!("open: {e}"))));
        let log = Arc::new(Log::open(hist));
        let q = Arc::new(queries());
        let mut tasks = Vec::new();
        for c in 0..clients {
            let (s, log, q) = (s.clone(), log.clone(), q.clone());
            let pid = base + c as i64;
            tasks.push(tokio::spawn(async move {
                let mut rng = Rng(seed ^ (pid as u64).wrapping_mul(0x9E37_79B9_7F4A_7C15) | 1);
                let mut counter = 0i64;
                for _ in 0..ops {
                    let n = 1 + rng.below(MAX_MOPS as u64) as usize;
                    let t: Vec<Mop> = (0..n)
                        .map(|_| {
                            let k = rng.below(keys) as i64;
                            if rng.below(2) == 0 {
                                Mop::R(k)
                            } else {
                                counter += 1;
                                Mop::A(k, pid * 1_000_000 + counter)
                            }
                        })
                        .collect();
                    log.line(&json!({"process": pid, "type": "invoke", "value": mops_json(&t, None)}));
                    match exec(&s, &q, &t).await {
                        Outcome::Ok(r) => log.line(&json!({"process": pid, "type": "ok", "value": mops_json(&t, Some(&r))})),
                        Outcome::Fail => log.line(&json!({"process": pid, "type": "fail", "value": mops_json(&t, None)})),
                        Outcome::Info(e) => {
                            eprintln!("process {pid}: {e}");
                            log.line(&json!({"process": pid, "type": "info", "value": mops_json(&t, None), "error": e}));
                        }
                    }
                }
            }));
        }
        for t in tasks {
            t.await.unwrap();
        }
    });
}

fn flag<T: std::str::FromStr>(args: &[String], name: &str, default: T) -> T {
    args.iter().position(|a| a == name).and_then(|i| args.get(i + 1)).and_then(|v| v.parse().ok()).unwrap_or(default)
}

fn signal(c: &Child, sig: i32) {
    unsafe {
        libc::kill(c.id() as i32, sig);
    }
}

fn run(args: &[String]) {
    let out: String = flag(args, "--out", "/home/yawd/.cache/elle-runs/run".to_string());
    let procs: usize = flag(args, "--procs", 3);
    let clients: usize = flag(args, "--clients", 3);
    let ops: usize = flag(args, "--ops", 200);
    let keys: u64 = flag(args, "--keys", 6);
    let secs: u64 = flag(args, "--secs", 120);
    let seed: u64 = flag(args, "--seed", 1);
    let nemesis: String = flag(args, "--nemesis", "kill,pause".to_string());
    let elle: String = flag(args, "--elle", "/home/yawd/tools/elle-cli".to_string());
    let _ = std::fs::remove_dir_all(&out);
    std::fs::create_dir_all(&out).unwrap();
    let root = format!("{out}/graph");
    let hist = format!("{out}/events.ndjson");

    tokio::runtime::Builder::new_multi_thread().enable_all().build().unwrap().block_on(async {
        let s = session(Omnigraph::init(&root, SCHEMA).await.unwrap());
        let data: String = (0..keys).map(|k| format!("{{\"type\":\"Reg\",\"data\":{{\"k\":{k},\"v\":[]}}}}\n")).collect();
        s.load("main", &data, LoadMode::Upsert).await.unwrap();
    });

    let exe = std::env::current_exe().unwrap();
    let spawn = |slot: usize, generation: usize| -> Child {
        let base = ((generation * procs + slot) * clients) as i64;
        Command::new(&exe)
            .args(["worker", &root, &base.to_string(), &clients.to_string(), &(seed + generation as u64 * 7919).to_string(), &ops.to_string(), &hist, &keys.to_string()])
            .stderr(OpenOptions::new().create(true).append(true).open(format!("{out}/workers.log")).unwrap())
            .spawn()
            .unwrap()
    };
    let mut slots: Vec<(Child, usize)> = (0..procs).map(|p| (spawn(p, 0), 0)).collect();
    let mut generation = 1;
    let mut rng = Rng(seed.wrapping_mul(0x2545_F491_4F6C_DD1D) | 1);
    let (mut kills, mut pauses) = (0, 0);
    let start = Instant::now();
    let faults: Vec<&str> = nemesis.split(',').filter(|f| !f.is_empty() && *f != "none").collect();
    while start.elapsed() < Duration::from_secs(secs) {
        std::thread::sleep(Duration::from_millis(500 + rng.below(1500)));
        if slots.iter_mut().all(|(c, _)| c.try_wait().unwrap().is_some()) {
            break;
        }
        if faults.is_empty() {
            continue;
        }
        let slot = rng.below(procs as u64) as usize;
        if slots[slot].0.try_wait().unwrap().is_some() {
            continue;
        }
        match faults[rng.below(faults.len() as u64) as usize] {
            "kill" => {
                signal(&slots[slot].0, libc::SIGKILL);
                let _ = slots[slot].0.wait();
                slots[slot] = (spawn(slot, generation), generation);
                generation += 1;
                kills += 1;
            }
            "pause" => {
                signal(&slots[slot].0, libc::SIGSTOP);
                std::thread::sleep(Duration::from_millis(200 + rng.below(3000)));
                signal(&slots[slot].0, libc::SIGCONT);
                pauses += 1;
            }
            other => panic!("unknown fault {other}"),
        }
    }
    for (c, _) in slots.iter_mut() {
        let _ = c.wait();
    }

    // One final read after every worker stopped: every completed append must be in it.
    let final_pid = 1_000_000i64;
    let log = Log::open(&hist);
    let t: Vec<Mop> = (0..keys as i64).map(Mop::R).collect();
    log.line(&json!({"process": final_pid, "type": "invoke", "value": mops_json(&t, None)}));
    let reads = tokio::runtime::Builder::new_current_thread().enable_all().build().unwrap().block_on(async {
        let s = session(Omnigraph::open(&root).await.unwrap());
        let (state, _) = read_regs(&s, &queries()).await.unwrap();
        (0..keys as i64).map(|k| Some(state.get(&k).cloned().unwrap_or_default())).collect::<Vec<_>>()
    });
    log.line(&json!({"process": final_pid, "type": "ok", "value": mops_json(&t, Some(&reads))}));

    // Assemble: index every event; an invoke a kill cut short completes as `info` at the end.
    let text = std::fs::read_to_string(&hist).unwrap();
    let mut events: Vec<Value> = text.lines().filter(|l| !l.trim().is_empty()).map(|l| serde_json::from_str(l).unwrap()).collect();
    let mut open: BTreeMap<i64, Value> = BTreeMap::new();
    let mut counts: BTreeMap<String, usize> = BTreeMap::new();
    for e in &events {
        let p = e["process"].as_i64().unwrap();
        let ty = e["type"].as_str().unwrap().to_string();
        *counts.entry(ty.clone()).or_default() += 1;
        if ty == "invoke" {
            open.insert(p, e["value"].clone());
        } else {
            open.remove(&p);
        }
    }
    for (p, v) in &open {
        events.push(json!({"process": p, "type": "info", "value": v, "error": "process killed"}));
    }
    for (i, e) in events.iter_mut().enumerate() {
        e["index"] = json!(i);
        if let Some(o) = e.as_object_mut() {
            o.remove("error");
        }
    }
    let history = format!("{out}/history.json");
    std::fs::write(&history, serde_json::to_string(&events).unwrap()).unwrap();
    println!(
        "events {} ({:?}), cut short by kills {}, kills {kills}, pauses {pauses}, {:.0}s",
        events.len(),
        counts,
        open.len(),
        start.elapsed().as_secs_f64()
    );

    let status = Command::new("clojure")
        .current_dir(&elle)
        .args(["-M:run", "-m", "list-append", "-f", "json", "-c", "strict-serializable", "-d", &format!("{out}/elle"), "-v", "json", &history])
        .stderr(std::process::Stdio::null())
        .output()
        .unwrap();
    let raw = String::from_utf8_lossy(&status.stdout);
    // elle-cli logs (e.g. plot timeouts) before its JSON verdict.
    let verdict = raw.find('{').map_or(&raw[..], |i| &raw[i..]);
    std::fs::write(format!("{out}/elle.json"), verdict.as_bytes()).unwrap();
    let head: String = verdict.chars().take(1500).collect();
    println!("elle: {head}");
    if !Path::new(&format!("{out}/elle.json")).exists() {
        println!("elle produced no output");
    }
}

fn main() {
    let args: Vec<String> = std::env::args().collect();
    match args.get(1).map(String::as_str) {
        Some("worker") => worker(&args[2..]),
        Some("run") => run(&args[2..]),
        _ => eprintln!("usage: omnigraph-elle-harness run [--procs N --clients N --ops N --keys N --secs N --seed N --nemesis kill,pause|none --out DIR]"),
    }
}
