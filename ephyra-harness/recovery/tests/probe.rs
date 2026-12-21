#[test]
fn list_seams() {
    use omnigraph::seams::catalog;
    for e in catalog::ALL {
        println!("{:?}\t{}\t{:?}", e.op(), e.name(), e.effects());
    }
}
