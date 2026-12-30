//! Fails if the model has to read more than before, or misses something it needs.
//! `cargo bench --bench context` shows by how much sizes changed.

#[path = "../benches/common/mod.rs"]
mod common;

#[test]
fn stays_within_the_limits() {
    let mut over = Vec::new();
    for size in common::SIZES {
        let bytes = (size.measure)();
        println!("{}: {bytes} bytes, limit {}", size.name, size.limit);
        if bytes > size.limit {
            over.push(format!(
                "{}: {bytes} bytes, limit {}",
                size.name, size.limit
            ));
        }
    }
    assert!(
        over.is_empty(),
        "over the limits in benches/common/mod.rs:\n{}",
        over.join("\n")
    );
}
