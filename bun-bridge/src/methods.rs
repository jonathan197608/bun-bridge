//! Local method table: **it only declares what this side implements**; the two sides may differ.
//! At startup both sides exchange it in one HI frame (name + param sig + return sig), then each side takes the union and
//! numbers it lexicographically by name; the wire only carries the `mi` index. The protocol layer knows no method names.
//!
//! Ordering must match JavaScript's `Array.prototype.sort()` (UTF-16 code unit order), not Rust's
//! UTF-8 byte order: they disagree for astral characters (surrogate pairs 0xD800..0xDFFF) vs BMP
//! characters in U+E000..U+FFFF, which would silently map `mi` to different methods on each side.
//!
//! Signatures are used only for startup consistency checks and documentation:
//!   params: one char per argument — s string / y bytes / n number / b bool / z null (empty = no args)
//!   ret:    s string / j JSON value / b raw bytes / v void (null)

use crate::wire::SigEntry;

/// Compare strings in JS `Array.prototype.sort()` order (UTF-16 code units).
pub fn cmp_js_str(a: &str, b: &str) -> std::cmp::Ordering {
    a.encode_utf16().cmp(b.encode_utf16())
}

/// Union numbering: identical tables on both sides yield identical `mi` values.
pub fn build_index(
    local: &[SigEntry],
    peer: &[SigEntry],
) -> (Vec<String>, std::collections::HashMap<String, u16>) {
    let mut names: Vec<String> = local.iter().chain(peer.iter()).map(|e| e.name.clone()).collect();
    names.sort_by(|a, b| cmp_js_str(a, b));
    names.dedup();
    // `mi` is u16: never wrap a larger table into index 0 (on_hi rejects tables > u16::MAX, but
    // build_index is public and must not silently produce a colliding index on its own).
    names.truncate(u16::MAX as usize);
    let idx = names
        .iter()
        .enumerate()
        .map(|(i, n)| (n.clone(), i as u16))
        .collect();
    (names, idx)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn oversized_table_does_not_wrap_mi_to_zero() {
        let local: Vec<SigEntry> = (0..=u16::MAX as usize + 1)
            .map(|i| SigEntry {
                name: format!("m{i:06}"),
                params: String::new(),
                ret: "v".into(),
            })
            .collect();
        let (table, idx) = build_index(&local, &[]);
        assert_eq!(table.len(), u16::MAX as usize);
        assert_eq!(idx.len(), table.len());
        for (i, n) in table.iter().enumerate() {
            assert_eq!(idx[n], i as u16, "mi must stay unique and in order");
        }
    }
}

