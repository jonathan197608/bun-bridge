//! Which exports are internal: an export that another file in the scan set imports is an
//! implementation detail, not part of the bridge surface, so it is not registered as a method.
//!
//! Only relative / absolute specifiers are resolved (bare package names and aliases are not ours to
//! read). Extension-less specifiers try `.ts`, `.js` and `/index.*`; a `.js` specifier also tries the
//! matching `.ts`, which is what `NodeNext` style sources write.

use std::collections::HashSet;
use std::path::{Path, PathBuf};

/// Marker for "the whole module is pulled in" (`export * from`).
pub const ALL: &str = "*";

/// One import or re-export statement
struct Ref {
    spec: String,
    /// Named bindings (`import { a, b as c }`, `export { a } from`)
    names: Vec<String>,
    /// Namespace binding (`import * as ns from`)
    ns: Option<String>,
    /// `export * from`
    star: bool,
}

/// (file, exported name) pairs that are used by another file. `ALL` means every export of that file.
pub fn referenced(files: &[PathBuf]) -> std::io::Result<HashSet<(PathBuf, String)>> {
    let known: HashSet<&PathBuf> = files.iter().collect();
    let mut out: HashSet<(PathBuf, String)> = HashSet::new();
    for f in files {
        let src = std::fs::read_to_string(f)?;
        let code = blank_comments(&src);
        for r in parse_imports(&code) {
            let Some(target) = resolve(f, &r.spec) else {
                continue;
            };
            if !known.contains(&target) {
                continue;
            }
            for n in &r.names {
                out.insert((target.clone(), n.clone()));
            }
            if r.star {
                out.insert((target.clone(), ALL.to_string()));
            }
            if let Some(ns) = &r.ns {
                for m in ns_members(&code, ns) {
                    out.insert((target.clone(), m));
                }
            }
        }
    }
    Ok(out)
}

/// Whether `name` (a source export) of `file` is internal
pub fn is_internal(set: &HashSet<(PathBuf, String)>, file: &Path, name: &str) -> bool {
    set.contains(&(file.to_path_buf(), name.to_string()))
        || set.contains(&(file.to_path_buf(), ALL.to_string()))
}

fn parse_imports(code: &str) -> Vec<Ref> {
    let b = code.as_bytes();
    let mut out = Vec::new();
    let mut i = 0usize;
    while i < b.len() {
        let is_import = kw_at(code, i, "import");
        let is_export = kw_at(code, i, "export");
        if !is_import && !is_export {
            i += 1;
            continue;
        }
        let kw = if is_import { 6 } else { 6 };
        let j = skip_ws(b, i + kw);
        // `import "x"` (side effect): nothing to bind, but the module is loaded
        if is_import {
            if let Some((spec, after)) = read_str(code, j) {
                out.push(Ref {
                    spec,
                    names: Vec::new(),
                    ns: None,
                    star: false,
                });
                i = after;
                continue;
            }
        }
        // `export` only forwards when it starts with `*` or `{`
        if is_export {
            match b.get(j) {
                Some(b'*') | Some(b'{') => {}
                _ => {
                    i += 6;
                    continue;
                }
            }
        }
        // Window: up to the first `;` (import/export statements cannot contain one before `from`)
        let end = find_bytes(b, b";", j).unwrap_or(b.len());
        let window = &code[j..end];
        let Some(from_pos) = find_kw(window, "from") else {
            i += 6;
            continue;
        };
        let mid = window[..from_pos].trim();
        let after_from = skip_ws(b, j + from_pos + 4);
        let Some((spec, after)) = read_str(code, after_from) else {
            i += 6;
            continue;
        };
        // `import type { A } from` is erased at runtime
        if mid.starts_with("type ") || mid == "type" {
            i = after;
            continue;
        }
        let mut r = Ref {
            spec,
            names: Vec::new(),
            ns: None,
            star: false,
        };
        if mid.starts_with('*') {
            // `export * from` re-exports everything; `import * as ns` only pulls the members it touches
            let alias = mid.find(" as ").map(|p| mid[p + 4..].trim().to_string());
            if is_export {
                r.star = true;
                r.ns = alias;
            } else {
                r.ns = alias;
            }
        } else if let Some(open) = mid.find('{') {
            let close = mid[open..].find('}').map(|p| open + p).unwrap_or(mid.len());
            for item in mid[open + 1..close].split(',') {
                let item = item.trim();
                if item.is_empty() {
                    continue;
                }
                // `type A` is a type-only binding
                let item = item.strip_prefix("type ").map(|_| "").unwrap_or(item);
                if item.is_empty() {
                    continue;
                }
                // `a as b` -> the imported name is `a`
                let name = item.split(" as ").next().unwrap_or(item).trim();
                if !name.is_empty() {
                    r.names.push(name.to_string());
                }
            }
        }
        out.push(r);
        i = after;
    }
    out
}

