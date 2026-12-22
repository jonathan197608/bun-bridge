//! 极简 TS 导出函数扫描器。
//!
//! 只做一件事：从 `export function` / `export const` 里抠出「名字 + 参数类型 + 返回类型」。
//! 不做完整语法分析——协议只认 5 种标量，超出就报错，不猜。
//!
//! 支持的写法：
//! ```ts
//! export function add(a: number, b: number): number { ... }
//! export async function upper(s: string): Promise<string> { ... }
//! export const mul = (a: number, b: number): number => a * b;
//! export const slow = async (ms: number): Promise<void> => { ... }
//! ```

use std::fmt;

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct FnSig {
    /// 线上方法名（默认 `<相对路径点分>.<原名>`，由 `Build` 组装）
    pub name: String,
    /// 源码里的导出函数名（codegen 调 `m0.<orig>` 用）
    pub orig: String,
    /// 来源文件（构建期报错定位用，扫描时为空）
    pub name_src: String,
    /// 每字符一个参数类型：`s` 字符串 / `y` 字节 / `n` 数字 / `b` 布尔 / `z` null
    pub params: String,
    /// 返回类型：`s` / `j` / `b` / `v`
    pub ret: String,
    /// `y` 出现在返回位时，生成侧要包一层 `RawBytes`
    pub ret_bytes: bool,
    /// 目标函数是 async（或返回注解是 `Promise<T>`）：wrapper 需要 await
    pub is_async: bool,
    pub line: usize,
}

#[derive(Debug)]
pub struct ScanError {
    pub file: String,
    pub line: usize,
    pub msg: String,
}

impl fmt::Display for ScanError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "{}:{}: {}", self.file, self.line, self.msg)
    }
}

impl std::error::Error for ScanError {}

/// 扫描一个文件里所有可桥接的导出函数。
pub fn scan_file(path: &std::path::Path) -> Result<Vec<FnSig>, ScanError> {
    let src = std::fs::read_to_string(path).map_err(|e| ScanError {
        file: path.display().to_string(),
        line: 0,
        msg: e.to_string(),
    })?;
    scan_source(&src, &path.display().to_string())
}

/// 扫描源码文本（`file` 只用于报错定位）。
pub fn scan_source(src: &str, file: &str) -> Result<Vec<FnSig>, ScanError> {
    let clean = strip_comments_and_strings(src);
    let bytes = clean.as_bytes();
    let mut out = Vec::new();
    let mut i = 0usize;

    while let Some(pos) = find_export(&clean, i) {
        i = pos + 6;
        let mut j = skip_ws(bytes, i);
        let mut is_async_fn = false;
        if starts_with_kw(&clean, j, "async") {
            is_async_fn = true;
            j = skip_ws(bytes, j + 5);
        }
        if starts_with_kw(&clean, j, "function") {
            j = skip_ws(bytes, j + 8);
            // function* 生成器不支持
            if bytes.get(j) == Some(&b'*') {
                return Err(err(file, line_of(src, j), "generator functions are not supported"));
            }
            let (name, after) = read_ident(&clean, j).ok_or_else(|| {
                err(file, line_of(src, j), "expected function name after `export function`")
            })?;
            j = skip_ws(bytes, after);
            if bytes.get(j) != Some(&b'(') {
                return Err(err(file, line_of(src, j), "expected `(` after function name"));
            }
            let (params, after_params) = parse_params(&clean, j).map_err(|m| {
                err(file, line_of(src, j), m)
            })?;
            let (ret_txt, after_ret) = parse_ret_after_parens(&clean, after_params);
            let ret = map_ret(&ret_txt, file, line_of(src, after_ret))
                .map_err(|m| err(file, line_of(src, j), m))?;
            out.push(FnSig {
                name: name.clone(),
                orig: name,
                name_src: String::new(),
                params,
                ret: ret.0,
                ret_bytes: ret.1,
                is_async: is_async_fn || ret.2,
                line: line_of(src, pos),
            });
            i = after_ret;
            continue;
        }
        if starts_with_kw(&clean, j, "const")
            || starts_with_kw(&clean, j, "let")
            || starts_with_kw(&clean, j, "var")
        {
            let kw_len = if starts_with_kw(&clean, j, "const") { 5 } else { 3 };
            j = skip_ws(bytes, j + kw_len);
            let Some((name, after)) = read_ident(&clean, j) else {
                continue;
            };
            j = skip_ws(bytes, after);
            if bytes.get(j) != Some(&b'=') {
                continue; // 常量值，不是函数
            }
            j = skip_ws(bytes, j + 1);
            let mut arrow_async = false;
            if starts_with_kw(&clean, j, "async") {
                arrow_async = true;
                j = skip_ws(bytes, j + 5);
            }
            if bytes.get(j) != Some(&b'(') {
                continue; // 对象/字面量
            }
            let (params, after_params) = parse_params(&clean, j).map_err(|m| {
                err(file, line_of(src, j), m)
            })?;
            let (ret_txt, after_ret) = parse_ret_after_parens(&clean, after_params);
            if !clean[after_ret..].trim_start().starts_with("=>")
                && !clean[after_ret..].trim_start().starts_with('{')
            {
                continue;
            }
            let ret = map_ret(&ret_txt, file, line_of(src, after_ret))
                .map_err(|m| err(file, line_of(src, j), m))?;
            out.push(FnSig {
                name: name.clone(),
                orig: name,
                name_src: String::new(),
                params,
                ret: ret.0,
                ret_bytes: ret.1,
                is_async: arrow_async || ret.2,
                line: line_of(src, pos),
            });
            i = after_ret;
        }
    }
    Ok(out)
}

