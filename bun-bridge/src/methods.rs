//! Local method table: **it only declares what this side implements**; the two sides may differ.
//! At startup both sides exchange it in one HI frame (name + param sig + return sig), then each side takes the union and
//! numbers it lexicographically by name; the wire only carries the `mi` index. The protocol layer knows no method names.
//!
//! Signatures are used only for startup consistency checks and documentation:
//!   params: one char per argument — s string / y bytes / n number / b bool / z null (empty = no args)
//!   ret:    s string / j JSON value / b raw bytes / v void (null)

use crate::wire::SigEntry;

/// Union numbering: identical tables on both sides yield identical `mi` values (names are ASCII, so JS and Rust sort alike).
pub fn build_index(
    local: &[SigEntry],
    peer: &[SigEntry],
) -> (Vec<String>, std::collections::HashMap<String, u16>) {
    let mut names: Vec<String> = local.iter().chain(peer.iter()).map(|e| e.name.clone()).collect();
    names.sort();
    names.dedup();
    let idx = names
        .iter()
        .enumerate()
        .map(|(i, n)| (n.clone(), i as u16))
        .collect();
    (names, idx)
}
