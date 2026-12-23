**Title:** bug: a read can answer from before a commit that `commit list` already showed

### Actual result

In a process that claimed `main`, while a write is durable but its answer has not come back, `commit list` shows the new commit. A read that starts after that, on the same handle, returns the state before it. It clears when the write's answer arrives.

### Expected result

Once a commit has been shown, later reads include it. `read:2`: "a client's requests see its own writes and never go back in time". `E1` also calls one branch a linearizable object, which rules this out even though the write is not acknowledged yet.

### Reproduction

With the engine's `failpoints` feature, on a local graph with `node Person { name: String @key }` and `main` claimed with `claim_branch_writer`, all on one handle:

1. Start inserting `bob`. Hold the answer once the write is durable (`PUBLISH_POST_MERGE_PRE_ACK`).
2. List the commits.
3. Read `main`.
4. Release the write and read again.

```
commits listed: 1, then 2
read after that list:         []
read after the write answers: [{"p.name":"bob"}]
```

It fails every time (5 of 5), and passes without the claim. Nothing fails in this run; the hold only stands in for a slow answer from the store. Test: LINK-TO-specular/repro/tests/s2.rs. GQT cannot express this: it needs a write paused partway.

<details>
<summary>Complete test</summary>

Depends on `omnigraph-engine` with `failpoints`, `tokio` and `tempfile`.

```rust
use std::sync::Arc;

use omnigraph::db::{Omnigraph, ReadTarget};
use omnigraph::seams::{FailScenario, catalog};
use omnigraph::{session::Session, settings::SessionSettings};

const SCHEMA: &str = "node Person { name: String @key }";
const GQ: &str = r#"
query add_bob() { insert Person { name: "bob" } }
query people() { match { $p: Person } return { $p.name } }
"#;

fn session(db: &Arc<Omnigraph>) -> Session {
    Session::from_defaults(Arc::clone(db), SessionSettings::default())
}

async fn people(db: &Arc<Omnigraph>) -> String {
    let rows = session(db)
        .query(ReadTarget::branch("main"), GQ, "people", &Default::default())
        .await
        .unwrap();
    rows.to_rust_json().unwrap().to_string()
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_read_does_not_go_back_behind_a_listed_commit() {
    let _scenario = FailScenario::setup();
    let dir = tempfile::tempdir().unwrap();
    let db = Arc::new(Omnigraph::init(dir.path().to_str().unwrap(), SCHEMA).await.unwrap());
    db.claim_branch_writer("main").await.unwrap(); // as a server does at startup
    let before = db.list_commits(None).await.unwrap().len();

    // 1. A write is durable on `main`; its answer is held back.
    let (_guard, durable) = catalog::PUBLISH_POST_MERGE_PRE_ACK.hold();
    let writer = session(&db);
    let write =
        tokio::spawn(async move { writer.mutate("main", GQ, "add_bob", &Default::default()).await });
    tokio::task::block_in_place(|| durable.wait_until_reached());

    // 2. The commit is listed. 3. A later read on the same handle.
    let listed = db.list_commits(None).await.unwrap().len();
    let read = people(&db).await;

    durable.release();
    write.await.unwrap().unwrap();
    assert!(!durable.timed_out());
    let answered = people(&db).await;
    eprintln!("commits listed: {before}, then {listed}");
    eprintln!("read after that list:         {read}");
    eprintln!("read after the write answers: {answered}");
    assert_eq!(listed, before + 1);
    assert!(answered.contains("bob"));
    assert!(read.contains("bob"), "read:2: the read went back behind a listed commit");
}
```

</details>

### Cause

`commit list` opens a fresh view of the branch. A read asks `head_is_current` in `crates/omnigraph/src/db/graph_coordinator.rs`, which compares the handle's view with the version of the process's last settled publication and does not probe. A write leaves that older version on record while its put is in flight, and withdraws it only if it fails. A claim (`put_claim`) and a branch row (`put_row`) in `crates/omnigraph-catalog/src/publisher.rs` withdraw it before their put.

Possible fix: withdraw before the put for writes too. Reads that overlap a write would then cost one head check. This passes in a small TLA+ model of the mechanism; it has not been tried in the code.

### Version and environment

Upstream `main` at `5b7ab1c2`, debug build, embedded Rust API. Linux, local filesystem. Not tested over HTTP or on S3. The code involved is the same on `main` at `53a45354`, by comparing source.

Related: #1350 (reads that skip the probe).