/// Members touched through a namespace binding (`ns.foo`)
fn ns_members(code: &str, ns: &str) -> Vec<String> {
    let pat = format!("{ns}.");
    let pb = pat.as_bytes();
    let b = code.as_bytes();
    let mut out = Vec::new();
    let mut from = 0usize;
    while let Some(p) = find_bytes(b, pb, from) {
        // The binding must be a standalone identifier, not the tail of a longer one
        if p > 0 && is_ident_byte(b[p - 1]) {
            from = p + 1;
            continue;
        }
        let start = p + pat.len();
        let mut j = start;
        while j < b.len() && is_ident_byte(b[j]) {
            j += 1;
        }
        if j > start {
            out.push(code[start..j].to_string());
        }
        from = j.max(p + 1);
    }
    out
}

fn resolve(from: &Path, spec: &str) -> Option<PathBuf> {
    if !(spec.starts_with('.') || spec.starts_with('/')) {
        return None; // bare package name or alias: not part of the scan set
    }
    let base = if spec.starts_with('/') {
        PathBuf::from(spec)
    } else {
        from.parent()?.join(spec)
    };
    let mut cands: Vec<PathBuf> = Vec::new();
    if base.extension().is_some() {
        cands.push(base.clone());
        // NodeNext writes `./api.js` for a `./api.ts` source
        if base.extension().and_then(|e| e.to_str()) == Some("js") {
            cands.push(base.with_extension("ts"));
        }
    } else {
        for ext in ["ts", "js"] {
            let mut p = base.as_os_str().to_owned();
            p.push(".");
            p.push(ext);
            cands.push(PathBuf::from(p));
        }
        for ext in ["ts", "js"] {
            cands.push(base.join(format!("index.{ext}")));
        }
    }
    for c in cands {
        if let Ok(c) = std::fs::canonicalize(&c) {
            if c.is_file() {
                return Some(c);
            }
        }
    }
    None
}

/// Blank out comments, keep string literals verbatim (import specifiers live in strings)
fn blank_comments(src: &str) -> String {
    let b = src.as_bytes();
    let mut out = b.to_vec();
    let mut i = 0usize;
    while i < b.len() {
        match b[i] {
            b'/' if i + 1 < b.len() && b[i + 1] == b'/' => {
                while i < b.len() && b[i] != b'\n' {
                    out[i] = b' ';
                    i += 1;
                }
            }
            b'/' if i + 1 < b.len() && b[i + 1] == b'*' => {
                out[i] = b' ';
                out[i + 1] = b' ';
                i += 2;
                while i + 1 < b.len() && !(b[i] == b'*' && b[i + 1] == b'/') {
                    if b[i] != b'\n' {
                        out[i] = b' ';
                    }
                    i += 1;
                }
                if i + 1 < b.len() {
                    out[i] = b' ';
                    out[i + 1] = b' ';
                    i += 2;
                }
            }
            q @ (b'"' | b'\'' | b'`') => {
                i += 1;
                while i < b.len() {
                    if b[i] == b'\\' {
                        i += 2;
                        continue;
                    }
                    if b[i] == q {
                        i += 1;
                        break;
                    }
                    i += 1;
                }
            }
            _ => i += 1,
        }
    }
    String::from_utf8_lossy(&out).into_owned()
}

fn read_str(code: &str, i: usize) -> Option<(String, usize)> {
    let b = code.as_bytes();
    let q = *b.get(i)?;
    if q != b'"' && q != b'\'' {
        return None;
    }
    let mut j = i + 1;
    while j < b.len() {
        if b[j] == b'\\' {
            j += 2;
            continue;
        }
        if b[j] == q {
            return Some((code[i + 1..j].to_string(), j + 1));
        }
        j += 1;
    }
    None
}

/// Byte-wise so that a scan position inside a multi-byte character never panics
fn kw_at(s: &str, i: usize, kw: &str) -> bool {
    let b = s.as_bytes();
    let k = kw.as_bytes();
    if i + k.len() > b.len() || &b[i..i + k.len()] != k {
        return false;
    }
    let before_ok = i == 0 || !is_ident_byte(b[i - 1]);
    let end = i + k.len();
    before_ok && (end >= b.len() || !is_ident_byte(b[end]))
}

fn find_kw(s: &str, kw: &str) -> Option<usize> {
    find_bytes(s.as_bytes(), kw.as_bytes(), 0)
}

/// First occurrence of `needle` at or after `from`, byte-wise
fn find_bytes(hay: &[u8], needle: &[u8], from: usize) -> Option<usize> {
    if needle.is_empty() || hay.len() < needle.len() {
        return None;
    }
    let mut i = from;
    while i + needle.len() <= hay.len() {
        if hay[i] == needle[0] && &hay[i..i + needle.len()] == needle {
            return Some(i);
        }
        i += 1;
    }
    None
}

fn skip_ws(b: &[u8], mut i: usize) -> usize {
    while i < b.len() && (b[i] as char).is_whitespace() {
        i += 1;
    }
    i
}