fn err(file: &str, line: usize, msg: impl Into<String>) -> ScanError {
    ScanError {
        file: file.to_string(),
        line,
        msg: msg.into(),
    }
}

fn line_of(src: &str, byte: usize) -> usize {
    src.as_bytes()[..byte.min(src.len())]
        .iter()
        .filter(|b| **b == b'\n')
        .count()
        + 1
}

fn find_export(s: &str, from: usize) -> Option<usize> {
    let b = s.as_bytes();
    let mut i = from;
    while i + 6 <= b.len() {
        if &s[i..i + 6] == "export" {
            let before_ok = i == 0 || !is_ident_byte(b[i - 1]);
            let after_ok = i + 6 >= b.len() || !is_ident_byte(b[i + 6]);
            if before_ok && after_ok {
                return Some(i);
            }
        }
        i += 1;
    }
    None
}

fn is_ident_byte(c: u8) -> bool {
    c.is_ascii_alphanumeric() || c == b'_' || c == b'$' || c >= 0x80
}

fn skip_ws(b: &[u8], mut i: usize) -> usize {
    while i < b.len() && (b[i] as char).is_whitespace() {
        i += 1;
    }
    i
}

fn starts_with_kw(s: &str, i: usize, kw: &str) -> bool {
    if !s[i..].starts_with(kw) {
        return false;
    }
    let end = i + kw.len();
    end >= s.len() || !is_ident_byte(s.as_bytes()[end])
}

fn read_ident(s: &str, i: usize) -> Option<(String, usize)> {
    let b = s.as_bytes();
    let mut j = i;
    while j < b.len() && is_ident_byte(b[j]) {
        j += 1;
    }
    if j == i {
        return None;
    }
    Some((s[i..j].to_string(), j))
}

/// 从 `(` 开始配对，返回 (参数签名串, 右括号后一位)
fn parse_params(s: &str, open: usize) -> Result<(String, usize), String> {
    let b = s.as_bytes();
    let mut depth = 0i32;
    let mut i = open;
    let mut inner_end = None;
    while i < b.len() {
        match b[i] {
            b'(' | b'[' | b'{' => depth += 1,
            b')' | b']' | b'}' => {
                depth -= 1;
                if depth == 0 {
                    inner_end = Some(i);
                    break;
                }
            }
            _ => {}
        }
        i += 1;
    }
    let inner_end = inner_end.ok_or("unbalanced `(` in parameter list")?;
    let inner = &s[open + 1..inner_end];
    let mut sig = String::new();
    for seg in split_top_level(inner) {
        let seg = seg.trim();
        if seg.is_empty() {
            continue;
        }
        if seg.starts_with("...") {
            return Err(format!("rest parameter is not supported: `{seg}`"));
        }
        // name?: Type  /  name: Type  /  name = default
        let (head, ty) = match seg.split_once(':') {
            Some((h, t)) => (h, Some(t.trim())),
            None => (seg, None),
        };
        let name = head.split('=').next().unwrap_or("").trim().trim_end_matches('?').trim();
        let Some(ty) = ty else {
            return Err(format!("parameter `{name}` has no type annotation"));
        };
        let ty = ty.split('=').next().unwrap_or(ty).trim();
        let c = map_param_type(ty)
            .ok_or_else(|| format!("parameter `{name}: {ty}` is not one of s/y/n/b/z"))?;
        sig.push(c);
    }
    Ok((sig, inner_end + 1))
}

fn split_top_level(s: &str) -> Vec<&str> {
    let b = s.as_bytes();
    let mut depth = 0i32;
    let mut start = 0usize;
    let mut out = Vec::new();
    for i in 0..b.len() {
        match b[i] {
            b'(' | b'[' | b'{' | b'<' => depth += 1,
            b')' | b']' | b'}' | b'>' => depth -= 1,
            b',' if depth == 0 => {
                out.push(&s[start..i]);
                start = i + 1;
            }
            _ => {}
        }
    }
    out.push(&s[start..]);
    out
}

/// `)` 之后：`: Type`（到 `{` / `=>` 为止），没有注解返回空串
fn parse_ret_after_parens(s: &str, i: usize) -> (String, usize) {
    let b = s.as_bytes();
    let mut j = skip_ws(b, i);
    if b.get(j) != Some(&b':') {
        return (String::new(), j);
    }
    j = skip_ws(b, j + 1);
    let start = j;
    let mut depth = 0i32;
    while j < b.len() {
        let c = b[j];
        if depth == 0 && (c == b'{' || c == b';') {
            break;
        }
        if depth == 0 && c == b'=' && b.get(j + 1) == Some(&b'>') {
            break;
        }
        match c {
            b'<' | b'(' | b'[' | b'{' => depth += 1,
            b'>' | b')' | b']' | b'}' => {
                if depth == 0 {
                    break;
                }
                depth -= 1;
            }
            _ => {}
        }
        j += 1;
    }
    (s[start..j].trim().to_string(), j)
}

