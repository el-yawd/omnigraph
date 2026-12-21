//! The model-based checker over insert-only sets. Time is the line index of the history file,
//! which is real-time order (one `O_APPEND` write per event). See NOTES.md, "Checks".

use std::collections::{BTreeMap, BTreeSet, HashMap, HashSet};

use serde_json::Value;

use crate::{WS, ranges_to_set, sflag};

const INF: usize = usize::MAX;
const FINAL_P: i64 = 1_000_000;

#[derive(Clone, Debug)]
struct Op {
    id: u64,
    p: i64,
    f: String,
    ty: String,
    inv: usize,
    cmp: usize,
    srv: String,
    d: Value,
}
impl Op {
    fn s(&self, k: &str) -> &str {
        self.d[k].as_str().unwrap_or("")
    }
    fn end(&self) -> usize {
        if self.ty == "info" { INF } else { self.cmp }
    }
}

#[derive(Clone, Debug)]
struct Inc {
    start_lo: usize,
    start_hi: usize,
    end_lo: usize,
    end_hi: usize,
    from_commit: Option<String>,
    /// The merge-and-delete op that ended it, if any.
    ended_by_merge: Option<usize>,
}

struct Report {
    lines: Vec<String>,
    failed: usize,
}
impl Report {
    fn check(&mut self, name: &str, v: &[String]) {
        if v.is_empty() {
            self.lines.push(format!("check {name}: ok"));
        } else {
            self.failed += 1;
            self.lines.push(format!("check {name}: {} violations", v.len()));
            for x in v.iter().take(6) {
                self.lines.push(format!("    {x}"));
            }
        }
    }
    fn note(&mut self, s: String) {
        self.lines.push(s);
    }
}

fn set_of(op: &Op) -> BTreeSet<i64> {
    ranges_to_set(&op.d["set"])
}
fn keys_of(op: &Op) -> Vec<i64> {
    op.d["keys"].as_array().into_iter().flatten().filter_map(Value::as_i64).collect()
}

fn load(path: &str) -> Vec<Op> {
    let text = std::fs::read_to_string(path).unwrap();
    let mut open: HashMap<u64, Op> = HashMap::new();
    let mut ops: Vec<Op> = Vec::new();
    for (i, l) in text.lines().enumerate() {
        if l.trim().is_empty() {
            continue;
        }
        let e: Value = serde_json::from_str(l).unwrap();
        let id = e["id"].as_u64().unwrap();
        let ty = e["type"].as_str().unwrap().to_string();
        if ty == "invoke" {
            open.insert(id, Op { id, p: e["p"].as_i64().unwrap_or(-1), f: e["f"].as_str().unwrap().into(), ty: "open".into(), inv: i, cmp: INF, srv: e["srv"].as_str().unwrap_or("").into(), d: e });
        } else if let Some(mut op) = open.remove(&id) {
            op.ty = ty;
            op.cmp = i;
            op.d = e;
            ops.push(op);
        }
    }
    // An unterminated operation (the client died) is unknown.
    for (_, mut op) in open {
        op.ty = "info".into();
        ops.push(op);
    }
    ops.sort_by_key(|o| o.inv);
    ops
}

