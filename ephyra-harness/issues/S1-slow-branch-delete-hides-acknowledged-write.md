**Title:** bug: a slow branch delete makes reads of `main` miss an acknowledged write

### Actual result

In a process that claimed `main`, a branch delete whose answer arrives late can put an older version of `main` back on record as the latest. Reads then trust that version and stop checking the store, so a handle whose view is that old misses newer commits, acknowledged ones included. There is no error. It lasts until the process next publishes on `main`. No stored data is lost.

### Expected result

The read returns the acknowledged write. `read:2`: "a read sees every commit acknowledged before the read began".

### Reproduction

With the engine's `failpoints` feature, on a local graph with `node Person { name: String @key }`, a branch `feature`, `main` claimed with `claim_branch_writer`, and a second handle (`reader`) open in the same process:

1. Start `branch_delete("feature")`. Hold its answer once its retired row is durable on `main` (`PUBLISH_POST_MERGE_PRE_ACK`).
2. Read `main` on `reader`.
3. Insert `bob`. The write is acknowledged.
4. Insert `carol`, failing before anything is sent (`PUBLISH_PRE_MERGE`).
5. Release the delete, then read `main` on `reader` again.

```
durable, from a new handle: [{"p.name":"bob"}]
reader's next read:         []
```

It fails every time (5 of 5). It passes if the claim, step 2 or step 4 is left out, or if the delete is answered before step 2. Test: LINK-TO-specular/repro/tests/s1.rs. GQT cannot express this: it needs a delete paused partway and two handles.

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
query add_carol() { insert Person { name: "carol" } }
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
async fn a_slow_branch_delete_does_not_hide_an_acknowledged_write() {
    let _scenario = FailScenario::setup();
    let dir = tempfile::tempdir().unwrap();
    let uri = dir.path().to_str().unwrap();
    let db = Arc::new(Omnigraph::init(uri, SCHEMA).await.unwrap());
    db.branch_create("feature").await.unwrap();
    db.claim_branch_writer("main").await.unwrap(); // as a server does at startup
    let reader = Arc::new(Omnigraph::open(uri).await.unwrap());

    // 1. The delete's retired row is durable on `main`; its answer is held back.
    let (_tombstone_guard, tombstone) = catalog::BRANCH_DELETE_POST_TOMBSTONE.hold();
    let deleter = Arc::clone(&db);
    let delete = tokio::spawn(async move { deleter.branch_delete("feature").await });
    tokio::task::block_in_place(|| tombstone.wait_until_reached());
    let (_row_guard, retired_row) = catalog::PUBLISH_POST_MERGE_PRE_ACK.hold();
    tombstone.release();
    tokio::task::block_in_place(|| retired_row.wait_until_reached());

    // 2. The other handle reads, so its view is at the retired row.
    people(&reader).await;

    // 3. A write is acknowledged.
    session(&db).mutate("main", GQ, "add_bob", &Default::default()).await.unwrap();

    // 4. The next write fails before it sends anything.
    let failing = catalog::PUBLISH_PRE_MERGE.fail_always();
    session(&db).mutate("main", GQ, "add_carol", &Default::default()).await.unwrap_err();
    drop(failing);

    // 5. The delete's answer arrives.
    retired_row.release();
    delete.await.unwrap().unwrap();
    assert!(!retired_row.timed_out());

    let read = people(&reader).await;
    let durable = people(&Arc::new(Omnigraph::open(uri).await.unwrap())).await;
    eprintln!("durable, from a new handle: {durable}");
    eprintln!("reader's next read:         {read}");
    assert!(durable.contains("bob"));
    assert!(read.contains("bob"), "read:2: the acknowledged write is missing");
}
```

</details>

Two other ways to reach it, both reproduced (LINK-TO-specular/repro/tests/held_hint.rs):

- **No failure at all:** a second branch delete that is still publishing takes the place of step 4. The write is missing until that delete finishes.
- **One handle (by reading, a server opens one per graph):** the write lands but its answer and its read-back are lost, so the caller is told the outcome is in doubt. If the delete's answer arrives before the caller reads to settle it, as `E4` advises, the write appears not to have landed.

### Cause

A failed publication withdraws the recorded version so that reads check the store again. `settle_claim_version` in `crates/omnigraph-catalog/src/writer_epoch.rs` then records `entry.landed.unwrap_or(0).max(version)`. After a withdrawal there is no maximum left, so an older publication that settles late is recorded as the latest, and `head_is_current` in `crates/omnigraph/src/db/graph_coordinator.rs` answers from it without a probe.

The delete can overlap the write because `branch_delete_impl` publishes its retired row on `main` but takes only the deleted branch's gate, not `main`'s.

Possible fix: count withdrawals, and ignore a settle whose attempt began before the latest one. This passes in a small TLA+ model of the mechanism; it has not been tried in the code.

### Version and environment

Upstream `main` at `5b7ab1c2`, debug build, embedded Rust API. Linux, local filesystem. Not tested over HTTP or on S3. The code involved is the same on `main` at `53a45354`, by comparing source.

Related: #1350 (reads that skip the probe) and #1504 (branch rows on `main`). By reading, the bug needs both; not bisected.
