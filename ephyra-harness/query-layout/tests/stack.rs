//! Stack probe for accepted deep expressions. `depth.rs` (Q006) refuses a source deeper than
//! 256 levels (each `and`/`or` of a chain one level) "before the grammar recurses", so that an
//! accepted source cannot exhaust a thread's stack. This finds, per stage and thread stack size,
//! the longest accepted `or` chain that completes without aborting. Each attempt runs in a child
//! process (an overflow aborts the process). `cargo test --test stack -- --nocapture`.

mod common;

use std::process::Command;
use std::sync::Arc;

use common::*;
use omnigraph::Session;
use omnigraph::db::{Omnigraph, ReadTarget};
use omnigraph::settings::SessionSettings;
use omnigraph_compiler::ir::ParamMap;
use omnigraph_compiler::query::ast::FileBody;

fn chain(n: usize) -> String {
    vec!["$p.age = 1"; n.max(1)].join(" or ")
}

/// The predicate of shape `STACK_SHAPE` at size `n`.
fn pred(n: usize) -> String {
    match std::env::var("STACK_SHAPE").as_deref().unwrap_or("or") {
        "or" => chain(n),
        "and" => vec!["$p.age >= 0"; n.max(1)].join(" and "),
        // 60 brackets around a chain of n
        "nest_or" => format!("{}{}{}", "(".repeat(60), chain(n), ")".repeat(60)),
        // a run of 60 `not`s before a bracketed chain
        "not_or" => format!("{}({})", "not ".repeat(60), chain(n)),
        // n nested `exists` blocks, each one hop deeper
        "exists" => {
            let mut m = "$x.age >= 0".to_string();
            for i in (0..n).rev() {
                let v = if i == 0 { "p".to_string() } else { format!("x{}", i - 1) };
                let inner = m.replace("$x.", &format!("$x{i}."));
                m = format!("exists {{ ${v} knows $x{i}  {inner} }}");
            }
            m
        }
        // n nested negation blocks
        "notblock" => format!("{}$p.age > 1{}", "not { $p knows $_  ".repeat(n), " }".repeat(n)),
        // a chain of n `or`ed bracketed `and` pairs
        "orand" => vec!["($p.age = 1 and $p.team = \"t0\")"; n.max(1)].join(" or "),
        other => panic!("unknown shape {other}"),
    }
}

fn source(n: usize) -> String {
    format!("query q() {{\n  match {{\n    $p: Person\n    {}\n  }}\n  return {{ $p.name }}\n}}\n", pred(n))
}

fn child(stage: &str, n: usize) {
    let src = source(n);
    match stage {
        "parse" => {
            let _ = omnigraph_compiler::query::parser::parse_query(&src).map(|_| ());
        }
        "typecheck" => {
            let schema = omnigraph_compiler::schema::parser::parse_schema(SCHEMA).unwrap();
            let catalog = omnigraph_compiler::build_catalog(&schema).unwrap();
            let file = omnigraph_compiler::query::parser::parse_query(&src).unwrap();
            if let FileBody::Queries(qs) = file.body {
                let _ = omnigraph_compiler::query::typecheck::typecheck_query(&catalog, &qs[0]);
            }
        }
        _ => {
            let dir = format!("/home/yawd/.cache/qlayout/g/stack-{}", std::process::id());
            let _ = std::fs::remove_dir_all(&dir);
            std::fs::create_dir_all(&dir).unwrap();
            let rt = tokio::runtime::Builder::new_current_thread().enable_all().build().unwrap();
            let r = rt.block_on(async {
                let s = Session::from_defaults(Arc::new(Omnigraph::init(&dir, SCHEMA).await.unwrap()), SessionSettings::default());
                s.load_with_receipt("main", "{\"type\":\"Person\",\"data\":{\"name\":\"a\",\"age\":1}}\n", omnigraph::loader::LoadMode::Append)
                    .await
                    .unwrap();
                s.query(ReadTarget::branch("main"), &src, "q", &ParamMap::new()).await.map(|_| ()).map_err(|e| e.to_string())
            });
            let _ = std::fs::remove_dir_all(&dir);
            if let Err(e) = r {
                println!("REFUSED {e}");
            }
        }
    }
}

/// True when `stage` at `n` completes on a thread of `stack` bytes.
fn survives(stage: &str, stack: usize, n: usize) -> bool {
    let out = Command::new(std::env::current_exe().unwrap())
        .args(["--exact", "probe_child", "--nocapture", "--test-threads=1"])
        .env("STACK_PROBE", format!("{stage}:{stack}:{n}"))
        .output()
        .unwrap();
    out.status.success()
}

#[test]
fn probe_child() {
    let Ok(spec) = std::env::var("STACK_PROBE") else { return };
    let v: Vec<&str> = spec.split(':').collect();
    let (stage, stack, n) = (v[0].to_string(), v[1].parse::<usize>().unwrap(), v[2].parse::<usize>().unwrap());
    let h = std::thread::Builder::new().stack_size(stack).spawn(move || child(&stage, n)).unwrap();
    h.join().unwrap();
}

#[test]
fn stack_probe() {
    if std::env::var_os("STACK_PROBE").is_some() {
        return;
    }
    for stack in [2usize << 20, 8 << 20] {
        for stage in ["parse", "typecheck", "query"] {
            // The largest n in 1..=256 (all accepted by Q006) that survives.
            let (mut lo, mut hi) = (1usize, 256usize);
            if survives(stage, stack, hi) {
                eprintln!("STACK {stage} stack={}MiB: survives the whole accepted range (n=256)", stack >> 20);
                continue;
            }
            while lo + 1 < hi {
                let mid = (lo + hi) / 2;
                if survives(stage, stack, mid) { lo = mid } else { hi = mid }
            }
            eprintln!("STACK {stage} stack={}MiB: survives n={lo}, aborts at n={hi} (accepted bound 256)", stack >> 20);
        }
    }
}