/// Incarnations per work-branch name, from its sequential lifecycle operations and listings.
fn incarnations(ops: &[Op], name: &str, anomalies: &mut Vec<String>) -> Vec<Inc> {
    let owner = WS.iter().position(|w| *w == name).unwrap() as i64;
    let mut incs: Vec<Inc> = Vec::new();
    let mut alive: Option<usize> = None;
    let mut pending_create: Option<usize> = None;
    let mut pending_delete: Option<usize> = None;
    let mut last_lifecycle = 0usize;
    for (oi, op) in ops.iter().enumerate() {
        let lifecycle_by_owner = op.p == owner || op.p == FINAL_P;
        match op.f.as_str() {
            "create" if op.s("branch") == name => {
                last_lifecycle = op.inv;
                match op.ty.as_str() {
                    "ok" => {
                        if let Some(a) = alive {
                            anomalies.push(format!("create ok of {name} at {} while incarnation {a} is live", op.inv));
                            incs[a].end_lo = incs[a].end_lo.min(op.inv);
                            incs[a].end_hi = incs[a].end_hi.min(op.cmp);
                        }
                        incs.push(Inc { start_lo: op.inv, start_hi: op.cmp, end_lo: INF, end_hi: INF, from_commit: op.d["from_commit"].as_str().map(str::to_string), ended_by_merge: None });
                        alive = Some(incs.len() - 1);
                        pending_create = None;
                    }
                    "info" => pending_create = Some(op.inv),
                    _ => {}
                }
            }
            "delete" if op.s("branch") == name => {
                last_lifecycle = op.inv;
                match op.ty.as_str() {
                    "ok" => {
                        if let Some(a) = alive.take() {
                            incs[a].end_lo = op.inv.min(pending_delete.unwrap_or(INF));
                            incs[a].end_hi = op.cmp;
                        }
                        pending_delete = None;
                    }
                    "info" => pending_delete = Some(pending_delete.unwrap_or(op.inv)),
                    _ => {}
                }
            }
            "merge" if op.d["delete"] == true && op.s("src") == name => {
                last_lifecycle = op.inv;
                match op.ty.as_str() {
                    "ok" if op.d["deleted"] == true => {
                        if let Some(a) = alive.take() {
                            incs[a].end_lo = op.inv.min(pending_delete.unwrap_or(INF));
                            incs[a].end_hi = op.cmp;
                            incs[a].ended_by_merge = Some(oi);
                        }
                        pending_delete = None;
                    }
                    "ok" if op.d["delete_code"] != "precondition_failed" && op.d["delete_effects"] != "none" => pending_delete = Some(pending_delete.unwrap_or(op.inv)),
                    "info" => pending_delete = Some(pending_delete.unwrap_or(op.inv)),
                    _ => {}
                }
            }
            "list" if op.ty == "ok" && lifecycle_by_owner => {
                let st = op.d["state"][name]["s"].as_str();
                let present = matches!(st, Some("ready") | Some("not_ready") | Some("unlisted"));
                match (present, alive) {
                    (true, None) => {
                        let lo = pending_create.unwrap_or(last_lifecycle);
                        if pending_create.is_none() {
                            anomalies.push(format!("listing at {} shows {name} present with no create in doubt", op.inv));
                        }
                        incs.push(Inc { start_lo: lo, start_hi: op.cmp, end_lo: INF, end_hi: INF, from_commit: op.d["state"][name]["from_commit"].as_str().map(str::to_string), ended_by_merge: None });
                        alive = Some(incs.len() - 1);
                    }
                    (false, Some(a)) => {
                        if pending_delete.is_none() {
                            anomalies.push(format!("listing at {} shows {name} absent ({st:?}) with no delete in doubt", op.inv));
                        }
                        incs[a].end_lo = pending_delete.unwrap_or(last_lifecycle).min(op.inv);
                        incs[a].end_hi = op.cmp;
                        alive = None;
                    }
                    _ => {}
                }
                pending_create = None;
                pending_delete = None;
            }
            _ => {}
        }
    }
    // A delete still in doubt at the end leaves the end open.
    if let (Some(a), Some(pd)) = (alive, pending_delete) {
        incs[a].end_lo = pd;
    }
    if let (None, Some(pc)) = (alive, pending_create) {
        incs.push(Inc { start_lo: pc, start_hi: INF, end_lo: INF, end_hi: INF, from_commit: None, ended_by_merge: None });
    }
    incs
}

struct Model {
    /// Global incarnation index: 0 is `main`; then per name.
    incs: Vec<(String, Inc)>,
    by_name: HashMap<String, Vec<usize>>,
}
impl Model {
    fn possible(&self, b: &str, a: usize, z: usize) -> Vec<usize> {
        self.by_name.get(b).map(|v| v.iter().copied().filter(|&g| self.incs[g].1.start_lo <= z && self.incs[g].1.end_hi >= a).collect()).unwrap_or_default()
    }
    fn definite(&self, b: &str, a: usize, z: usize) -> Option<usize> {
        let p = self.possible(b, a, z);
        if p.len() == 1 {
            let i = &self.incs[p[0]].1;
            if i.start_hi <= a && z <= i.end_lo {
                return Some(p[0]);
            }
        }
        None
    }
}

