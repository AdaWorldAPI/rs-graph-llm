//! Cargo takes `[patch]` only from the workspace that builds, so lance-context's
//! list is copied into this crate's manifest. If theirs grows and ours doesn't,
//! two copies of a crate end up in the build. The lock file shows it.

use std::collections::BTreeMap;

#[test]
fn every_lance_crate_is_there_once() {
    let lock = concat!(env!("CARGO_MANIFEST_DIR"), "/Cargo.lock");
    let lock = std::fs::read_to_string(lock).expect("cargo wrote a lock file");
    let mut copies = BTreeMap::<&str, usize>::new();
    for line in lock.lines() {
        if let Some(name) = line.strip_prefix("name = \"") {
            let name = name.trim_end_matches('"');
            if name.starts_with("lance") || name.starts_with("datafusion") {
                *copies.entry(name).or_default() += 1;
            }
        }
    }
    assert!(copies.contains_key("lance") && copies.contains_key("lance-core"));
    copies.retain(|_, n| *n > 1);
    assert!(copies.is_empty(), "more than one copy: {copies:?}");
}