fn is_ident_byte(c: u8) -> bool {
    c.is_ascii_alphanumeric() || c == b'_' || c == b'$' || c >= 0x80
}

#[cfg(test)]
mod tests {
    use super::*;

    fn tmp(tag: &str) -> PathBuf {
        let p = std::env::temp_dir().join(format!("bb-imp-{tag}-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&p);
        std::fs::create_dir_all(&p).unwrap();
        p
    }

    #[test]
    fn named_extension_less_and_js_specifiers() {
        let d = tmp("named");
        std::fs::write(d.join("util.ts"), "export function helper(a: number): number { return a }")
            .unwrap();
        std::fs::write(
            d.join("api.ts"),
            "import { helper } from \"./util\";\nexport function add(a: number): number { return helper(a) }\n",
        )
        .unwrap();
        let files = vec![
            std::fs::canonicalize(d.join("util.ts")).unwrap(),
            std::fs::canonicalize(d.join("api.ts")).unwrap(),
        ];
        let set = referenced(&files).unwrap();
        assert!(is_internal(&set, &files[0], "helper"), "{set:?}");
        assert!(!is_internal(&set, &files[1], "add"));
        let _ = std::fs::remove_dir_all(&d);
    }

    #[test]
    fn js_specifier_points_at_ts_source() {
        let d = tmp("nodenext");
        std::fs::write(d.join("util.js"), "/** @returns {number} */\nexport function helper() { return 1 }\n")
            .unwrap();
        std::fs::write(d.join("api.js"), "import { helper } from \"./util.js\";\nexport function add(a) { return helper() + a }\n")
            .unwrap();
        let files = vec![
            std::fs::canonicalize(d.join("util.js")).unwrap(),
            std::fs::canonicalize(d.join("api.js")).unwrap(),
        ];
        let set = referenced(&files).unwrap();
        assert!(is_internal(&set, &files[0], "helper"), "{set:?}");
        let _ = std::fs::remove_dir_all(&d);
    }

    #[test]
    fn reexport_marks_everything_internal() {
        let d = tmp("star");
        std::fs::write(d.join("a.ts"), "export function one(a: number): number { return a }\n").unwrap();
        std::fs::write(d.join("index.ts"), "export * from \"./a\";\n").unwrap();
        let files = vec![
            std::fs::canonicalize(d.join("a.ts")).unwrap(),
            std::fs::canonicalize(d.join("index.ts")).unwrap(),
        ];
        let set = referenced(&files).unwrap();
        assert!(is_internal(&set, &files[0], "one"), "{set:?}");
        let _ = std::fs::remove_dir_all(&d);
    }

    #[test]
    fn namespace_import_only_hides_used_members() {
        let d = tmp("ns");
        std::fs::write(
            d.join("util.ts"),
            "export function used(a: number): number { return a }\nexport function untouched(a: number): number { return a }\n",
        )
        .unwrap();
        std::fs::write(
            d.join("api.ts"),
            "import * as u from \"./util\";\nexport function add(a: number): number { return u.used(a) }\n",
        )
        .unwrap();
        let files = vec![
            std::fs::canonicalize(d.join("util.ts")).unwrap(),
            std::fs::canonicalize(d.join("api.ts")).unwrap(),
        ];
        let set = referenced(&files).unwrap();
        assert!(is_internal(&set, &files[0], "used"), "{set:?}");
        assert!(!is_internal(&set, &files[0], "untouched"), "{set:?}");
        let _ = std::fs::remove_dir_all(&d);
    }

    #[test]
    fn comments_and_type_imports_are_ignored() {
        let d = tmp("comments");
        std::fs::write(d.join("util.ts"), "export function helper(a: number): number { return a }\n")
            .unwrap();
        std::fs::write(
            d.join("api.ts"),
            "// import { helper } from \"./util\";\n/* import { helper } from \"./util\"; */\nimport type { T } from \"./util\";\nexport function add(a: number): number { return a }\n",
        )
        .unwrap();
        let files = vec![
            std::fs::canonicalize(d.join("util.ts")).unwrap(),
            std::fs::canonicalize(d.join("api.ts")).unwrap(),
        ];
        let set = referenced(&files).unwrap();
        assert!(!is_internal(&set, &files[0], "helper"), "{set:?}");
        let _ = std::fs::remove_dir_all(&d);
    }

    #[test]
    fn bare_specifiers_are_not_resolved() {
        let d = tmp("bare");
        std::fs::write(d.join("api.ts"), "import { read } from \"node:fs\";\nexport function add(a: number): number { return a }\n").unwrap();
        let files = vec![std::fs::canonicalize(d.join("api.ts")).unwrap()];
        let set = referenced(&files).unwrap();
        assert!(set.is_empty(), "{set:?}");
        let _ = std::fs::remove_dir_all(&d);
    }
}
