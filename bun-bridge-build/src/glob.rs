//! Minimal glob: at build time it only expands `src/**/*.ts` into a file list.
//!
//! Supports:
//! - `*`  any run of characters inside one segment (never `/`)
//! - `?`  a single character inside one segment
//! - `**` any number of directory levels (including zero)
//!
//! Character classes `[...]` and brace expansion `{a,b}` are unsupported; write more patterns instead.
//! Directory symlinks are not followed, which rules out self-referential loops.

use std::path::{Path, PathBuf};

/// Whether the pattern contains wildcards (glob when true, literal path otherwise)
pub fn is_glob(p: &Path) -> bool {
    let s = p.to_string_lossy();
    s.contains('*') || s.contains('?')
}

/// Split a pattern into segments (normalize `/`, drop empty and `.` segments)
fn segs_of(p: &Path) -> Vec<String> {
    p.to_string_lossy()
        .replace('\\', "/")
        .split('/')
        .filter(|s| !s.is_empty() && *s != ".")
        .map(|s| s.to_string())
        .collect()
}

/// Static directory before the first wildcard segment (watched with `cargo:rerun-if-changed` to catch new files)
pub fn static_root(pattern: &Path) -> PathBuf {
    let abs = pattern.is_absolute();
    let mut out = PathBuf::new();
    for s in segs_of(pattern) {
        if s.contains('*') || s.contains('?') {
            break;
        }
        out.push(s);
    }
    if out.as_os_str().is_empty() {
        return if abs { PathBuf::from("/") } else { PathBuf::from(".") };
    }
    if abs && !out.has_root() {
        let mut p = PathBuf::from("/");
        p.push(out);
        return p;
    }
    out
}

/// Segment matching: `*` any run, `?` one char, byte-wise backtracking (segments are ASCII + UTF-8 in practice)
fn seg_match(pat: &str, name: &str) -> bool {
    let p: Vec<char> = pat.chars().collect();
    let n: Vec<char> = name.chars().collect();
    let (mut i, mut j) = (0usize, 0usize);
    let (mut star, mut mark) = (usize::MAX, 0usize);
    while j < n.len() {
        if i < p.len() && (p[i] == '?' || p[i] == n[j]) {
            i += 1;
            j += 1;
        } else if i < p.len() && p[i] == '*' {
            star = i;
            mark = j;
            i += 1;
        } else if star != usize::MAX {
            i = star + 1;
            mark += 1;
            j = mark;
        } else {
            return false;
        }
    }
    while i < p.len() && p[i] == '*' {
        i += 1;
    }
    i == p.len()
}

fn walk(base: &Path, segs: &[String], out: &mut Vec<PathBuf>) {
    if segs.is_empty() {
        if base.is_file() {
            out.push(base.to_path_buf());
        }
        return;
    }
    if segs[0] == "**" {
        // zero levels
        walk(base, &segs[1..], out);
        // one or more levels: only descend into directories
        let Ok(rd) = std::fs::read_dir(base) else {
            return;
        };
        let mut dirs: Vec<PathBuf> = Vec::new();
        for e in rd.flatten() {
            let p = e.path();
            let Ok(ft) = e.file_type() else { continue };
            if ft.is_dir() && !ft.is_symlink() {
                dirs.push(p);
            }
        }
        dirs.sort();
        for d in dirs {
            walk(&d, segs, out);
        }
        return;
    }
    let last = segs.len() == 1;
    let Ok(rd) = std::fs::read_dir(base) else {
        return;
    };
    let mut names: Vec<(String, PathBuf, bool)> = Vec::new();
    for e in rd.flatten() {
        let p = e.path();
        let Some(name) = p.file_name().and_then(|s| s.to_str()) else {
            continue;
        };
        if !seg_match(&segs[0], name) {
            continue;
        }
        let is_file = e.file_type().map(|t| t.is_file()).unwrap_or(false);
        names.push((name.to_string(), p, is_file));
    }
    names.sort();
    for (_, p, is_file) in names {
        if last {
            if is_file {
                out.push(p);
            }
        } else if p.is_dir() {
            walk(&p, &segs[1..], out);
        }
    }
}

/// Expand a pattern (relative to `root`) into a sorted, deduplicated file list
pub fn expand(pattern: &Path, root: &Path) -> Vec<PathBuf> {
    let segs = segs_of(pattern);
    if segs.is_empty() {
        return Vec::new();
    }
    let base: PathBuf = if pattern.is_absolute() {
        PathBuf::from("/")
    } else {
        root.to_path_buf()
    };
    let mut out = Vec::new();
    // walk builds paths from base, so results already carry the root prefix
    walk(&base, &segs, &mut out);
    out.sort();
    out.dedup();
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn seg_patterns() {
        assert!(seg_match("*.ts", "api.ts"));
        assert!(!seg_match("*.ts", "api.tsx"));
        assert!(seg_match("a?c.ts", "abc.ts"));
        assert!(seg_match("*", "anything"));
        assert!(seg_match("api*.ts", "api_v2.ts"));
    }

    #[test]
    fn expand_finds_nested() {
        let root = std::env::temp_dir().join(format!("bb-glob-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&root);
        std::fs::create_dir_all(root.join("src/deep/er")).unwrap();
        std::fs::write(root.join("src/a.ts"), "").unwrap();
        std::fs::write(root.join("src/b.js"), "").unwrap();
        std::fs::write(root.join("src/deep/c.ts"), "").unwrap();
        std::fs::write(root.join("src/deep/er/d.ts"), "").unwrap();

        let top = expand(Path::new("src/*.ts"), &root);
        assert_eq!(top.len(), 1, "{top:?}");

        let all = expand(Path::new("src/**/*.ts"), &root);
        assert_eq!(all.len(), 3, "{all:?}");

        assert_eq!(static_root(Path::new("src/**/*.ts")), PathBuf::from("src"));
        assert!(is_glob(Path::new("src/**/*.ts")));
        assert!(!is_glob(Path::new("src/a.ts")));

        let _ = std::fs::remove_dir_all(&root);
    }
}
