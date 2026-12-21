//! Resource probe (E5, invariant 11): growing query shapes on a dense graph, each with a
//! deadline. A crash, a hang past the deadline without a refusal, or superlinear blowup is
//! a candidate. Run with `--nocapture`; each line prints before its query runs, so an abort
//! names the shape that caused it. Queries run on a 2 MiB-stack thread (tokio's default).

mod common;

use std::sync::Arc;
use std::time::{Duration, Instant};

use common::*;
use omnigraph::Session;
use omnigraph::db::{Omnigraph, ReadTarget};
use omnigraph::loader::LoadMode;
use omnigraph::settings::SessionSettings;
use omnigraph_compiler::ir::ParamMap;

fn graph() -> (String, Session) {
    let d = Graph { persons: 15, companies: 15, density: Density::Dense, null_knob: 7, seed: 7 }.data();
    let dir = format!("/home/yawd/.cache/qlayout/g/res-{}", std::process::id());
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).unwrap();
    let s = rt().block_on(async {
        let s = Session::from_defaults(Arc::new(Omnigraph::init(&dir, SCHEMA).await.unwrap()), SessionSettings::default());
        s.load_with_receipt("main", &d.jsonl(), LoadMode::Append).await.unwrap();
        s
    });
    (dir, s)
}

/// Runs `src` on a 2 MiB thread with a deadline. Returns (outcome, seconds).
fn run(s: &Session, src: String, deadline: Duration) -> (String, f64) {
    let (tx, rx) = std::sync::mpsc::channel();
    let s = s.clone();
    let t0 = Instant::now();
    std::thread::Builder::new()
        .stack_size(2 << 20)
        .spawn(move || {
            let r = rt().block_on(s.query(ReadTarget::branch("main"), &src, "q", &ParamMap::new()));
            let out = match r {
                Ok(r) => format!("ok rows={}", r.to_rust_json().map(|v| v.as_array().map_or(0, |a| a.len())).unwrap_or(0)),
                Err(e) => format!("refused: {}", e.to_string().chars().take(160).collect::<String>()),
            };
            let _ = tx.send(out);
        })
        .unwrap();
    match rx.recv_timeout(deadline) {
        Ok(o) => (o, t0.elapsed().as_secs_f64()),
        Err(_) => ("HANG (deadline passed, no answer)".into(), t0.elapsed().as_secs_f64()),
    }
}

fn probe(s: &Session, name: &str, sizes: &[usize], make: impl Fn(usize) -> String) {
    let mut last = 0.0f64;
    for &n in sizes {
        eprintln!("RES {name} n={n} ...");
        let (o, secs) = run(s, make(n), Duration::from_secs(90));
        let growth = if last > 0.05 { format!(" x{:.1}", secs / last) } else { String::new() };
        eprintln!("RES {name} n={n} {secs:.3}s{growth} {o}");
        last = secs;
        if o.starts_with("HANG") {
            break;
        }
    }
}

#[test]
fn resource_probe() {
    let (dir, s) = graph();
    let q = |m: String| format!("query q() {{\n  match {{\n    $p: Person\n    {m}\n  }}\n  return {{ $p.name }}\n}}\n");
    probe(&s, "nested_not", &[16, 64, 256, 1024, 4096], |n| q(format!("{}$p.age > 1{}", "not (".repeat(n), ")".repeat(n))));
    probe(&s, "nested_parens_and", &[16, 64, 256, 1024], |n| q(format!("{}$p.age > 1{}", "($p.age >= 0) and (".repeat(n), ")".repeat(n))));
    probe(&s, "flat_or_chain", &[16, 128, 1024, 8192], |n| q(vec!["$p.age = 1"; n].join(" or ")));
    probe(&s, "wide_in", &[100, 10_000, 100_000, 1_000_000], |n| q(format!("$p.name in [{}]", (0..n).map(|i| format!("\"k{i}\"")).collect::<Vec<_>>().join(", "))));
    probe(&s, "hop_chain", &[2, 4, 6, 8, 12, 16], |n| {
        let mut m = String::new();
        let mut prev = "p".to_string();
        for i in 0..n {
            m += &format!("${prev} knows $a{i}\n    ");
            prev = format!("a{i}");
        }
        format!("query q() {{\n  match {{\n    $p: Person\n    {m}\n  }}\n  return {{ count($p) as n }}\n}}\n")
    });
    probe(&s, "hop_range", &[2, 4, 8, 16, 32, 64], |n| {
        format!("query q() {{\n  match {{\n    $p: Person\n    $p <knows>{{1,{n}}} $f\n  }}\n  return {{ count($p) as n }}\n}}\n")
    });
    probe(&s, "nested_exists", &[2, 4, 8, 16, 32], |n| {
        let mut m = String::from("$p.age >= 0");
        for i in (0..n).rev() {
            let v = if i == 0 { "p".to_string() } else { format!("x{}", i - 1) };
            m = format!("exists {{ ${v} knows $x{i}  {} }}", m.replace("$p.age", &format!("$x{i}.age")));
        }
        q(m)
    });
    let _ = std::fs::remove_dir_all(&dir);
}
