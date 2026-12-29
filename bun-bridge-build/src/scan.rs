//! Minimal export scanner for both `.ts` and `.js`.
//!
//! It does one thing: pull name + param types + return type out of `export function` / `export const`.
//! No full parsing: the protocol accepts five scalar kinds and rejects anything else instead of guessing.
//!
//! Supported forms:
//! ```ts
//! export function add(a: number, b: number): number { ... }
//! export async function upper(s: string): Promise<string> { ... }
//! export const mul = (a: number, b: number): number => a * b;
//! export const slow = async (ms: number): Promise<void> => { ... }
//! ```
//!
//! Plain JavaScript cannot carry inline annotations (bun rejects them with TS8010), so a `.js` export
//! takes its signature from the JSDoc block right above it. Inline annotations always win.
//! ```js
//! /** @param {number} a  @param {number} b  @returns {number} */
//! export function add(a, b) { return a + b }
//! ```

use std::fmt;

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct FnSig {
    /// Wire method name (default `<dotted path>.<orig>`, assembled by `Build`)
    pub name: String,
    /// Exported name in the source (codegen calls `m0.<orig>`)
    pub orig: String,
    /// Source file for build-time diagnostics; empty while scanning
    pub name_src: String,
    /// One char per parameter: `s` string / `y` bytes / `n` number / `b` bool / `z` null
    pub params: String,
    /// Return kind: `s` / `j` / `b` / `v`
    pub ret: String,
    /// A `y` return means codegen wraps it in `RawBytes`
    pub ret_bytes: bool,
    /// The target is async (or annotated `Promise<T>`), so the wrapper must await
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

/// Scan every bridgeable export in one file.
pub fn scan_file(path: &std::path::Path) -> Result<Vec<FnSig>, ScanError> {
    let src = std::fs::read_to_string(path).map_err(|e| ScanError {
        file: path.display().to_string(),
        line: 0,
        msg: e.to_string(),
    })?;
    scan_source(&src, &path.display().to_string())
}

/// Scan source text (`file` is only used for diagnostics).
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
            // function* generators are unsupported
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
            let doc = jsdoc_before(src, pos);
            let (params, after_params) = parse_params(&clean, j, &doc).map_err(|m| {
                err(file, line_of(src, j), m)
            })?;
            let (ret_txt, after_ret) = parse_ret_after_parens(&clean, after_params);
            // TypeScript overload declarations end with `;` and have no runtime body. Only the
            // implementation is a bridge method; registering the overloads would duplicate the name.
            if clean[after_ret..].trim_start().starts_with(';') {
                i = after_ret;
                continue;
            }
            let ret_txt = if ret_txt.is_empty() {
                doc.ret.clone().unwrap_or_default()
            } else {
                ret_txt
            };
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
                continue; // a constant, not a function
            }
            j = skip_ws(bytes, j + 1);
            let mut fn_async = false;
            if starts_with_kw(&clean, j, "async") {
                fn_async = true;
                j = skip_ws(bytes, j + 5);
            }
            // `export const f = ((k: string): string => ...)` / `= (function named(...) { ... })`
            j = unwrap_wrapping_parens(&clean, j);
            let mut is_fn_expr = false;
            if starts_with_kw(&clean, j, "function") {
                if bytes.get(skip_ws(bytes, j + 8)) == Some(&b'*') {
                    return Err(err(file, line_of(src, j), "generator functions are not supported"));
                }
                j = skip_ws(bytes, j + 8);
                // A function expression's optional name is a self-binding, not the exported name.
                if let Some((_, after)) = read_ident(&clean, j) {
                    j = skip_ws(bytes, after);
                }
                is_fn_expr = true;
            }
            if bytes.get(j) != Some(&b'(') {
                continue; // object or literal
            }
            let doc = jsdoc_before(src, pos);
            let (params, after_params) = parse_params(&clean, j, &doc).map_err(|m| {
                err(file, line_of(src, j), m)
            })?;
            let (ret_txt, after_ret) = parse_ret_after_parens(&clean, after_params);
            let tail = clean[after_ret..].trim_start();
            if is_fn_expr {
                if !tail.starts_with('{') {
                    return Err(err(file, line_of(src, after_ret), "expected `{` after function expression signature"));
                }
            } else if !tail.starts_with("=>") && !tail.starts_with('{') {
                continue;
            }
            let ret_txt = if ret_txt.is_empty() {
                doc.ret.clone().unwrap_or_default()
            } else {
                ret_txt
            };
            let ret = map_ret(&ret_txt, file, line_of(src, after_ret))
                .map_err(|m| err(file, line_of(src, j), m))?;
            out.push(FnSig {
                name: name.clone(),
                orig: name,
                name_src: String::new(),
                params,
                ret: ret.0,
                ret_bytes: ret.1,
                is_async: fn_async || ret.2,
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
    let mut i = from.min(b.len());
    // Byte-wise scan: `from` may land inside a multi-byte UTF-8 character, so never slice `s` here.
    while i + 6 <= b.len() {
        if &b[i..i + 6] == b"export" {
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

/// Index of the `)` matching the `(` at `start`, or None if unbalanced.
fn matching_paren(s: &str, start: usize) -> Option<usize> {
    let b = s.as_bytes();
    if b.get(start) != Some(&b'(') {
        return None;
    }
    let mut depth = 0usize;
    for (i, &c) in b.iter().enumerate().skip(start) {
        match c {
            b'(' => depth += 1,
            b')' => {
                depth -= 1;
                if depth == 0 {
                    return Some(i);
                }
            }
            _ => {}
        }
    }
    None
}

/// Strip wrapping parentheses around a function expression, without consuming the parameter list.
/// A leading `(` is a wrapper only when its contents start with `(` or `function` (optionally `async`).
fn unwrap_wrapping_parens(s: &str, mut i: usize) -> usize {
    let b = s.as_bytes();
    while b.get(i) == Some(&b'(') {
        let Some(close) = matching_paren(s, i) else {
            break;
        };
        let inner = s[i + 1..close].trim_start();
        let inner = inner
            .strip_prefix("async")
            .map(|rest| rest.trim_start())
            .unwrap_or(inner);
        if inner.starts_with('(') || inner.starts_with("function") {
            i = skip_ws(b, i + 1);
        } else {
            break;
        }
    }
    i
}

fn starts_with_kw(s: &str, i: usize, kw: &str) -> bool {
    let b = s.as_bytes();
    if i >= b.len() || !b[i..].starts_with(kw.as_bytes()) {
        return false;
    }
    let end = i + kw.len();
    end >= b.len() || !is_ident_byte(b[end])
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

/// Signature harvested from a JSDoc block (the only source of types for plain `.js`)
#[derive(Debug, Default, Clone)]
pub struct JsDoc {
    params: Vec<(String, String)>,
    ret: Option<String>,
}

impl JsDoc {
    fn param(&self, name: &str) -> Option<&str> {
        self.params
            .iter()
            .find(|(n, _)| n == name)
            .map(|(_, t)| t.as_str())
    }

    pub fn is_empty(&self) -> bool {
        self.params.is_empty() && self.ret.is_none()
    }
}

/// Parse the JSDoc block that immediately precedes `pos` (only whitespace in between).
fn jsdoc_before(src: &str, pos: usize) -> JsDoc {
    let b = src.as_bytes();
    let mut i = pos;
    while i > 0 && (b[i - 1] as char).is_whitespace() {
        i -= 1;
    }
    if i < 2 || b[i - 1] != b'/' || b[i - 2] != b'*' {
        return JsDoc::default();
    }
    let Some(start) = src[..i].rfind("/**") else {
        return JsDoc::default();
    };
    // `/**/` is a valid empty block comment whose opening `/**` overlaps its closing `*/`;
    // `start + 3 > i - 2` in that case, so never slice an inverted byte range.
    let Some(body) = src.get(start + 3..i - 2) else {
        return JsDoc::default();
    };
    // A `*/` inside means the nearest block is a different comment, so there is no doc for this export
    if body.contains("*/") {
        return JsDoc::default();
    }
    parse_jsdoc(body)
}

fn parse_jsdoc(body: &str) -> JsDoc {
    // Flatten the block: drop the leading `*` of every line, then split on tag starts so that
    // several tags on one line (`/** @param {string} s @returns {string} */`) are all seen
    let mut flat = String::with_capacity(body.len());
    for raw in body.lines() {
        flat.push_str(raw.trim().trim_start_matches('*'));
        flat.push('\n');
    }
    let b = flat.as_bytes();
    let mut starts: Vec<usize> = Vec::new();
    for (i, c) in flat.char_indices() {
        if c == '@' && (i == 0 || !is_ident_byte(b[i - 1])) {
            starts.push(i);
        }
    }

    let mut doc = JsDoc::default();
    for (k, &s) in starts.iter().enumerate() {
        let e = starts.get(k + 1).copied().unwrap_or(flat.len());
        let tag = flat[s..e].trim_end();
        if let Some(rest) = tag.strip_prefix("@param") {
            // @param {Type} name / [name] / [name=default]
            let Some((ty, after)) = brace(rest.trim()) else {
                continue;
            };
            let name = after.split_whitespace().next().unwrap_or("");
            let name = name.trim_start_matches('[').trim_end_matches(']');
            let name = name.split('=').next().unwrap_or("").trim();
            if !name.is_empty() {
                doc.params
                    .push((name.to_string(), ty.trim_start_matches('?').to_string()));
            }
        } else if doc.ret.is_none()
            && (tag.starts_with("@returns") || tag.starts_with("@return"))
        {
            let rest = tag
                .strip_prefix("@returns")
                .or_else(|| tag.strip_prefix("@return"))
                .unwrap_or("");
            if let Some((ty, _)) = brace(rest.trim()) {
                doc.ret = Some(ty.trim_start_matches('?').to_string());
            }
        }
    }
    doc
}

/// Read a balanced `{...}` at the start of `s`
fn brace(s: &str) -> Option<(&str, &str)> {
    let s = s.strip_prefix('{')?;
    let mut depth = 1usize;
    for (i, c) in s.char_indices() {
        match c {
            '{' => depth += 1,
            '}' => {
                depth -= 1;
                if depth == 0 {
                    return Some((&s[..i], &s[i + 1..]));
                }
            }
            _ => {}
        }
    }
    None
}

/// Match from `(`, returning (param signature, index right after the closing paren)
fn parse_params(s: &str, open: usize, doc: &JsDoc) -> Result<(String, usize), String> {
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
        // Inline annotation first; plain JS falls back to the JSDoc block above the export
        let ty = match ty {
            Some(t) => t.split('=').next().unwrap_or(t).trim().to_string(),
            None => match doc.param(name) {
                Some(t) => t.split('=').next().unwrap_or(t).trim().to_string(),
                None => {
                    return Err(format!(
                        "parameter `{name}` has no type annotation (plain JS needs `@param {{Type}} {name}` in the JSDoc above the export)"
                    ))
                }
            },
        };
        let ty = ty.trim_start_matches('?');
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

/// After `)`: `: Type` up to `{` or `=>`; no annotation yields an empty string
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

/// Returns (rkind char, needs RawBytes wrapping, returns a Promise).
/// An empty annotation or `any`/`unknown` counts as `j` (a JSON value); anything else is rejected at build time.
fn map_ret(t: &str, file: &str, line: usize) -> Result<(String, bool, bool), String> {
    if t.trim().is_empty() {
        return Ok(("j".to_string(), false, false));
    }
    let s = simplify(t);
    let was_promise = s.starts_with("Promise<");
    let inner_raw = s
        .strip_prefix("Promise<")
        .and_then(|x| x.strip_suffix('>'))
        .unwrap_or(&s[..]);
    // Simplify again after unwrapping Promise<T>, e.g. Promise<Uint8Array | undefined> -> Uint8Array
    let inner = simplify(inner_raw);
    let (code, bytes) = match inner.as_str() {
        "void" | "null" | "undefined" => ("v".to_string(), false),
        "string" | "String" => ("s".to_string(), false),
        "number" | "Number" | "boolean" | "Boolean" | "any" | "unknown" => {
            ("j".to_string(), false)
        }
        "Uint8Array" | "Buffer" | "ArrayBuffer" | "ArrayBufferLike" | "ArrayBufferView" => {
            ("b".to_string(), true)
        }
        _ => {
            return Err(format!(
                "{file}:{line}: unsupported return type `{t}`; JSON.stringify it and declare `string`, or declare `any`/`unknown` for a JSON value"
            ))
        }
    };
    Ok((code, bytes, was_promise))
}

/// Trim whitespace, drop `readonly`, strip null/undefined out of `A | B`, drop a leading `?` (Closure nullable)
fn simplify(t: &str) -> String {
    let no_ws: String = t.chars().filter(|c| !c.is_whitespace()).collect();
    let no_ws = no_ws.trim_start_matches('?').to_string();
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

/// Whether a `/` at this point starts a regex literal rather than division.
/// A `/` right after a token that can end an expression is division; after an operator,
/// opening bracket, statement keyword or statement boundary it starts a regex.
fn can_start_regex(b: &[u8], at: usize, last: u8, last2: u8) -> bool {
    if last.is_ascii_alphanumeric() || matches!(last, b'_' | b'$') {
        let mut s = at;
        while s > 0 && (b[s - 1].is_ascii_alphanumeric() || matches!(b[s - 1], b'_' | b'$')) {
            s -= 1;
        }
        let word = &b[s..at];
        let is_prop = s > 0 && b[s - 1] == b'.';
        return !is_prop
            && matches!(
                word,
                b"return"
                    | b"throw"
                    | b"case"
                    | b"typeof"
                    | b"void"
                    | b"delete"
                    | b"in"
                    | b"of"
                    | b"instanceof"
                    | b"new"
                    | b"yield"
                    | b"await"
                    | b"else"
                    | b"do"
            );
    }
    !(matches!(last, b')' | b']' | b'"' | b'\'' | b'`')
        || (last == b'+' && last2 == b'+')
        || (last == b'-' && last2 == b'-'))
}

/// End offset (including flags) of the regex literal starting at `/`, or None if unclosed.
fn regex_end(b: &[u8], start: usize) -> Option<usize> {
    let mut i = start + 1;
    let mut in_class = false;
    while i < b.len() {
        match b[i] {
            b'\\' => i = (i + 2).min(b.len()),
            b'\n' => return None,
            b'[' => {
                in_class = true;
                i += 1;
            }
            b']' => {
                in_class = false;
                i += 1;
            }
            b'/' if !in_class => {
                let mut j = i + 1;
                while j < b.len() && b[j].is_ascii_alphabetic() {
                    j += 1;
                }
                return Some(j);
            }
            _ => i += 1,
        }
    }
    None
}

/// Does `(` at `open` follow a control-flow keyword (`if`, `while`, `for`, `switch`, `catch`, `with`)?
/// A `)` closing such a header leaves the parser at a statement boundary, where `/` starts a regex
/// literal rather than division (`if (x) /export function ghost(){} /.test(x)` must not leak exports).
fn control_keyword_before(b: &[u8], open: usize) -> bool {
    let mut end = open;
    while end > 0 && b[end - 1].is_ascii_whitespace() {
        end -= 1;
    }
    for kw in [&b"if"[..], b"while", b"for", b"switch", b"catch", b"with"] {
        if end >= kw.len() && &b[end - kw.len()..end] == kw {
            let before = end - kw.len();
            if before == 0 || !is_ident_byte(b[before - 1]) {
                return true;
            }
        }
    }
    false
}

/// Blank out comments, strings, template literals and regex literals (keeping length and newlines).
/// Template interpolations (`${...}`) are scanned as code, so nested backticks cannot end the outer
/// literal early and leak string content into the export scanner.
pub(crate) fn strip_comments_and_strings(src: &str) -> String {
    let b = src.as_bytes();
    let mut out = vec![b' '; b.len()];
    let mut i = 0usize;
    let mut last = b';'; // statement boundary: a leading `/` can start a regex
    let mut last2 = b' ';
    let mut brace_depth = 0usize;
    // Whether each open `(` closes a control-flow header (statement boundary) or an expression.
    let mut paren_control: Vec<bool> = Vec::new();
    // Brace depth before each active `${`; returning to that depth resumes template text.
    let mut template_braces: Vec<usize> = Vec::new();
    let mut in_template = false;
    while i < b.len() {
        if in_template {
            match b[i] {
                b'\\' => {
                    if i + 1 < b.len() && b[i + 1] == b'\n' {
                        out[i + 1] = b'\n';
                    }
                    i = (i + 2).min(b.len());
                }
                b'`' => {
                    out[i] = b'`';
                    in_template = false;
                    last2 = last;
                    last = b'`';
                    i += 1;
                }
                b'$' if b.get(i + 1) == Some(&b'{') => {
                    template_braces.push(brace_depth);
                    brace_depth += 1;
                    in_template = false;
                    last2 = last;
                    last = b'{';
                    i += 2;
                }
                b'\n' => {
                    out[i] = b'\n';
                    i += 1;
                }
                _ => i += 1,
            }
            continue;
        }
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
            b'/' if can_start_regex(b, i, last, last2) => {
                if let Some(end) = regex_end(b, i) {
                    for k in i..end {
                        if b[k] != b'\n' {
                            out[k] = b' ';
                        }
                    }
                    i = end;
                    last2 = last;
                    last = b'/';
                    continue;
                }
                out[i] = b'/';
                last2 = last;
                last = b'/';
                i += 1;
            }
            q @ (b'"' | b'\'') => {
                out[i] = q;
                i += 1;
                while i < b.len() {
                    if b[i] == b'\\' {
                        if i + 1 < b.len() && b[i + 1] == b'\n' {
                            out[i + 1] = b'\n';
                        }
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
                last2 = last;
                last = q;
            }
            b'`' => {
                out[i] = b'`';
                in_template = true;
                last2 = last;
                last = b'`';
                i += 1;
            }
            b'(' => {
                out[i] = b'(';
                paren_control.push(control_keyword_before(b, i));
                last2 = last;
                last = b'(';
                i += 1;
            }
            b')' => {
                out[i] = b')';
                let control = paren_control.pop().unwrap_or(false);
                last2 = last;
                // A control-flow header's `)` is followed by a statement, not an operand.
                last = if control { b';' } else { b')' };
                i += 1;
            }
            b'{' => {
                out[i] = b'{';
                brace_depth += 1;
                last2 = last;
                last = b'{';
                i += 1;
            }
            b'}' => {
                out[i] = b'}';
                brace_depth = brace_depth.saturating_sub(1);
                if template_braces.last() == Some(&brace_depth) {
                    template_braces.pop();
                    in_template = true;
                }
                last2 = last;
                last = b'}';
                i += 1;
            }
            c => {
                out[i] = c;
                if !c.is_ascii_whitespace() {
                    last2 = last;
                    last = c;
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
    fn scans_function_expressions_and_parenthesized_arrows() {
        let src = r#"
export const readHost = function named(k: string): string { return k; };
export const asyncExpr = async function (k: string): Promise<string> { return k; };
export const parenArrow = ((k: string): string => k);
export const parenExpr = (function (k: string): string { return k; });
export const normal = (k: string): string => k;
"#;
        let got = scan_source(src, "t.ts").unwrap();
        let sigs: Vec<_> = got.iter().map(|f| (f.name.as_str(), f.params.as_str(), f.ret.as_str(), f.is_async)).collect();
        assert_eq!(
            sigs,
            vec![
                ("readHost", "s", "s", false),
                ("asyncExpr", "s", "s", true),
                ("parenArrow", "s", "s", false),
                ("parenExpr", "s", "s", false),
                ("normal", "s", "s", false),
            ]
        );
    }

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
    fn overload_signatures_do_not_shadow_the_implementation() {
        let src = r#"
export function render(value: string): string;
export function render(value: number): number;
export function render(value: string): string {
  return value;
}
"#;
        let got = scan_source(src, "overload.ts").unwrap();
        assert_eq!(got.len(), 1, "only the implementation is a bridge method: {got:?}");
        assert_eq!(got[0].name, "render");
    }

    #[test]
    fn rejects_untyped_param() {
        let e = scan_source("export function f(a) { return a }", "t.ts").unwrap_err();
        assert!(e.msg.contains("no type annotation"), "{e}");
        assert!(e.msg.contains("JSDoc"), "{e}");
    }

    #[test]
    fn jsdoc_signature_for_plain_js() {
        let src = r#"
/** Add two numbers.
 * @param {number} a
 * @param {number} b
 * @returns {number}
 */
export function add(a, b) { return a + b }

/**
 * @param {string} s
 * @returns {Promise<string>}
 */
export async function upper(s) { return s.toUpperCase() }

/**
 * @param {Uint8Array} blob
 * @returns {Uint8Array}
 */
export const bytes = (blob) => blob;

/**
 * @param {string} s
 * @param {number} [n=1]
 * @param {boolean} flag
 * @returns {string|undefined}
 */
export const mix = (s, n = 1, flag) => s.repeat(n) + flag;

/** @returns {void} */
export function ping() {}
"#;
        let got = scan_source(src, "api.js").unwrap();
        let names: Vec<_> = got
            .iter()
            .map(|f| (f.name.clone(), f.params.clone(), f.ret.clone(), f.is_async))
            .collect();
        assert_eq!(
            names,
            vec![
                ("add".into(), "nn".into(), "j".into(), false),
                ("upper".into(), "s".into(), "s".into(), true),
                ("bytes".into(), "y".into(), "b".into(), false),
                ("mix".into(), "snb".into(), "s".into(), false),
                ("ping".into(), "".into(), "v".into(), false),
            ]
        );
    }

    #[test]
    fn inline_annotation_wins_over_jsdoc() {
        let src = r#"
/** @param {string} a @returns {string} */
export function f(a: number): number { return a }
"#;
        let got = scan_source(src, "t.ts").unwrap();
        assert_eq!(got[0].params, "n");
        assert_eq!(got[0].ret, "j");
    }

    #[test]
    fn jsdoc_from_a_far_block_is_ignored() {
        // Two exports, one doc: the second must not inherit the first one's types
        let src = r#"
/** @param {number} a @returns {number} */
export function one(a) { return a }
export function two(b) { return b }
"#;
        let e = scan_source(src, "api.js").unwrap_err();
        assert!(e.msg.contains("`b`"), "{e}");
    }

    #[test]
    fn jsdoc_nullable_and_closure_syntax() {
        let src = r#"
/**
 * @param {?string} s
 * @param {ArrayBufferLike} buf
 * @returns {Promise<Uint8Array>}
 */
export const f = async (s, buf) => buf;
"#;
        let got = scan_source(src, "api.js").unwrap();
        assert_eq!(got[0].params, "sy");
        assert_eq!(got[0].ret, "b");
        assert!(got[0].is_async);
    }

    #[test]
    fn utf8_identifiers_do_not_panic() {
        let src = "export function f(a: number): number { const 中文 = a; return 中文; }\nexport function 求和(a: number, b: number): number { return a + b; }\n";
        let got = scan_source(src, "t.ts").unwrap();
        assert_eq!(got.len(), 2);
        assert_eq!(got[0].name, "f");
        assert_eq!(got[1].name, "求和");
        assert_eq!(got[1].params, "nn");
        assert_eq!(got[1].ret, "j"); // number returns are boxed as JSON (`j`)
    }

    #[test]
    fn find_export_accepts_non_char_boundary_offset() {
        let s = "中文 export function f() {}";
        let off = "中".len() + 1; // inside '文'
        assert_eq!(find_export(s, off), Some("中文 ".len()));
    }

    #[test]
    fn regex_literals_do_not_fake_exports_and_division_survives() {
        let src = r#"
const re = /export function ghost(a: number)/g;
const re2 = /[/]export function phantom(a: number)/;
export function real(a: number): number { return a / 2 / 3; }
"#;
        let got = scan_source(src, "t.ts").unwrap();
        assert_eq!(got.len(), 1);
        assert_eq!(got[0].name, "real");
        let clean = strip_comments_and_strings(src);
        assert_eq!(clean.len(), src.len());
        assert!(clean.contains("a / 2 / 3"), "{clean}");
        assert!(!clean.contains("export function ghost"), "{clean}");
    }

    #[test]
    fn return_type_fail_close_and_promise_unwrap() {
        let ok = scan_source(
            "export function a(): Promise<Uint8Array | undefined> { return new Uint8Array(); }\nexport function b(): unknown { return 1; }\n",
            "t.ts",
        )
        .unwrap();
        assert_eq!((ok[0].ret.as_str(), ok[0].ret_bytes, ok[0].is_async), ("b", true, true));
        assert_eq!(ok[1].ret, "j");

        let e = scan_source("export function c(): string[] { return []; }\n", "t.ts").unwrap_err();
        assert!(e.msg.contains("unsupported return type"), "{e}");
    }

    #[test]
    fn empty_block_comment_before_export_does_not_panic() {
        // `/**/` is legal JS: its `/**` overlaps the closing `*/`, so jsdoc_before must not slice an inverted range.
        let src = "/**/ export function f(a: number): number { return a; }\n";
        let got = scan_source(src, "t.ts").unwrap();
        assert_eq!(got.len(), 1);
        assert_eq!(got[0].name, "f");
        assert_eq!(got[0].params, "n");
    }

    #[test]
    fn nested_template_interpolation_does_not_leak_string_content() {
        let src = r#"
const t = `${`export function ghost(a: number)`}`;
const u = `x ${foo("export function phantom(a: number)", { k: "y" })} z`;
export function real(a: number): number { return a; }
"#;
        let got = scan_source(src, "t.ts").unwrap();
        assert_eq!(got.len(), 1, "{got:?}");
        assert_eq!(got[0].name, "real");
        let clean = strip_comments_and_strings(src);
        assert_eq!(clean.len(), src.len());
        assert!(!clean.contains("export function ghost"), "{clean}");
        assert!(!clean.contains("export function phantom"), "{clean}");
        assert!(clean.contains("export function real"), "{clean}");
    }

    #[test]
    fn regex_after_control_header_is_blanked() {
        let src = r#"
export function f(x: string): boolean {
  if (x) /export function ghost(): number { return 1 }/.test(x);
  while (x) /export const phantom = (a: number) => a/.test(x);
  return true;
}
"#;
        let got = scan_source(src, "t.ts").unwrap();
        let names: Vec<_> = got.iter().map(|g| g.name.as_str()).collect();
        assert_eq!(names, vec!["f"], "{got:?}");
        let clean = strip_comments_and_strings(src);
        assert_eq!(clean.len(), src.len());
        assert!(!clean.contains("ghost"), "{clean}");
        assert!(!clean.contains("phantom"), "{clean}");
    }

    #[test]
    fn division_after_call_parens_is_not_blanked() {
        let src = "export function f(n: number): number { return half(n) / 2; }\n";
        let clean = strip_comments_and_strings(src);
        assert_eq!(clean.len(), src.len());
        assert!(clean.contains("half(n) / 2"), "{clean}");
        assert_eq!(scan_source(src, "t.ts").unwrap()[0].name, "f");
    }
}
