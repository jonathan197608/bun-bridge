//! 极简 glob：只做构建期"把 `src/**/*.ts` 展开成文件列表"这一件事。
//!
//! 支持：
//! - `*`  段内任意字符（不含 `/`）
//! - `?`  段内单个字符
//! - `**` 跨任意层目录（含 0 层）
//!
//! 不支持 `[...]` 字符类与 `{a,b}` 花括号展开——需要时多写几条 pattern。
//! 不跟随目录符号链接，避免自指死循环。

use std::path::{Path, PathBuf};

/// 是否含通配符（含则按 glob 展开，否则当字面路径）
pub fn is_glob(p: &Path) -> bool {
    let s = p.to_string_lossy();
    s.contains('*') || s.contains('?')
}

/// 把 pattern 拆成段（统一 `/`，丢掉空段与 `.`）
fn segs_of(p: &Path) -> Vec<String> {
    p.to_string_lossy()
        .replace('\\', "/")
        .split('/')
        .filter(|s| !s.is_empty() && *s != ".")
        .map(|s| s.to_string())
        .collect()
}

/// pattern 里第一个通配段之前的静态前缀目录（用于 `cargo:rerun-if-changed` 监听新增文件）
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

/// 段内匹配：`*` 任意串、`?` 单字符，按字节回溯（路径段基本是 ASCII + UTF-8，够用）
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
        // 0 层
        walk(base, &segs[1..], out);
        // ≥1 层：只往下钻目录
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

/// 展开 pattern（相对路径以 `root` 为基准），返回排序去重后的文件列表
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
    // walk 从 base 起拼，结果已带 root 前缀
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
