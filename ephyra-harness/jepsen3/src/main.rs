//! Jepsen phase 3: branch create, merge (with and without deleting the source), delete and
//! recreate, `optimize` and direct `cleanup`, against real `omnigraph-server` processes over an
//! S3 (RustFS) cluster root, with the phase-2 faults. See NOTES.md.
//!
//! The workload inserts elements with globally unique keys (`Elem { k: I64 @key, b: String }`),
//! never updates or deletes, so merges never conflict and a branch's visible set only grows.
//! The checker (`check`) is model-based over these insert-only sets.

use std::collections::{BTreeSet, HashSet};
use std::fs::OpenOptions;
use std::io::Write;
use std::sync::atomic::{AtomicI64, AtomicU64, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use serde_json::{Value, json};

const API: &str = "0.15";
const TOKEN: &str = "jep-token";
const WS: [&str; 3] = ["w1", "w2", "w3"];

fn queries() -> String {
    let mut q = String::from("query all() { match { $e: Elem } return { $e.k } }\n");
    for n in 1..=4 {
        let params: Vec<String> = (0..n).map(|i| format!("$k{i}: I64")).collect();
        let stmts: Vec<String> = (0..n).map(|i| format!("insert Elem {{ k: $k{i}, b: $b }}")).collect();
        q.push_str(&format!("query ins{n}({}, $b: String) {{ {} }}\n", params.join(", "), stmts.join(" ")));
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

/// A sorted key set as inclusive ranges `[[a, b], ...]`: keys come from one counter, so sets are
/// mostly runs and the history stays small.
fn to_ranges(keys: &BTreeSet<i64>) -> Value {
    let mut out: Vec<Value> = Vec::new();
    let mut cur: Option<(i64, i64)> = None;
    for &k in keys {
        cur = match cur {
            Some((a, b)) if k == b + 1 => Some((a, k)),
            Some((a, b)) => {
                out.push(json!([a, b]));
                Some((k, k))
            }
            None => Some((k, k)),
        };
    }
    if let Some((a, b)) = cur {
        out.push(json!([a, b]));
    }
    Value::Array(out)
}
fn from_ranges(v: &Value) -> BTreeSet<i64> {
    let mut s = BTreeSet::new();
    for r in v.as_array().into_iter().flatten() {
        let (a, b) = (r[0].as_i64().unwrap(), r[1].as_i64().unwrap());
        s.extend(a..=b);
    }
    s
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

/// A canonical ULID for an optimize `operation_id` (48-bit ms time, 80 random bits).
fn ulid(rng: &mut Rng) -> String {
    const A: &[u8] = b"0123456789ABCDEFGHJKMNPQRSTVWXYZ";
    let t = now_ms() as u128;
    let r = ((rng.next() as u128) << 16 | (rng.next() as u128 & 0xffff)) & ((1u128 << 80) - 1);
    let v = (t << 80) | r;
    (0..26).rev().map(|i| A[((v >> (i * 5)) & 31) as usize] as char).collect()
}

/// What one HTTP exchange settled.
enum Reply {
    Ok(Value),
    /// The server says nothing was written: `disposition.effects` of `none` on a response
    /// carrying the contract header, or a refused TCP connect. (code, message)
    Nothing(String, String),
    /// Anything else: transport failure, timeout, unknown or partial effects, missing header.
    Unknown(String),
}

async fn send(http: &reqwest::Client, method: &str, url: &str, body: Option<&Value>) -> Reply {
    let mut req = match method {
        "GET" => http.get(url),
        "DELETE" => http.delete(url),
        _ => http.post(url),
    }
    .header("Omnigraph-Http-Api", API)
    .header("authorization", format!("Bearer {TOKEN}"));
    if let Some(b) = body {
        req = req.json(b);
    }
    let resp = match req.send().await {
        Ok(r) => r,
        // Clients connect to the server directly (no proxy), so a refused connect sent no byte.
        Err(e) if e.is_connect() => return Reply::Nothing("connect".into(), format!("connect: {e}")),
        Err(e) => return Reply::Unknown(format!("transport: {e}")),
    };
    let status = resp.status().as_u16();
    let header_ok = resp.headers().get("Omnigraph-Http-Api").and_then(|v| v.to_str().ok()) == Some(API);
    let text = match resp.text().await {
        Ok(t) => t,
        Err(e) => return Reply::Unknown(format!("body {status}: {e}")),
    };
    if !header_ok {
        return Reply::Unknown(format!("{status} without contract header: {}", &text[..text.len().min(200)]));
    }
    let v: Value = match serde_json::from_str(&text) {
        Ok(v) => v,
        Err(_) => return Reply::Unknown(format!("{status} unparsable: {}", &text[..text.len().min(200)])),
    };
    if status == 200 || status == 202 {
        return Reply::Ok(v);
    }
    let code = v["code"].as_str().unwrap_or("?").to_string();
    let effects = v["disposition"]["effects"].as_str().unwrap_or("?").to_string();
    let msg = format!("{status} {code} effects={effects} {}", v["error"].as_str().unwrap_or("").chars().take(300).collect::<String>());
    if effects == "none" { Reply::Nothing(code, msg) } else { Reply::Unknown(msg) }
}

fn parse_keys(rows: &Value) -> BTreeSet<i64> {
    rows.as_array().into_iter().flatten().filter_map(|r| r.as_object()?.values().next()?.as_i64()).collect()
}

fn commit_json(c: &Value) -> Value {
    if c.is_null() {
        return Value::Null;
    }
    json!({"id": c["graph_commit_id"], "parent": c["parent_commit_id"], "mparent": c["merged_parent_commit_id"], "branch": c["graph_branch"]})
}

struct Ctx {
    http: reqwest::Client,
    log: Log,
    side: Log,
    keys: AtomicI64,
    ops: AtomicU64,
    q: String,
    plant_deleted: bool,
}

/// The result of one recorded operation: its completion type and fields.
struct Done {
    ty: &'static str,
    f: Value,
}
fn ok(f: Value) -> Done {
    Done { ty: "ok", f }
}

impl Ctx {
    /// Records invoke, runs `op`, records the completion. Returns the completion.
    async fn record<F, Fut>(&self, p: i64, srv: &str, kind: &str, inv: Value, op: F) -> (String, Value)
    where
        F: FnOnce() -> Fut,
        Fut: std::future::Future<Output = Done>,
    {
        let id = self.ops.fetch_add(1, Ordering::SeqCst);
        let port = srv.rsplit(':').next().unwrap_or("").to_string();
        let mut e = json!({"id": id, "p": p, "type": "invoke", "f": kind, "srv": port});
        merge_obj(&mut e, &inv);
        self.log.line(&e);
        let t0 = now_ms();
        let d = op().await;
        let mut e = json!({"id": id, "p": p, "type": d.ty, "f": kind, "srv": port});
        merge_obj(&mut e, &inv);
        merge_obj(&mut e, &d.f);
        self.log.line(&e);
        self.side.line(&json!({"id": id, "t0": t0, "t1": now_ms(), "srv": port, "f": kind, "type": d.ty, "err": d.f.get("err")}));
        (d.ty.to_string(), d.f)
    }
}

fn merge_obj(a: &mut Value, b: &Value) {
    if let (Some(a), Some(b)) = (a.as_object_mut(), b.as_object()) {
        for (k, v) in b {
            a.insert(k.clone(), v.clone());
        }
    }
}

fn fail_or_info(r: Reply) -> Done {
    match r {
        Reply::Nothing(code, e) => Done { ty: "fail", f: json!({"code": code, "err": e}) },
        Reply::Unknown(e) => Done { ty: "info", f: json!({"err": e}) },
        Reply::Ok(_) => unreachable!(),
    }
}

async fn do_insert(ctx: &Ctx, p: i64, base: &str, branch: &str, n: usize) -> (String, Value) {
    let first = ctx.keys.fetch_add(n as i64, Ordering::SeqCst);
    let ks: Vec<i64> = (first..first + n as i64).collect();
    let mut params = serde_json::Map::new();
    for (i, k) in ks.iter().enumerate() {
        params.insert(format!("k{i}"), json!(k));
    }
    params.insert("b".into(), json!(branch));
    let body = json!({"query": ctx.q, "name": format!("ins{n}"), "params": params, "branch": branch});
    let url = format!("{base}/graphs/g/mutate");
    ctx.record(p, base, "insert", json!({"branch": branch, "keys": ks}), || async {
        match send(&ctx.http, "POST", &url, Some(&body)).await {
            Reply::Ok(v) => ok(json!({"commit": commit_json(&v["commit"])})),
            r => fail_or_info(r),
        }
    })
    .await
}

async fn read_branch(ctx: &Ctx, base: &str, branch: Option<&str>, snapshot: Option<&str>) -> Done {
    let mut body = json!({"query": ctx.q, "name": "all"});
    if let Some(b) = branch {
        body["branch"] = json!(b);
    }
    if let Some(s) = snapshot {
        body["snapshot"] = json!(s);
    }
    match send(&ctx.http, "POST", &format!("{base}/graphs/g/query"), Some(&body)).await {
        Reply::Ok(v) => ok(json!({"set": to_ranges(&parse_keys(&v["rows"])), "commit": v["graph_commit_id"]})),
        // A read writes nothing: every failure is `fail`.
        Reply::Nothing(code, e) => Done { ty: "fail", f: json!({"code": code, "err": e}) },
        Reply::Unknown(e) => Done { ty: "fail", f: json!({"code": "unknown", "err": e}) },
    }
}

async fn do_read(ctx: &Ctx, p: i64, base: &str, branch: &str) -> (String, Value) {
    ctx.record(p, base, "read", json!({"branch": branch}), || read_branch(ctx, base, Some(branch), None)).await
}

async fn do_create(ctx: &Ctx, p: i64, base: &str, name: &str) -> (String, Value) {
    let url = format!("{base}/graphs/g/branches");
    let body = json!({"name": name, "from": "main"});
    ctx.record(p, base, "create", json!({"branch": name}), || async {
        match send(&ctx.http, "POST", &url, Some(&body)).await {
            Reply::Ok(v) => ok(json!({"from_commit": v["from_commit_id"]})),
            r => fail_or_info(r),
        }
    })
    .await
}

async fn do_delete(ctx: &Ctx, p: i64, base: &str, name: &str) -> (String, Value) {
    let url = format!("{base}/graphs/g/branches/{name}");
    ctx.record(p, base, "delete", json!({"branch": name}), || async {
        match send(&ctx.http, "DELETE", &url, None).await {
            Reply::Ok(_) => ok(json!({})),
            r => fail_or_info(r),
        }
    })
    .await
}

async fn do_merge(ctx: &Ctx, p: i64, base: &str, src: &str, dst: &str, delete: bool) -> (String, Value) {
    let url = format!("{base}/graphs/g/branches/merge");
    let mut body = json!({"source": src, "target": dst});
    if delete {
        body["delete_branch"] = json!(true);
    }
    ctx.record(p, base, "merge", json!({"src": src, "dst": dst, "delete": delete}), || async {
        match send(&ctx.http, "POST", &url, Some(&body)).await {
            Reply::Ok(v) => {
                let mut f = json!({"outcome": v["outcome"], "commit": commit_json(&v["commit"])});
                if delete {
                    f["deleted"] = v["branch_deleted"].clone();
                    f["delete_code"] = v["branch_delete_error_details"]["code"].clone();
                    f["delete_effects"] = v["branch_delete_error_details"]["disposition"]["effects"].clone();
                    f["delete_err"] = v["branch_delete_error_details"]["error"].clone();
                    // JEP_PLANT_DELETED=1: a planted bug, a source kept by the precondition
                    // recorded as deleted.
                    if ctx.plant_deleted && v["branch_deleted"] == false {
                        f["deleted"] = json!(true);
                        f["planted"] = json!(true);
                    }
                }
                ok(f)
            }
            r => fail_or_info(r),
        }
    })
    .await
}

/// The detailed listing: per branch, `ready`, `not_ready` or `retiring`.
async fn do_list(ctx: &Ctx, p: i64, base: &str) -> (String, Value) {
    let url = format!("{base}/graphs/g/branches?detailed=true");
    ctx.record(p, base, "list", json!({}), || async {
        match send(&ctx.http, "GET", &url, None).await {
            Reply::Ok(v) => {
                let mut st = serde_json::Map::new();
                for d in v["details"].as_array().into_iter().flatten() {
                    let s = if d["retirement_pending"] == true {
                        "retiring"
                    } else if d["head"].is_null() {
                        "not_ready"
                    } else {
                        "ready"
                    };
                    st.insert(d["name"].as_str().unwrap_or("?").to_string(), json!({"s": s, "head": d["head"]["graph_commit_id"], "created": d["created_at"], "from_commit": d["from_commit_id"]}));
                }
                for b in v["branches"].as_array().into_iter().flatten() {
                    let b = b.as_str().unwrap_or("?").to_string();
                    st.entry(b).or_insert(json!({"s": "unlisted"}));
                }
                ok(json!({"state": st}))
            }
            Reply::Nothing(code, e) => Done { ty: "fail", f: json!({"code": code, "err": e}) },
            Reply::Unknown(e) => Done { ty: "fail", f: json!({"code": "unknown", "err": e}) },
        }
    })
    .await
}

async fn do_optimize(ctx: &Ctx, p: i64, base: &str, rng: &mut Rng) -> (String, Value) {
    let opid = ulid(rng);
    let url = format!("{base}/graphs/g/operations/optimize");
    let body = json!({"operation_id": opid, "max_gate_hold_ms": 10000});
    ctx.record(p, base, "optimize", json!({"opid": opid}), || async {
        let mut r = send(&ctx.http, "POST", &url, Some(&body)).await;
        let t = Instant::now();
        loop {
            match r {
                Reply::Ok(v) => {
                    let st = v["operation"]["state"].as_str().unwrap_or("?").to_string();
                    if matches!(st.as_str(), "succeeded" | "failed" | "cancelled" | "interrupted") {
                        return ok(json!({"state": st, "published": v["operation"]["outcome"]["published_commit"]}));
                    }
                    if t.elapsed() > Duration::from_secs(60) {
                        return Done { ty: "info", f: json!({"err": format!("still {st}")}) };
                    }
                }
                other => return fail_or_info(other),
            }
            tokio::time::sleep(Duration::from_millis(300)).await;
            r = send(&ctx.http, "GET", &format!("{base}/graphs/g/operations/{opid}"), None).await;
            // A lookup that failed leaves the operation's outcome unknown.
            if let Reply::Nothing(_, e) = r {
                r = Reply::Unknown(e);
            }
        }
    })
    .await
}

/// The owner of a branch name resolves what the name holds after an unknown lifecycle outcome:
/// lists, then deletes a not-ready or retiring branch (documented recovery, recovery.md).
/// Returns whether the name holds a ready branch afterwards, or None if the listing failed.
async fn resolve(ctx: &Ctx, p: i64, base: &str, name: &str) -> Option<bool> {
    let (ty, f) = do_list(ctx, p, base).await;
    if ty != "ok" {
        return None;
    }
    match f["state"][name]["s"].as_str() {
        None => Some(false),
        Some("ready") => Some(true),
        Some(_) => {
            let (ty, f) = do_delete(ctx, p, base, name).await;
            if ty == "ok" || f["code"] == "not_found" { Some(false) } else { None }
        }
    }
}

/// `clients`: N concurrent clients, each bound to one server URL (round robin over `--urls`).
/// Clients 0..3 each own one branch name's lifecycle (create, delete, merge-and-delete), so the
/// incarnations of a name are sequential; every client inserts, reads and merges anywhere.
async fn clients(args: &[String]) {
    let urls: Vec<String> = sflag(args, "--urls", "http://127.0.0.1:18081").split(',').map(str::to_string).collect();
    let n: usize = flag(args, "--clients", 5);
    let secs: u64 = flag(args, "--secs", 60);
    let seed: u64 = flag(args, "--seed", 1);
    let timeout_ms: u64 = flag(args, "--timeout-ms", 45_000);
    let optimize = args.iter().any(|a| a == "--optimize");
    let http = reqwest::Client::builder().timeout(Duration::from_millis(timeout_ms)).pool_max_idle_per_host(0).build().unwrap();
    let ctx = Arc::new(Ctx {
        http,
        log: Log::open(&sflag(args, "--hist", "events.ndjson")),
        side: Log::open(&sflag(args, "--side", "side.ndjson")),
        keys: AtomicI64::new(1),
        ops: AtomicU64::new(0),
        q: queries(),
        plant_deleted: std::env::var_os("JEP_PLANT_DELETED").is_some(),
    });
    let deadline = Instant::now() + Duration::from_secs(secs);
    let mut tasks = Vec::new();
    for c in 0..n {
        let ctx = ctx.clone();
        let base = urls[c % urls.len()].clone();
        tasks.push(tokio::spawn(async move {
            let mut rng = Rng(seed.wrapping_mul(0x9E37_79B9_7F4A_7C15) ^ (c as u64 + 1).wrapping_mul(0xD1B5_4A32_D192_ED03) | 1);
            let owned = WS.get(c).copied();
            // None: unknown, resolve by listing first.
            let mut present: Option<bool> = if owned.is_some() { Some(false) } else { Some(true) };
            let p = c as i64;
            while Instant::now() < deadline {
                if let Some(name) = owned {
                    if present.is_none() {
                        present = resolve(&ctx, p, &base, name).await;
                        if present.is_none() {
                            tokio::time::sleep(Duration::from_millis(250)).await;
                        }
                        continue;
                    }
                    let r = rng.below(100);
                    if present == Some(false) {
                        let (ty, f) = do_create(&ctx, p, &base, name).await;
                        present = match ty.as_str() {
                            "ok" => Some(true),
                            "fail" if f["code"] == "branch_exists" || f["code"] == "branch_not_ready" || f["code"] == "branch_deleted" => None,
                            "fail" => {
                                tokio::time::sleep(Duration::from_millis(250)).await;
                                Some(false)
                            }
                            _ => None,
                        };
                        continue;
                    }
                    if r < 5 {
                        let (ty, f) = do_delete(&ctx, p, &base, name).await;
                        present = match ty.as_str() {
                            "ok" => Some(false),
                            "fail" if f["code"] == "not_found" => Some(false),
                            "fail" if f["code"] == "connect" => Some(true),
                            _ => None,
                        };
                        continue;
                    }
                    if r < 12 {
                        let (ty, f) = do_merge(&ctx, p, &base, name, "main", true).await;
                        present = match ty.as_str() {
                            "ok" if f["deleted"] == true => Some(false),
                            // A delete step that failed for another reason than the source
                            // having moved may have left part of the delete behind (D12).
                            "ok" if f["delete_code"] != "precondition_failed" && f["delete_effects"] != "none" => None,
                            "ok" => Some(true),
                            "fail" if f["code"] == "not_found" => Some(false),
                            "fail" if f["code"] == "connect" => Some(true),
                            _ => None,
                        };
                        continue;
                    }
                }
                // Shared operations.
                let r = rng.below(100);
                let pick = |rng: &mut Rng| -> &'static str {
                    match rng.below(4) {
                        0 => "main",
                        i => WS[i as usize - 1],
                    }
                };
                let ty = if r < 42 {
                    let b = pick(&mut rng);
                    let k = 1 + rng.below(4) as usize;
                    do_insert(&ctx, p, &base, b, k).await.0
                } else if r < 74 {
                    let b = pick(&mut rng);
                    do_read(&ctx, p, &base, b).await.0
                } else if r < 84 {
                    let w = WS[rng.below(3) as usize];
                    do_merge(&ctx, p, &base, w, "main", false).await.0
                } else if r < 92 {
                    let w = WS[rng.below(3) as usize];
                    do_merge(&ctx, p, &base, "main", w, false).await.0
                } else if r < 97 || !optimize || c != n - 1 {
                    let a = WS[rng.below(3) as usize];
                    let b = WS[rng.below(3) as usize];
                    if a == b {
                        do_read(&ctx, p, &base, a).await.0
                    } else {
                        do_merge(&ctx, p, &base, a, b, false).await.0
                    }
                } else {
                    do_optimize(&ctx, p, &base, &mut rng).await.0
                };
                if ty == "fail" {
                    // A server that is down, not ready or refusing: do not spin.
                    tokio::time::sleep(Duration::from_millis(100)).await;
                }
            }
        }));
    }
    for t in tasks {
        t.await.unwrap();
    }
}

/// `final`: the quiescent phase through one live server, appended to the same history.
/// 1. Recover every documented intermediate state (not ready: delete; retiring: delete) and
///    recreate every absent work branch. 2. Read every branch. 3. Merge every work branch into
///    `main`. 4. Read every branch again. 5. Backfill the content and parents of every commit the
///    history names, by snapshot reads and commit lookups.
async fn final_phase(args: &[String]) {
    let base = sflag(args, "--url", "http://127.0.0.1:18081");
    let hist = sflag(args, "--hist", "events.ndjson");
    let cap: usize = flag(args, "--backfill", 6000);
    let start_ops: u64 = flag(args, "--first-op", 10_000_000);
    let http = reqwest::Client::builder().timeout(Duration::from_secs(60)).build().unwrap();
    let ctx = Arc::new(Ctx {
        http,
        log: Log::open(&hist),
        side: Log::open(&sflag(args, "--side", "side.ndjson")),
        keys: AtomicI64::new(i64::MAX / 2),
        ops: AtomicU64::new(start_ops),
        q: queries(),
        plant_deleted: false,
    });
    let p = 1_000_000;
    let t = Instant::now();
    let state = loop {
        let (ty, f) = do_list(&ctx, p, &base).await;
        if ty == "ok" {
            break f["state"].clone();
        }
        if t.elapsed() > Duration::from_secs(240) {
            println!("FINAL: no listing in 240 s");
            return;
        }
        tokio::time::sleep(Duration::from_secs(2)).await;
    };
    println!("final listing: {state}");
    for w in WS {
        match state[w]["s"].as_str() {
            Some("ready") => {}
            Some(s) => {
                let (ty, f) = do_delete(&ctx, p, &base, w).await;
                println!("recover {w} ({s}): delete {ty} {}", f["err"]);
                let (ty, f) = do_create(&ctx, p, &base, w).await;
                println!("recreate {w}: {ty} {}", f["err"]);
            }
            None => {
                let (ty, f) = do_create(&ctx, p, &base, w).await;
                println!("create absent {w}: {ty} {}", f["err"]);
            }
        }
    }
    let all: Vec<&str> = std::iter::once("main").chain(WS).collect();
    for b in &all {
        let (ty, f) = do_read(&ctx, p, &base, b).await;
        println!("final read {b}: {ty} {}", f["err"]);
    }
    for w in WS {
        let (ty, f) = do_merge(&ctx, p, &base, w, "main", false).await;
        println!("final merge {w}->main: {ty} {} {}", f["outcome"], f["err"]);
    }
    for b in &all {
        let (ty, f) = do_read(&ctx, p, &base, b).await;
        println!("final read2 {b}: {ty} {}", f["err"]);
    }
    // Backfill.
    let text = std::fs::read_to_string(&hist).unwrap();
    let mut content: HashSet<String> = HashSet::new();
    let mut meta: HashSet<String> = HashSet::new();
    let mut want: Vec<String> = Vec::new();
    let mut seen: HashSet<String> = HashSet::new();
    let mut add = |c: &Value, want: &mut Vec<String>| {
        if let Some(s) = c.as_str() {
            if seen.insert(s.to_string()) {
                want.push(s.to_string());
            }
        }
    };
    for l in text.lines() {
        let e: Value = serde_json::from_str(l).unwrap();
        if e["type"] != "ok" {
            continue;
        }
        if e["f"] == "read" || e["f"] == "snap" {
            if let Some(c) = e["commit"].as_str() {
                content.insert(c.to_string());
            }
            add(&e["commit"], &mut want);
        }
        if e["f"] == "commit" {
            meta.insert(e["cid"].as_str().unwrap_or("").to_string());
        }
        if e["f"] == "insert" || e["f"] == "merge" {
            let c = &e["commit"];
            if let Some(id) = c["id"].as_str() {
                meta.insert(id.to_string());
            }
            add(&c["id"], &mut want);
            add(&c["parent"], &mut want);
            add(&c["mparent"], &mut want);
        }
        if e["f"] == "create" {
            add(&e["from_commit"], &mut want);
        }
    }
    let want: Vec<String> = want.into_iter().take(cap).collect();
    let jobs = Arc::new(Mutex::new(want.into_iter().collect::<Vec<_>>()));
    let content = Arc::new(content);
    let meta = Arc::new(meta);
    let mut tasks = Vec::new();
    for _ in 0..6 {
        let (ctx, jobs, content, meta, base) = (ctx.clone(), jobs.clone(), content.clone(), meta.clone(), base.clone());
        tasks.push(tokio::spawn(async move {
            loop {
                let Some(c) = jobs.lock().unwrap().pop() else { break };
                if !content.contains(&c) {
                    ctx.record(p, &base, "snap", json!({"snapshot": c}), || read_branch(&ctx, &base, None, Some(&c))).await;
                }
                if !meta.contains(&c) {
                    let url = format!("{base}/graphs/g/commits/{c}");
                    ctx.record(p, &base, "commit", json!({"cid": c}), || async {
                        match send(&ctx.http, "GET", &url, None).await {
                            Reply::Ok(v) => ok(json!({"commit": commit_json(&v)})),
                            Reply::Nothing(code, e) => Done { ty: "fail", f: json!({"code": code, "err": e}) },
                            Reply::Unknown(e) => Done { ty: "fail", f: json!({"code": "unknown", "err": e}) },
                        }
                    })
                    .await;
                }
            }
        }));
    }
    for t in tasks {
        t.await.unwrap();
    }
    println!("final done in {:?}", t.elapsed());
}

/// `conflicts`: rounds of keyed upserts on two fresh branches (merge:2, merge:5). Per round r,
/// with `Reg { k: I32 @key, v: String }`: upsert k=2r "base" and k=2r+1 "base" on main; create
/// c1 and c2 from main; on c1 set 2r="x", 2r+1="same"; on c2 set 2r="y", 2r+1="same"; merge c1
/// into main (must succeed); merge c2 into main (must refuse 409 with a `divergent_update` on
/// key 2r, and publish nothing: main keeps "x"). The identical change "same" never conflicts on
/// its own: a third merge of a branch c3 that only sets 2r+1="same" must succeed. A round whose
/// steps end unknown or fail for a fault is abandoned (its branches deleted).
async fn conflicts(args: &[String]) {
    let base = sflag(args, "--url", "http://127.0.0.1:18081");
    let secs: u64 = flag(args, "--secs", 60);
    let out = Log::open(&sflag(args, "--out", "conflicts.ndjson"));
    let http = reqwest::Client::builder().timeout(Duration::from_secs(45)).build().unwrap();
    let q = "query up($k: I32, $v: String) { upsert Reg { k: $k, v: $v } }\nquery regs() { match { $r: Reg } return { $r.k, $r.v } }\n";
    let deadline = Instant::now() + Duration::from_secs(secs);
    let up = |b: &str, k: i64, v: &str| json!({"query": q, "name": "up", "branch": b, "params": {"k": k, "v": v}});
    let mut r: i64 = 0;
    while Instant::now() < deadline {
        r += 1;
        let (k0, k1) = (2 * r, 2 * r + 1);
        let mut steps: Vec<Value> = Vec::new();
        let mut verdict = "ok";
        macro_rules! step {
            ($name:expr, $m:expr, $u:expr, $b:expr) => {{
                let rep = send(&http, $m, &format!("{base}/graphs/g{}", $u), $b).await;
                let (ty, v) = match rep {
                    Reply::Ok(v) => ("ok", v),
                    Reply::Nothing(c, e) => ("fail", json!({"code": c, "err": e})),
                    Reply::Unknown(e) => ("info", json!({"err": e})),
                };
                steps.push(json!({"step": $name, "type": ty, "v": v}));
                (ty, v)
            }};
        }
        let mut abandoned = false;
        for (b, k, v) in [("main", k0, "base"), ("main", k1, "base")] {
            if step!("base", "POST", "/mutate", Some(&up(b, k, v))).0 != "ok" {
                abandoned = true;
            }
        }
        for c in ["c1", "c2", "c3"] {
            if !abandoned && step!("create", "POST", "/branches", Some(&json!({"name": c, "from": "main"}))).0 != "ok" {
                abandoned = true;
            }
        }
        if !abandoned {
            for (b, k, v) in [("c1", k0, "x"), ("c1", k1, "same"), ("c2", k0, "y"), ("c2", k1, "same"), ("c3", k1, "same")] {
                if step!("upsert", "POST", "/mutate", Some(&up(b, k, v))).0 != "ok" {
                    abandoned = true;
                }
            }
        }
        if !abandoned {
            let (t1, _) = step!("merge c1", "POST", "/branches/merge", Some(&json!({"source": "c1"})));
            if t1 != "ok" {
                abandoned = true;
            } else {
                let (t2, v2) = step!("merge c2", "POST", "/branches/merge", Some(&json!({"source": "c2"})));
                let divergent = v2["err"].as_str().unwrap_or("").contains("409");
                match t2 {
                    "ok" => verdict = "VIOLATION merge c2 succeeded",
                    "fail" if v2["code"] == "conflict" || divergent => {}
                    _ => abandoned = true,
                }
                let (t3, v3) = step!("merge c3", "POST", "/branches/merge", Some(&json!({"source": "c3"})));
                // Only a merge conflict is a refusal of the identical change; a refused connect
                // or an unavailable graph is the fault.
                if t3 == "fail" && v3["code"] == "conflict" && v3["err"].as_str().unwrap_or("").contains("merge conflicts") {
                    verdict = "VIOLATION identical change refused";
                } else if t3 != "ok" {
                    abandoned = true;
                }
                let (tr, vr) = step!("read main", "POST", "/query", Some(&json!({"query": q, "name": "regs", "branch": "main"})));
                if tr == "ok" {
                    let val = |k: i64| vr["rows"].as_array().into_iter().flatten().find(|row| row.as_object().and_then(|o| o.iter().find(|(n, _)| n.ends_with('k'))).map(|(_, x)| x.as_i64() == Some(k)).unwrap_or(false)).and_then(|row| row.as_object().unwrap().iter().find(|(n, _)| n.ends_with('v')).map(|(_, x)| x.clone()));
                    if !abandoned && verdict == "ok" && (val(k0) != Some(json!("x")) || val(k1) != Some(json!("same"))) {
                        verdict = "VIOLATION main values";
                    }
                }
            }
        }
        for c in ["c1", "c2", "c3"] {
            step!("delete", "DELETE", &format!("/branches/{c}"), None);
        }
        if abandoned && verdict == "ok" {
            verdict = "abandoned";
        }
        out.line(&json!({"round": r, "verdict": verdict, "steps": steps}));
        if abandoned {
            tokio::time::sleep(Duration::from_millis(500)).await;
        }
    }
}

fn flag<T: std::str::FromStr>(args: &[String], name: &str, default: T) -> T {
    args.iter().position(|a| a == name).and_then(|i| args.get(i + 1)).and_then(|v| v.parse().ok()).unwrap_or(default)
}
fn sflag(args: &[String], name: &str, default: &str) -> String {
    args.iter().position(|a| a == name).and_then(|i| args.get(i + 1)).cloned().unwrap_or_else(|| default.to_string())
}

mod check;

#[tokio::main]
async fn main() {
    let args: Vec<String> = std::env::args().collect();
    match args.get(1).map(String::as_str) {
        Some("clients") => clients(&args[2..]).await,
        Some("final") => final_phase(&args[2..]).await,
        Some("conflicts") => conflicts(&args[2..]).await,
        Some("check") => check::check(&args[2..]),
        _ => eprintln!("usage: omnigraph-jepsen3 clients|final|check [flags]; see NOTES.md"),
    }
}

// Shared with check.rs.
pub(crate) use from_ranges as ranges_to_set;