fn plant(ops: &mut [Op], what: &str, rep: &mut Report) {
    let final_main = ops.iter().rposition(|o| o.p == FINAL_P && o.f == "read" && o.ty == "ok" && o.s("branch") == "main");
    match what {
        "drop" => {
            // Drop an acknowledged main insert from the last read of main.
            let i = final_main.expect("final main read");
            let k = ops.iter().find(|o| o.f == "insert" && o.ty == "ok" && o.s("branch") == "main").map(|o| keys_of(o)[0]).unwrap();
            let mut s = set_of(&ops[i]);
            s.remove(&k);
            ops[i].d["set"] = crate::to_ranges(&s);
            rep.note(format!("PLANT drop: key {k} from op {}", ops[i].id));
        }
        "phantom" => {
            // Add to a read of a later incarnation a key an earlier incarnation's insert wrote
            // and that never reached main.
            let fm = set_of(&ops[final_main.unwrap()]);
            for w in WS {
                let olds: Vec<i64> = ops.iter().filter(|o| o.f == "insert" && o.ty == "ok" && o.s("branch") == w).flat_map(keys_of).filter(|k| !fm.contains(k)).collect();
                let Some(&k) = olds.first() else { continue };
                let kins = ops.iter().position(|o| o.f == "insert" && o.ty == "ok" && keys_of(o).contains(&k)).unwrap();
                let after = ops[kins].cmp;
                // The first read of w after a later create.
                let cr = ops.iter().position(|o| o.f == "create" && o.ty == "ok" && o.s("branch") == w && o.inv > after);
                let Some(cr) = cr else { continue };
                let crc = ops[cr].cmp;
                if let Some(r) = ops.iter().position(|o| o.f == "read" && o.ty == "ok" && o.s("branch") == w && o.inv > crc) {
                    let mut s = set_of(&ops[r]);
                    s.insert(k);
                    ops[r].d["set"] = crate::to_ranges(&s);
                    rep.note(format!("PLANT phantom: key {k} into read op {} of {w}", ops[r].id));
                    return;
                }
            }
            rep.note("PLANT phantom: no site".into());
        }
        "halfbatch" => {
            let batches: Vec<Vec<i64>> = ops.iter().filter(|o| o.f == "insert" && o.ty == "ok" && keys_of(o).len() >= 2).map(keys_of).collect();
            for r in (0..ops.len()).rev() {
                if ops[r].f != "read" || ops[r].ty != "ok" {
                    continue;
                }
                let s = set_of(&ops[r]);
                if let Some(b) = batches.iter().find(|b| b.iter().all(|k| s.contains(k))) {
                    let mut s = s.clone();
                    s.remove(&b[1]);
                    ops[r].d["set"] = crate::to_ranges(&s);
                    rep.note(format!("PLANT halfbatch: key {} of batch {:?} from read op {}", b[1], b, ops[r].id));
                    return;
                }
            }
        }
        "halfmerge" => {
            // From every read of a merge commit, drop one key the merge brought.
            let content: HashMap<String, BTreeSet<i64>> = ops.iter().filter(|o| (o.f == "read" || o.f == "snap") && o.ty == "ok").map(|o| (o.s("commit").to_string(), set_of(o))).collect();
            for m in ops.iter().filter(|o| o.f == "merge" && o.ty == "ok" && o.d["outcome"] == "merged") {
                let c = &m.d["commit"];
                let (Some(id), Some(p)) = (c["id"].as_str(), c["parent"].as_str()) else { continue };
                let (Some(cs), Some(ps)) = (content.get(id), content.get(p)) else { continue };
                let delta: Vec<i64> = cs.difference(ps).copied().collect();
                if delta.len() < 2 {
                    continue;
                }
                let k = delta[0];
                let id = id.to_string();
                let mut n = 0;
                for o in ops.iter_mut().filter(|o| (o.f == "read" || o.f == "snap") && o.ty == "ok" && o.s("commit") == id) {
                    let mut s = set_of(o);
                    s.remove(&k);
                    o.d["set"] = crate::to_ranges(&s);
                    n += 1;
                }
                rep.note(format!("PLANT halfmerge: key {k} from {n} reads of merge commit {id}"));
                return;
            }
            rep.note("PLANT halfmerge: no site".into());
        }
        "deleted" => {
            // A merge-and-delete whose source moved, recorded as having deleted it.
            if let Some(m) = ops.iter_mut().find(|o| o.f == "merge" && o.ty == "ok" && o.d["delete"] == true && o.d["deleted"] == false && o.d["delete_code"] == "precondition_failed") {
                m.d["deleted"] = Value::Bool(true);
                rep.note(format!("PLANT deleted: merge op {} recorded as deleting {}", m.id, m.s("src")));
            } else {
                rep.note("PLANT deleted: no site".into());
            }
        }
        "" => {}
        x => panic!("unknown plant {x}"),
    }
}