fn map_param_type(t: &str) -> Option<char> {
    match simplify(t).as_str() {
        "string" | "String" => Some('s'),
        "number" | "Number" => Some('n'),
        "boolean" | "Boolean" => Some('b'),
        "null" | "undefined" => Some('z'),
        "Uint8Array" | "Buffer" | "ArrayBuffer" | "ArrayBufferLike" | "ArrayBufferView" => {
            Some('y')
        }
        _ => None,
    }
}

/// 返回 `(rkind 字符, 是否字节)`；空注解视为 `j`
/// (协议返回码, 是否需要 RawBytes 包装, 是否返回 Promise)
fn map_ret(t: &str, _file: &str, _line: usize) -> Result<(String, bool, bool), String> {
    if t.trim().is_empty() {
        return Ok(("j".to_string(), false, false));
    }
    let s = simplify(t);
    let was_promise = s.starts_with("Promise<");
    let inner = s
        .strip_prefix("Promise<")
        .and_then(|x| x.strip_suffix('>'))
        .unwrap_or(&s[..])
        .trim()
        .to_string();
    let (code, bytes) = match inner.as_str() {
        "void" | "null" | "undefined" => ("v".to_string(), false),
        "string" | "String" => ("s".to_string(), false),
        "number" | "Number" | "boolean" | "Boolean" => ("j".to_string(), false),
        "Uint8Array" | "Buffer" | "ArrayBuffer" | "ArrayBufferLike" | "ArrayBufferView" => {
            ("b".to_string(), true)
        }
        _ => ("j".to_string(), false),
    };
    Ok((code, bytes, was_promise))
}

/// 去空白、去 `readonly`、把 `A | B` 里的 null/undefined 消掉
fn simplify(t: &str) -> String {
    let no_ws: String = t.chars().filter(|c| !c.is_whitespace()).collect();
    if no_ws.contains('|') {
        let parts: Vec<&str> = no_ws
            .split('|')
            .filter(|p| *p != "null" && *p != "undefined")
            .collect();
        if parts.len() == 1 {
            return parts[0].to_string();
        }
    }
    no_ws
}

/// 把注释、字符串、模板字符串内容替换成空格（保留换行与长度）
fn strip_comments_and_strings(src: &str) -> String {
    let b = src.as_bytes();
    let mut out = vec![b' '; b.len()];
    let mut i = 0usize;
    while i < b.len() {
        match b[i] {
            b'/' if i + 1 < b.len() && b[i + 1] == b'/' => {
                while i < b.len() && b[i] != b'\n' {
                    i += 1;
                }
            }
            b'/' if i + 1 < b.len() && b[i + 1] == b'*' => {
                i += 2;
                while i + 1 < b.len() && !(b[i] == b'*' && b[i + 1] == b'/') {
                    if b[i] == b'\n' {
                        out[i] = b'\n';
                    }
                    i += 1;
                }
                i = (i + 2).min(b.len());
            }
            q @ (b'"' | b'\'' | b'`') => {
                out[i] = q;
                i += 1;
                while i < b.len() {
                    if b[i] == b'\\' {
                        i += 2;
                        continue;
                    }
                    if b[i] == q {
                        out[i] = q;
                        i += 1;
                        break;
                    }
                    if b[i] == b'\n' {
                        out[i] = b'\n';
                    }
                    i += 1;
                }
            }
            c => {
                out[i] = c;
                if c == b'\n' {
                    out[i] = b'\n';
                }
                i += 1;
            }
        }
    }
    String::from_utf8_lossy(&out).into_owned()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn scans_fn_and_arrow() {
        let src = r#"
// export function nope(a: number): number { return a }
export function add(a: number, b: number): number { return a + b }
export async function upper(s: string): Promise<string> { return s.toUpperCase(); }
export const mul = (a: number, b: number): number => a * b;
export const slow = async (ms: number): Promise<void> => { await Bun.sleep(ms); };
export const blob = (b: Uint8Array): Uint8Array => b;
const internal = (a: number) => a;
export const CONFIG = { a: 1 };
"#;
        let got = scan_source(src, "t.ts").unwrap();
        let names: Vec<_> = got
            .iter()
            .map(|f| (f.name.clone(), f.params.clone(), f.ret.clone()))
            .collect();
        assert_eq!(
            names,
            vec![
                ("add".into(), "nn".into(), "j".into()),
                ("upper".into(), "s".into(), "s".into()),
                ("mul".into(), "nn".into(), "j".into()),
                ("slow".into(), "n".into(), "v".into()),
                ("blob".into(), "y".into(), "b".into()),
            ]
        );
    }

    #[test]
    fn rejects_untyped_param() {
        let e = scan_source("export function f(a) { return a }", "t.ts").unwrap_err();
        assert!(e.msg.contains("no type annotation"), "{e}");
    }
}
