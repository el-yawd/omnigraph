//! A second process: opens the graph and claims `main`'s writer epoch, as a server taking over does.
#[tokio::main]
async fn main() {
    let uri = std::env::args().nth(1).expect("graph uri");
    let db = omnigraph::db::Omnigraph::open(&uri).await.expect("open");
    let epoch = db.claim_branch_writer("main").await.expect("claim main");
    println!("claimed main at epoch {epoch}");
}