pub fn check(args: &[String]) {
    let hist = sflag(args, "--hist", "events.ndjson");
    let out = sflag(args, "--out", "");
    let what = sflag(args, "--plant", "");
    let mut rep = Report { lines: Vec::new(), failed: 0 };
    let mut ops = load(&hist);
    plant(&mut ops, &what, &mut rep);

    // Tally.
    let mut tally: BTreeMap<(String, String), usize> = BTreeMap::new();
    for o in &ops {
        let k = if o.f == "merge" && o.d["delete"] == true { "merge+delete".to_string() } else { o.f.clone() };
        *tally.entry((k, o.ty.clone())).or_default() += 1;
    }
    let mut kinds: BTreeMap<String, BTreeMap<String, usize>> = BTreeMap::new();
    for ((k, t), n) in &tally {
        kinds.entry(k.clone()).or_default().insert(t.clone(), *n);
    }
    rep.note(format!("ops {}: {}", ops.len(), kinds.iter().map(|(k, m)| format!("{k} {m:?}")).collect::<Vec<_>>().join("; ")));
    let mut outcomes: BTreeMap<String, usize> = BTreeMap::new();
    for o in ops.iter().filter(|o| o.f == "merge" && o.ty == "ok") {
        *outcomes.entry(format!("{}{}", o.s("outcome"), if o.d["delete"] == true { format!("/deleted={}", o.d["deleted"]) } else { String::new() })).or_default() += 1;
    }
    rep.note(format!("merge outcomes: {outcomes:?}"));

    // Incarnations.
    let mut anomalies = Vec::new();
    let mut model = Model { incs: vec![("main".into(), Inc { start_lo: 0, start_hi: 0, end_lo: INF, end_hi: INF, from_commit: None, ended_by_merge: None })], by_name: HashMap::new() };
    model.by_name.insert("main".into(), vec![0]);
    for w in WS {
        for inc in incarnations(&ops, w, &mut anomalies) {
            model.incs.push((w.to_string(), inc));
            model.by_name.entry(w.to_string()).or_default().push(model.incs.len() - 1);
        }
    }
    rep.note(format!("incarnations: {}", WS.iter().map(|w| format!("{w} {}", model.by_name.get(*w).map_or(0, Vec::len))).collect::<Vec<_>>().join(", ")));
    rep.check("lifecycle-listing", &anomalies);

    let reads: Vec<usize> = (0..ops.len()).filter(|&i| ops[i].f == "read" && ops[i].ty == "ok").collect();
    let sets: HashMap<usize, BTreeSet<i64>> = ops.iter().enumerate().filter(|(_, o)| (o.f == "read" || o.f == "snap") && o.ty == "ok").map(|(i, o)| (i, set_of(o))).collect();

    // C1: one commit, one set (E1, read:11).
    let mut content: HashMap<String, BTreeSet<i64>> = HashMap::new();
    let mut v = Vec::new();
    for (&i, s) in &sets {
        let c = ops[i].s("commit").to_string();
        if c.is_empty() {
            v.push(format!("read op {} names no commit", ops[i].id));
            continue;
        }
        if let Some(prev) = content.get(&c) {
            if prev != s {
                v.push(format!("commit {c}: read op {} sees {} keys, another read {} (sym diff {:?})", ops[i].id, s.len(), prev.len(), prev.symmetric_difference(s).take(5).collect::<Vec<_>>()));
            }
        } else {
            content.insert(c, s.clone());
        }
    }
    rep.check("same-commit-same-set", &v);

    // C3: every key seen was sent by an insert that did not fail.
    let mut sent: HashMap<i64, usize> = HashMap::new();
    for (i, o) in ops.iter().enumerate() {
        if o.f == "insert" {
            for k in keys_of(o) {
                sent.insert(k, i);
            }
        }
    }
    let mut v = Vec::new();
    for (&i, s) in &sets {
        for k in s {
            match sent.get(k) {
                None => v.push(format!("op {} sees key {k} that no insert sent", ops[i].id)),
                Some(&w) if ops[w].ty == "fail" => v.push(format!("op {} ({}) sees key {k} of insert op {} that failed: {}", ops[i].id, ops[i].s("branch"), ops[w].id, ops[w].s("err"))),
                _ => {}
            }
        }
    }
    rep.check("no-failed-or-unsent-keys", &v);

    // C2: batch atomicity (E2).
    let mut v = Vec::new();
    for (&i, s) in &sets {
        let mut hits: HashMap<usize, usize> = HashMap::new();
        for k in s {
            if let Some(&w) = sent.get(k) {
                *hits.entry(w).or_default() += 1;
            }
        }
        for (w, n) in hits {
            let len = keys_of(&ops[w]).len();
            if n != len {
                v.push(format!("op {} sees {n} of the {len} keys of insert op {} {:?}", ops[i].id, ops[w].id, keys_of(&ops[w])));
            }
        }
    }
    rep.check("batch-atomicity", &v);

    // Commit metadata: receipts and lookups.
    let mut meta: HashMap<String, (Option<String>, Option<String>, Option<String>, Option<usize>)> = HashMap::new();
    for (i, o) in ops.iter().enumerate() {
        let c = &o.d["commit"];
        if o.ty != "ok" {
            continue;
        }
        let rec = |c: &Value| (c["parent"].as_str().map(str::to_string), c["mparent"].as_str().map(str::to_string), c["branch"].as_str().map(str::to_string));
        if (o.f == "insert" || o.f == "merge") && c["id"].is_string() {
            let (p, m, b) = rec(c);
            meta.insert(c["id"].as_str().unwrap().to_string(), (p, m, b, Some(i)));
        }
        if o.f == "commit" && c["id"].is_string() {
            let (p, m, b) = rec(c);
            meta.entry(c["id"].as_str().unwrap().to_string()).or_insert((p, m, b, None));
        }
    }

    // C6: the commit graph. Each commit's set is its parent's plus one whole batch sent to its
    // branch, plus a merged parent's whole set, or nothing (optimize, an empty merge).
    let batch_of: HashMap<BTreeSet<i64>, usize> = ops.iter().enumerate().filter(|(_, o)| o.f == "insert" && o.ty != "fail").map(|(i, o)| (keys_of(o).into_iter().collect(), i)).collect();
    let mut v = Vec::new();
    let mut dag_checked = 0;
    for (c, (p, q, b, rec)) in &meta {
        if let Some(i) = rec {
            if ops[*i].f == "insert" {
                if let Some(cs) = content.get(c) {
                    if !keys_of(&ops[*i]).iter().all(|k| cs.contains(k)) {
                        v.push(format!("insert op {} acknowledged commit {c}, whose set lacks its keys", ops[*i].id));
                    }
                }
            }
        }
        let (Some(cs), Some(p)) = (content.get(c), p.as_ref()) else { continue };
        let Some(ps) = content.get(p) else { continue };
        dag_checked += 1;
        if !ps.is_subset(cs) {
            v.push(format!("commit {c} lost keys of its parent {p}: {:?}", ps.difference(cs).take(5).collect::<Vec<_>>()));
            continue;
        }
        let delta: BTreeSet<i64> = cs.difference(ps).copied().collect();
        if let Some(q) = q {
            if let Some(qs) = content.get(q) {
                let want: BTreeSet<i64> = qs.difference(ps).copied().collect();
                if delta != want {
                    v.push(format!("merge commit {c}: brought {} keys, its merged parent {q} adds {} (missing {:?}, extra {:?})", delta.len(), want.len(), want.difference(&delta).take(5).collect::<Vec<_>>(), delta.difference(&want).take(5).collect::<Vec<_>>()));
                }
            }
            continue;
        }
        if delta.is_empty() {
            continue;
        }
        let branch = b.clone().unwrap_or_else(|| "main".into());
        match batch_of.get(&delta) {
            Some(&w) if ops[w].s("branch") == branch => {
                if let Some(i) = rec {
                    if ops[*i].f == "insert" && *i != w {
                        v.push(format!("insert op {} acknowledged commit {c}, which holds insert op {}", ops[*i].id, ops[w].id));
                    }
                }
            }
            Some(&w) => v.push(format!("commit {c} on {branch} holds batch of insert op {} sent to {}", ops[w].id, ops[w].s("branch"))),
            None => v.push(format!("commit {c} on {branch} adds {} keys that are no single batch: {:?}", delta.len(), delta.iter().take(8).collect::<Vec<_>>())),
        }
    }
    rep.note(format!("commit graph: {} commits with metadata, {} with set, {dag_checked} edges checked", meta.len(), content.len()));
    rep.check("commit-graph", &v);

    // C7: merge receipts.
    let mut v = Vec::new();
    for o in ops.iter().filter(|o| o.f == "merge" && o.ty == "ok") {
        let c = &o.d["commit"];
        match o.s("outcome") {
            "already_up_to_date" if !c.is_null() => v.push(format!("merge op {} already_up_to_date names commit {c}", o.id)),
            "fast_forward" | "merged" if !c["id"].is_string() || !c["mparent"].is_string() => v.push(format!("merge op {} {} without commit and merged parent: {c}", o.id, o.s("outcome"))),
            "already_up_to_date" | "fast_forward" | "merged" => {}
            x => v.push(format!("merge op {} unknown outcome {x}", o.id)),
        }
        if o.d["delete"] == true && o.d["deleted"] != true && o.d["deleted"] != false {
            v.push(format!("merge+delete op {} reports no branch_deleted", o.id));
        }
    }
    rep.check("merge-receipts", &v);

    // C4: no phantoms. The earliest time each key can be on each incarnation, by insert, fork
    // and merge; a read may only see a key that could be there before it completed.
    let n_inc = model.incs.len();
    let keys: Vec<i64> = {
        let mut k: Vec<i64> = sent.keys().copied().collect();
        k.sort();
        k
    };
    let kidx: HashMap<i64, usize> = keys.iter().enumerate().map(|(i, k)| (*k, i)).collect();
    let mut avail = vec![INF; keys.len() * n_inc];
    for o in ops.iter().filter(|o| o.f == "insert" && o.ty != "fail") {
        for g in model.possible(o.s("branch"), o.inv, o.end()) {
            for k in keys_of(o) {
                let a = &mut avail[kidx[&k] * n_inc + g];
                *a = (*a).min(o.inv.max(model.incs[g].1.start_lo));
            }
        }
    }
    let merges: Vec<&Op> = ops.iter().filter(|o| o.f == "merge" && o.ty != "fail").collect();
    for pass in 0.. {
        let mut changed = false;
        // Forks from main.
        for g in 1..n_inc {
            let inc = &model.incs[g].1;
            for e in 0..keys.len() {
                let m = avail[e * n_inc];
                if m < inc.start_hi {
                    let c = m.max(inc.start_lo);
                    if c < avail[e * n_inc + g] {
                        avail[e * n_inc + g] = c;
                        changed = true;
                    }
                }
            }
        }
        for m in &merges {
            let (a, z) = (m.inv, m.end());
            let gx = model.possible(m.s("src"), a, z);
            let gz = model.possible(m.s("dst"), a, z);
            for &x in &gx {
                for &t in &gz {
                    for e in 0..keys.len() {
                        let s = avail[e * n_inc + x];
                        if s < z {
                            let c = s.max(a).max(model.incs[t].1.start_lo);
                            if c < avail[e * n_inc + t] {
                                avail[e * n_inc + t] = c;
                                changed = true;
                            }
                        }
                    }
                }
            }
        }
        if !changed || pass > 60 {
            break;
        }
    }
    let mut v = Vec::new();
    for &i in &reads {
        let o = &ops[i];
        let gs = model.possible(o.s("branch"), o.inv, o.cmp);
        for k in &sets[&i] {
            let Some(&e) = kidx.get(k) else { continue };
            if !gs.iter().any(|&g| avail[e * n_inc + g] < o.cmp) {
                let w = &ops[sent[k]];
                v.push(format!("read op {} of {} (srv {}, incarnations {gs:?}) sees key {k} of insert op {} to {} [{}..{}]", o.id, o.s("branch"), o.srv, w.id, w.s("branch"), w.inv, w.cmp));
            }
        }
    }
    rep.check("no-phantoms-or-incarnation-leaks", &v);

    // C5: recency (read:2, E4). Arrivals: an acknowledged insert, a merge's source state, a
    // fork's start state, on one definite incarnation; a read starting later must see them.
    let mut arr: Vec<HashMap<i64, usize>> = vec![HashMap::new(); n_inc];
    let mut order: Vec<usize> = (0..ops.len()).filter(|&i| ops[i].ty == "ok").collect();
    order.sort_by_key(|&i| ops[i].cmp);
    // Forks at their completion.
    let mut forks: Vec<(usize, usize)> = (1..n_inc).filter(|&g| model.incs[g].1.start_hi != INF).map(|g| (model.incs[g].1.start_hi, g)).collect();
    forks.sort();
    let mut fi = 0;
    let mut v = Vec::new();
    let mut lost_by_merge_delete = Vec::new();
    let at = |arr: &HashMap<i64, usize>, t: usize| -> BTreeSet<i64> { arr.iter().filter(|(_, a)| **a < t).map(|(k, _)| *k).collect() };
    for &i in &order {
        let o = &ops[i];
        while fi < forks.len() && forks[fi].0 <= o.cmp {
            let g = forks[fi].1;
            let inc = model.incs[g].1.clone();
            let base: BTreeSet<i64> = inc.from_commit.as_ref().and_then(|c| content.get(c).cloned()).unwrap_or_else(|| at(&arr[0], inc.start_lo));
            for k in base {
                arr[g].entry(k).or_insert(inc.start_hi);
            }
            fi += 1;
        }
        match o.f.as_str() {
            "insert" => {
                if let Some(g) = model.definite(o.s("branch"), o.inv, o.cmp) {
                    for k in keys_of(o) {
                        arr[g].entry(k).or_insert(o.cmp);
                    }
                }
            }
            "merge" => {
                let (Some(x), Some(t)) = (model.definite(o.s("src"), o.inv, o.cmp), model.definite(o.s("dst"), o.inv, o.cmp)) else { continue };
                let q = o.d["commit"]["mparent"].as_str().and_then(|q| content.get(q).cloned());
                let src = q.unwrap_or_else(|| at(&arr[x], o.inv));
                for k in src {
                    arr[t].entry(k).or_insert(o.cmp);
                }
            }
            "read" => {
                let Some(g) = model.definite(o.s("branch"), o.inv, o.cmp) else { continue };
                let s = &sets[&i];
                let missing: Vec<i64> = arr[g].iter().filter(|(k, a)| **a < o.inv && !s.contains(k)).map(|(k, _)| *k).collect();
                if !missing.is_empty() {
                    v.push(format!("read op {} of {} (srv {}, inc {g}) [{}..{}] misses {} acknowledged keys, e.g. {:?}", o.id, o.s("branch"), o.srv, o.inv, o.cmp, missing.len(), missing.iter().take(5).collect::<Vec<_>>()));
                }
            }
            _ => {}
        }
    }
    rep.check("recency-and-durability", &v);

    // C8: a merge that deleted its source left no acknowledged write to that incarnation behind
    // (Kinds: the delete applies only while the source head is the commit the merge read).
    let final_main = ops.iter().rposition(|o| o.p == FINAL_P && o.f == "read" && o.ty == "ok" && o.s("branch") == "main").map(|i| set_of(&ops[i]));
    let mut md_checked = 0;
    for (g, (name, inc)) in model.incs.iter().enumerate() {
        let Some(mi) = inc.ended_by_merge else { continue };
        let m = &ops[mi];
        md_checked += 1;
        let q = m.d["commit"]["mparent"].as_str().and_then(|q| content.get(q));
        for w in ops.iter().filter(|o| o.f == "insert" && o.ty == "ok" && o.s("branch") == name) {
            if model.possible(name, w.inv, w.cmp) != vec![g] {
                continue;
            }
            let ks = keys_of(w);
            let held = match (q, &final_main) {
                (Some(qs), _) => ks.iter().all(|k| qs.contains(k)),
                (None, Some(fm)) => ks.iter().all(|k| fm.contains(k)),
                (None, None) => true,
            };
            if !held {
                lost_by_merge_delete.push(format!("merge+delete op {} [{}..{}] deleted {name} (inc {g}, outcome {}) without insert op {} [{}..{}] keys {:?}{}", m.id, m.inv, m.cmp, m.s("outcome"), w.id, w.inv, w.cmp, ks, if q.is_some() { " (merged parent known)" } else { " (by final main)" }));
            }
        }
    }
    rep.note(format!("merge+delete incarnation ends checked: {md_checked}"));
    rep.check("merge-delete-source-moved", &lost_by_merge_delete);

    // C10: liveness after the faults.
    let mut v = Vec::new();
    let fin: Vec<&Op> = ops.iter().filter(|o| o.p == FINAL_P && o.f != "snap" && o.f != "commit").collect();
    if fin.is_empty() {
        v.push("no final phase".into());
    }
    for o in &fin {
        if o.ty != "ok" && !(o.f == "create" && o.d["code"] == "branch_exists") {
            v.push(format!("final {} {} {}: {} {}", o.f, o.s("branch"), o.s("src"), o.ty, o.s("err")));
        }
    }
    let last_reads: HashMap<String, BTreeSet<i64>> = fin.iter().filter(|o| o.f == "read" && o.ty == "ok").map(|o| (o.s("branch").to_string(), set_of(o))).collect();
    if let Some(m) = last_reads.get("main") {
        for w in WS {
            if let Some(s) = last_reads.get(w) {
                let miss: Vec<_> = s.difference(m).take(5).collect();
                if !miss.is_empty() {
                    v.push(format!("final main lacks keys of final {w}: {miss:?}"));
                }
            }
        }
        rep.note(format!("final main holds {} keys", m.len()));
    }
    rep.check("final-liveness-and-union", &v);

    // C11: D1 says deleting a branch makes unreadable only the commits no live branch reaches
    // through parents or merged parents. A snapshot read refused for a commit that final `main`
    // reaches is a finding unless a cleanup ran (the keep rule may reclaim it, read.refuses).
    let mut v = Vec::new();
    let cleanups = ops.iter().filter(|o| o.f == "cleanup").count();
    if let Some(head) = ops.iter().rposition(|o| o.p == FINAL_P && o.f == "read" && o.ty == "ok" && o.s("branch") == "main").map(|i| ops[i].s("commit").to_string()) {
        let mut reach: HashSet<String> = HashSet::new();
        let mut stack = vec![head];
        while let Some(c) = stack.pop() {
            if !reach.insert(c.clone()) {
                continue;
            }
            if let Some((p, q, _, _)) = meta.get(&c) {
                stack.extend(p.iter().cloned());
                stack.extend(q.iter().cloned());
            }
        }
        for o in ops.iter().filter(|o| o.f == "snap" && o.ty == "fail" && reach.contains(o.s("snapshot"))) {
            v.push(format!("snapshot read of {} (reachable from final main) refused: {}", o.s("snapshot"), o.s("err").chars().take(200).collect::<String>()));
        }
        rep.note(format!("commits reachable from final main through known edges: {}; cleanups in run: {cleanups}", reach.len()));
    }
    if cleanups > 0 {
        rep.note(format!("reachable-snapshot refusals (cleanup ran, triage only): {}", v.len()));
        for x in v.iter().take(4) {
            rep.note(format!("    {x}"));
        }
    } else {
        rep.check("reachable-commit-readable", &v);
    }

    // Read failures by code, for triage (G5, D1 and the faults explain most).
    let mut rf: BTreeMap<String, usize> = BTreeMap::new();
    for o in ops.iter().filter(|o| (o.f == "read" || o.f == "snap") && o.ty == "fail") {
        let code = o.s("code");
        let key = if code == "unknown" { o.s("err").split(':').next().unwrap_or("").to_string() } else { code.to_string() };
        *rf.entry(format!("{}:{key}", o.f)).or_default() += 1;
    }
    rep.note(format!("read failures by code: {rf:?}"));
    let mut wf: BTreeMap<String, usize> = BTreeMap::new();
    for o in ops.iter().filter(|o| o.ty == "fail" || o.ty == "info") {
        if o.f == "read" || o.f == "snap" {
            continue;
        }
        let code = o.s("code");
        let key = if o.ty == "info" { format!("info {}", o.s("err").chars().take(40).collect::<String>()) } else { code.to_string() };
        *wf.entry(format!("{}:{key}", o.f)).or_default() += 1;
    }
    rep.note(format!("other failures: {wf:?}"));
    let internals: Vec<String> = ops.iter().filter(|o| o.s("code") == "internal").take(8).map(|o| format!("{} {} {}: {}", o.id, o.f, o.s("branch"), o.s("err").chars().take(200).collect::<String>())).collect();
    for s in internals {
        rep.note(format!("internal: {s}"));
    }
    rep.note(format!("RESULT {}", if rep.failed == 0 { "valid" } else { "INVALID" }));
    let text = rep.lines.join("\n");
    println!("{text}");
    if !out.is_empty() {
        std::fs::write(&out, text + "\n").unwrap();
    }
    let _ = HashSet::<u8>::new();
}
