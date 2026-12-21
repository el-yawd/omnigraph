//! Jepsen phase 2: Elle list-append histories recorded by HTTP clients of real `omnigraph-server`
//! processes over an S3 (RustFS) cluster root, with faults injected by the scripts in
//! `scripts/`. See NOTES.md.
//!
//! A transaction is 1-4 micro-ops over registers `Reg { k, v: [I64] }`. It runs as one read
//! (`POST /graphs/g/query`, one snapshot whose commit the answer names as `graph_commit_id`) and,
//! when it appends, one conditional mutation (`POST /graphs/g/mutate/if-graph-commit` with
//! `Omnigraph-If-Graph-Commit` set to that commit) upserting the new full lists.

use std::collections::BTreeMap;
use std::fs::OpenOptions;
use std::io::Write;
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use serde_json::{Value, json};

const API: &str = "0.15";
const TOKEN: &str = "jep-token";

fn queries() -> String {
    let mut q = String::from("query regs() { match { $r: Reg } return { $r.k, $r.v } }\n");
    for n in 1..=4 {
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

fn parse_regs(rows: &Value) -> BTreeMap<i64, Vec<i64>> {
    let mut out = BTreeMap::new();
    for row in rows.as_array().into_iter().flatten() {
        let Some(obj) = row.as_object() else { continue };
        let field = |suffix: &str| obj.iter().find(|(name, _)| name.ends_with(suffix)).map(|(_, x)| x);
        let Some(k) = field("k").and_then(|x| x.as_i64()) else { continue };
        let list = field("v").and_then(|x| x.as_array()).map(|a| a.iter().filter_map(|e| e.as_i64()).collect()).unwrap_or_default();
        out.insert(k, list);
    }
    out
}

struct Log(Mutex<std::fs::File>);
impl Log {
    fn open(path: &str) -> Self {
        Log(Mutex::new(OpenOptions::new().create(true).append(true).open(path).unwrap()))
    }
    /// One `write` of a whole line on an `O_APPEND` file, under one lock: file order is the
    /// real-time order of the events.
    fn line(&self, v: &Value) {
        let mut s = v.to_string();
        s.push('\n');
        self.0.lock().unwrap().write_all(s.as_bytes()).unwrap();
    }
}

fn now_ms() -> u128 {
    SystemTime::now().duration_since(UNIX_EPOCH).unwrap().as_millis()
}

/// What one HTTP exchange settled.
enum Reply {
    Ok(Value),
    /// The server says nothing was written: `412 precondition_failed`, or `disposition.effects`
    /// of `none` on a response carrying the contract header.
    Nothing(String),
    /// Anything else: transport failure, timeout, unknown or partial effects, missing header.
    Unknown(String),
}

async fn post(http: &reqwest::Client, url: &str, body: &Value, head: Option<&str>) -> Reply {
    let mut req = http
        .post(url)
        .header("Omnigraph-Http-Api", API)
        .header("authorization", format!("Bearer {TOKEN}"))
        .json(body);
    if let Some(h) = head {
        req = req.header("Omnigraph-If-Graph-Commit", h);
    }
    let resp = match req.send().await {
        Ok(r) => r,
        // Clients connect to the server directly (no proxy), so a refused connect sent no byte.
        Err(e) if e.is_connect() => return Reply::Nothing(format!("connect: {e}")),
        Err(e) => return Reply::Unknown(format!("transport: {e}")),
    };
    let status = resp.status().as_u16();
    let header_ok = resp.headers().get("Omnigraph-Http-Api").and_then(|v| v.to_str().ok()) == Some(API);
    let text = match resp.text().await {
        Ok(t) => t,
        Err(e) => return Reply::Unknown(format!("body {status}: {e}")),
    };
    // The server docs: a missing or incompatible response header leaves effects unknown.
    if !header_ok {
        return Reply::Unknown(format!("{status} without contract header: {}", &text[..text.len().min(200)]));
    }
    let v: Value = match serde_json::from_str(&text) {
        Ok(v) => v,
        Err(_) => return Reply::Unknown(format!("{status} unparsable: {}", &text[..text.len().min(200)])),
    };
    if status == 200 {
        return Reply::Ok(v);
    }
    let code = v["code"].as_str().unwrap_or("?").to_string();
    let effects = v["disposition"]["effects"].as_str().unwrap_or("?").to_string();
    let msg = format!("{status} {code} effects={effects} {}", v["error"].as_str().unwrap_or("").chars().take(300).collect::<String>());
    if (status == 412 && code == "precondition_failed") || effects == "none" {
        Reply::Nothing(msg)
    } else {
        Reply::Unknown(msg)
    }
}

enum Outcome {
    Ok(Vec<Option<Vec<i64>>>, Option<String>, Option<String>),
    /// Nothing written. `true` when the read failed, so no write was sent and nothing was
    /// observed: the checker drops such a transaction.
    Fail(String, bool),
    Info(String),
}

async fn read_regs(http: &reqwest::Client, base: &str, q: &str) -> Result<(BTreeMap<i64, Vec<i64>>, Option<String>), Reply> {
    let body = json!({"query": q, "name": "regs", "branch": "main"});
    match post(http, &format!("{base}/graphs/g/query"), &body, None).await {
        Reply::Ok(v) => Ok((parse_regs(&v["rows"]), v["graph_commit_id"].as_str().map(str::to_string))),
        other => Err(other),
    }
}

async fn exec(http: &reqwest::Client, base: &str, q: &str, t: &[Mop], plant: bool) -> Outcome {
    let (state, head) = match read_regs(http, base, q).await {
        Ok(x) => x,
        // A failed read sent no write: the transaction had no effect.
        Err(Reply::Nothing(e)) | Err(Reply::Unknown(e)) => return Outcome::Fail(format!("read: {e}"), true),
        Err(Reply::Ok(_)) => unreachable!(),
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
        return Outcome::Ok(reads, head, None);
    }
    let Some(head) = head else { return Outcome::Fail("read returned no graph_commit_id".into(), false) };
    let mut params = serde_json::Map::new();
    for (i, (k, l)) in written.iter().enumerate() {
        params.insert(format!("k{i}"), json!(k));
        params.insert(format!("v{i}"), json!(l));
    }
    let body = json!({"query": q, "name": format!("up{}", written.len()), "params": params, "branch": "main"});
    // JEP_PLANT_NO_HEADER=1 is a planted lost-update bug: the unconditional route, no header.
    let reply = if plant {
        post(http, &format!("{base}/graphs/g/mutate"), &body, None).await
    } else {
        post(http, &format!("{base}/graphs/g/mutate/if-graph-commit"), &body, Some(&head)).await
    };
    match reply {
        Reply::Ok(v) => {
            let commit = v["commit"]["commit_id"].as_str().or(v["commit"]["id"].as_str()).map(str::to_string);
            let commit = commit.or_else(|| Some(v["commit"].to_string()));
            Outcome::Ok(reads, Some(head), commit)
        }
        Reply::Nothing(e) => Outcome::Fail(e, false),
        Reply::Unknown(e) => Outcome::Info(e),
    }
}

fn flag<T: std::str::FromStr>(args: &[String], name: &str, default: T) -> T {
    args.iter().position(|a| a == name).and_then(|i| args.get(i + 1)).and_then(|v| v.parse().ok()).unwrap_or(default)
}
fn sflag(args: &[String], name: &str, default: &str) -> String {
    args.iter().position(|a| a == name).and_then(|i| args.get(i + 1)).cloned().unwrap_or_else(|| default.to_string())
}

/// `clients`: N concurrent clients, each bound to one server URL (round-robin over `--urls`).
/// Each transaction appends `invoke` before its first request and its completion after the
/// answer. A client whose transaction ended `info` continues under a fresh process id.
async fn clients(args: &[String]) {
    let urls: Vec<String> = sflag(args, "--urls", "http://127.0.0.1:18081").split(',').map(str::to_string).collect();
    let n: usize = flag(args, "--clients", 4);
    let secs: u64 = flag(args, "--secs", 60);
    let seed: u64 = flag(args, "--seed", 1);
    let keys: u64 = flag(args, "--keys", 6);
    let timeout_ms: u64 = flag(args, "--timeout-ms", 20_000);
    let hist = sflag(args, "--hist", "events.ndjson");
    let side = sflag(args, "--side", "side.ndjson");
    let plant = std::env::var_os("JEP_PLANT_NO_HEADER").is_some();
    let log = Arc::new(Log::open(&hist));
    let side = Arc::new(Log::open(&side));
    let http = reqwest::Client::builder().timeout(Duration::from_millis(timeout_ms)).pool_max_idle_per_host(0).build().unwrap();
    let deadline = Instant::now() + Duration::from_secs(secs);
    let counter = Arc::new(std::sync::atomic::AtomicI64::new(1));
    let q = Arc::new(queries());
    let mut tasks = Vec::new();
    for c in 0..n {
        let (log, side, http, q, counter) = (log.clone(), side.clone(), http.clone(), q.clone(), counter.clone());
        let base = urls[c % urls.len()].clone();
        tasks.push(tokio::spawn(async move {
            let mut rng = Rng(seed.wrapping_mul(0x9E37_79B9_7F4A_7C15) ^ (c as u64 + 1).wrapping_mul(0xD1B5_4A32_D192_ED03) | 1);
            let mut pid = c as i64;
            while Instant::now() < deadline {
                let len = 1 + rng.below(4) as usize;
                let t: Vec<Mop> = (0..len)
                    .map(|_| {
                        let k = rng.below(keys) as i64;
                        if rng.below(2) == 0 { Mop::R(k) } else { Mop::A(k, counter.fetch_add(1, std::sync::atomic::Ordering::SeqCst)) }
                    })
                    .collect();
                log.line(&json!({"process": pid, "type": "invoke", "value": mops_json(&t, None)}));
                let t0 = now_ms();
                let out = exec(&http, &base, &q, &t, plant).await;
                let t1 = now_ms();
                match out {
                    Outcome::Ok(reads, head, commit) => {
                        log.line(&json!({"process": pid, "type": "ok", "value": mops_json(&t, Some(&reads))}));
                        side.line(&json!({"p": pid, "url": base, "t0": t0, "t1": t1, "type": "ok", "read_head": head, "commit": commit, "value": mops_json(&t, Some(&reads))}));
                    }
                    Outcome::Fail(e, noop) => {
                        log.line(&json!({"process": pid, "type": "fail", "value": mops_json(&t, None), "noop": noop}));
                        side.line(&json!({"p": pid, "url": base, "t0": t0, "t1": t1, "type": "fail", "err": e}));
                        // A server that is down or not ready: do not spin.
                        if noop {
                            tokio::time::sleep(Duration::from_millis(250)).await;
                        }
                    }
                    Outcome::Info(e) => {
                        log.line(&json!({"process": pid, "type": "info", "value": mops_json(&t, None)}));
                        side.line(&json!({"p": pid, "url": base, "t0": t0, "t1": t1, "type": "info", "err": e, "value": mops_json(&t, None)}));
                        pid += n as i64;
                    }
                }
            }
        }));
    }
    for t in tasks {
        t.await.unwrap();
    }
}

/// `final`: one read of every key through `--url`, retried until a server answers.
async fn final_read(args: &[String]) {
    let url = sflag(args, "--url", "http://127.0.0.1:18081");
    let keys: i64 = flag(args, "--keys", 6);
    let hist = sflag(args, "--hist", "events.ndjson");
    let log = Log::open(&hist);
    let http = reqwest::Client::builder().timeout(Duration::from_secs(30)).build().unwrap();
    let t: Vec<Mop> = (0..keys).map(Mop::R).collect();
    let pid = 1_000_000i64;
    let start = Instant::now();
    loop {
        log.line(&json!({"process": pid, "type": "invoke", "value": mops_json(&t, None)}));
        match read_regs(&http, &url, &queries()).await {
            Ok((state, head)) => {
                let reads: Vec<_> = (0..keys).map(|k| Some(state.get(&k).cloned().unwrap_or_default())).collect();
                log.line(&json!({"process": pid, "type": "ok", "value": mops_json(&t, Some(&reads))}));
                println!("final read at {head:?}: {}", serde_json::to_string(&state).unwrap());
                return;
            }
            Err(Reply::Nothing(e)) | Err(Reply::Unknown(e)) => {
                log.line(&json!({"process": pid, "type": "fail", "value": mops_json(&t, None), "noop": true}));
                eprintln!("final read failed: {e}");
                if start.elapsed() > Duration::from_secs(180) {
                    panic!("no final read");
                }
                tokio::time::sleep(Duration::from_secs(2)).await;
            }
            Err(Reply::Ok(_)) => unreachable!(),
        }
    }
}

/// `check`: index the events, then run elle-cli (list-append) on them.
fn check(args: &[String]) {
    let hist = sflag(args, "--hist", "events.ndjson");
    // elle-cli runs with its own working directory, so every path it gets is absolute.
    let out = std::fs::canonicalize(sflag(args, "--out", ".")).unwrap().to_string_lossy().into_owned();
    let model = sflag(args, "--model", "strict-serializable");
    let elle = std::env::var("ELLE_CLI").unwrap_or_else(|_| "/home/yawd/tools/elle-cli".into());
    let text = std::fs::read_to_string(&hist).unwrap();
    let raw: Vec<Value> = text.lines().filter(|l| !l.trim().is_empty()).map(|l| serde_json::from_str(l).unwrap()).collect();
    // Drop each transaction whose read failed (`noop`): it wrote and observed nothing.
    let mut keep = vec![true; raw.len()];
    let mut open_at: BTreeMap<i64, usize> = BTreeMap::new();
    let mut noops = 0usize;
    for (i, e) in raw.iter().enumerate() {
        let p = e["process"].as_i64().unwrap();
        if e["type"] == "invoke" {
            open_at.insert(p, i);
        } else if let Some(j) = open_at.remove(&p) {
            if e["noop"] == true {
                keep[i] = false;
                keep[j] = false;
                noops += 1;
            }
        }
    }
    let mut events: Vec<Value> = raw
        .into_iter()
        .zip(keep)
        .filter(|(_, k)| *k)
        .map(|(mut e, _)| {
            e.as_object_mut().unwrap().remove("noop");
            e
        })
        .collect();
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
        events.push(json!({"process": p, "type": "info", "value": v}));
    }
    for (i, e) in events.iter_mut().enumerate() {
        e["index"] = json!(i);
    }
    let history = format!("{out}/history.json");
    std::fs::write(&history, serde_json::to_string(&events).unwrap()).unwrap();
    println!("events {} {:?}, unterminated {}, dropped read-failed {}", events.len(), counts, open.len(), noops);
    let status = std::process::Command::new("clojure")
        .current_dir(&elle)
        .args(["-M:run", "-m", "list-append", "-f", "json", "-c", &model, "-d", &format!("{out}/elle-{model}"), "-v", "json", &history])
        .stderr(std::process::Stdio::null())
        .output()
        .unwrap();
    let raw = String::from_utf8_lossy(&status.stdout);
    let verdict = raw.find('{').map_or(&raw[..], |i| &raw[i..]);
    std::fs::write(format!("{out}/elle-{model}.json"), verdict.as_bytes()).unwrap();
    let head = match serde_json::from_str::<Value>(verdict) {
        Ok(v) => format!("valid?={} anomaly-types={} not={}", v["valid?"], v["anomaly-types"], v["not"]),
        Err(_) => format!("unparsed: {}", verdict.chars().take(400).collect::<String>()),
    };
    println!("elle {model}: {head}");
}

#[tokio::main]
async fn main() {
    let args: Vec<String> = std::env::args().collect();
    match args.get(1).map(String::as_str) {
        Some("clients") => clients(&args[2..]).await,
        Some("final") => final_read(&args[2..]).await,
        Some("check") => check(&args[2..]),
        _ => eprintln!("usage: omnigraph-jepsen2 clients|final|check [flags]; see NOTES.md"),
    }
}
