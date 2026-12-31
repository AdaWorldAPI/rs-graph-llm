//! lance-graph calculates on the same Lance, DataFusion and Arrow. Two versions of
//! one of them in a program would not even share a type. The lock file shows it.

use std::collections::BTreeMap;

#[test]
fn every_lance_crate_is_there_once() {
    let lock = concat!(env!("CARGO_MANIFEST_DIR"), "/Cargo.lock");
    let lock = std::fs::read_to_string(lock).expect("cargo wrote a lock file");
    let mut copies = BTreeMap::<&str, usize>::new();
    for line in lock.lines() {
        if let Some(name) = line.strip_prefix("name = \"") {
            let name = name.trim_end_matches('"');
            if ["lance", "datafusion", "arrow"]
                .iter()
                .any(|family| name.starts_with(family))
            {
                *copies.entry(name).or_default() += 1;
            }
        }
    }
    assert!(copies.contains_key("lance") && copies.contains_key("datafusion"));
    copies.retain(|_, n| *n > 1);
    assert!(copies.is_empty(), "more than one copy: {copies:?}");
}
