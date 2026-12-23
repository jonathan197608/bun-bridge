//! Host-call detection: a bare call in the child's sources that is neither a JS/Bun built-in nor
//! bound anywhere in the file must be implemented by the Rust host. Resolution is done on the AST
//! plus the semantic scopes, so shadowing, hoisting and block scopes need no heuristics.
//!
//! `declare const f` / `declare function f` are types only (no runtime value), so those names stay
//! host calls even though the binder gives them a symbol.
//!
//! A host call is a round trip, so it always yields a `Promise`. Every use site is therefore checked
//! at build time: `await f()`, `return f()` inside an `async` function, `f().then(...)` and a bare
//! statement `f()` are fine; `const r = f()`, `if (f())`, `String(f())` are not, because the source
//! would silently work on a Promise object instead of the value.

use std::collections::HashSet;
use std::path::Path;

use oxc_allocator::Allocator;
use oxc_ast::ast::*;
use oxc_ast_visit::{walk, Visit};
use oxc_semantic::SemanticBuilder;
use oxc_syntax::scope::ScopeFlags;

use crate::ast;

/// JS / Bun / web globals: calling them is not a host call. Members (`x.trim()`) never reach here.
const BUILTINS: &[&str] = &[
    // language
    "Array", "ArrayBuffer", "BigInt", "BigInt64Array", "BigUint64Array", "Boolean", "Date",
    "Error", "EvalError", "FinalizationRegistry", "Float32Array", "Float64Array", "Function",
    "Infinity", "Int16Array", "Int32Array", "Int8Array", "Intl", "JSON", "Map", "Math", "NaN",
    "Number", "Object", "Promise", "Proxy", "RangeError", "ReferenceError", "Reflect", "RegExp",
    "Set", "String", "Symbol", "SyntaxError", "TypeError", "URIError", "Uint16Array", "Uint32Array",
    "Uint8Array", "Uint8ClampedArray", "WeakMap", "WeakRef", "WeakSet", "decodeURI",
    "decodeURIComponent", "encodeURI", "encodeURIComponent", "escape", "eval", "globalThis",
    "isFinite", "isNaN", "parseFloat", "parseInt", "structuredClone", "unescape", "undefined",
    // node / bun runtime
    "Bun", "Buffer", "Deno", "process", "require", "module", "exports", "__dirname", "__filename",
    // web platform
    "AbortController", "AbortSignal", "Blob", "CompressionStream", "Crypto", "CryptoKey",
    "DecompressionStream", "Event", "EventSource", "EventTarget", "File", "FileReader", "FormData",
    "Headers", "MessageChannel", "MessagePort", "Performance", "ReadableStream", "Request",
    "Response", "TextDecoder", "TextEncoder", "TransformStream", "URL", "URLSearchParams",
    "WebSocket", "WritableStream", "atob", "btoa", "clearInterval", "clearTimeout", "console",
    "crypto", "fetch", "performance", "queueMicrotask", "setImmediate", "setInterval", "setTimeout",
];

/// Members that consume a Promise without awaiting it first
const PROMISE_MEMBERS: &[&str] = &["then", "catch", "finally"];

/// One host call used somewhere the value is not awaited
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Misuse {
    pub name: String,
    pub line: usize,
    pub column: usize,
}

/// What one file needs from the host
#[derive(Debug, Default, Clone)]
pub struct HostCalls {
    /// Distinct names, sorted
    pub names: Vec<String>,
    /// Uses that would silently work on a Promise object, sorted by position
    pub unawaited: Vec<Misuse>,
}

impl HostCalls {
    fn names_from(all: &[CallSite], hosty: &HashSet<String>) -> Vec<String> {
        let mut v: Vec<String> = all
            .iter()
            .filter(|c| hosty.contains(&c.name) && !BUILTINS.contains(&c.name.as_str()))
            .map(|c| c.name.clone())
            .collect();
        v.sort();
        v.dedup();
        v
    }
}

#[derive(Debug, Clone)]
struct CallSite {
    name: String,
    /// Byte offset of the callee identifier: identifies the call inside the file
    start: u32,
    line: usize,
    column: usize,
}

/// Collects every bare call and marks the ones whose value is properly awaited/handled.
///
/// A call is fine when it is the operand of `await`, the argument of `return` in an `async`
/// function, the object of `.then/.catch/.finally`, or an expression statement on its own.
struct Usage<'a> {
    /// Names the host must provide (unresolved references plus `declare`d ones, minus built-ins)
    hosty: &'a HashSet<String>,
    source: &'a str,
    async_fn: Vec<bool>,
    all: Vec<CallSite>,
    allowed: HashSet<u32>,
}

impl<'a> Usage<'a> {
    fn is_host_call(&self, e: &Expression<'_>) -> Option<(String, u32)> {
        let Expression::CallExpression(c) = e else {
            return None;
        };
        let Expression::Identifier(id) = &c.callee else {
            return None;
        };
        let name = id.name.to_string();
        if self.hosty.contains(&name) && !BUILTINS.contains(&name.as_str()) {
            Some((name, id.span.start))
        } else {
            None
        }
    }

    fn allow(&mut self, e: &Expression<'_>) {
        if let Some((_, start)) = self.is_host_call(e) {
            self.allowed.insert(start);
        }
    }
}

impl<'a> Visit<'a> for Usage<'a> {
    fn visit_call_expression(&mut self, e: &CallExpression<'a>) {
        if let Expression::Identifier(id) = &e.callee {
            let name = id.name.to_string();
            if self.hosty.contains(&name) && !BUILTINS.contains(&name.as_str()) {
                let start = id.span.start;
                let before = &self.source[..start as usize];
                let line = before.matches('\n').count() + 1;
                let column = before.rsplit('\n').next().map(|s| s.chars().count() + 1).unwrap_or(1);
                self.all.push(CallSite { name, start, line, column });
            }
        }
        walk::walk_call_expression(self, e);
    }

    fn visit_expression_statement(&mut self, s: &ExpressionStatement<'a>) {
        self.allow(&s.expression);
        walk::walk_expression_statement(self, s);
    }

    fn visit_await_expression(&mut self, e: &AwaitExpression<'a>) {
        self.allow(&e.argument);
        walk::walk_await_expression(self, e);
    }

    fn visit_return_statement(&mut self, s: &ReturnStatement<'a>) {
        if self.async_fn.last().copied().unwrap_or(false) {
            if let Some(arg) = &s.argument {
                self.allow(arg);
            }
        }
        walk::walk_return_statement(self, s);
    }

    fn visit_static_member_expression(&mut self, m: &StaticMemberExpression<'a>) {
        if PROMISE_MEMBERS.contains(&m.property.name.as_str()) {
            self.allow(&m.object);
        }
        walk::walk_static_member_expression(self, m);
    }

    fn visit_function(&mut self, f: &Function<'a>, flags: ScopeFlags) {
        self.async_fn.push(f.r#async);
        walk::walk_function(self, f, flags);
        self.async_fn.pop();
    }

    fn visit_arrow_function_expression(&mut self, f: &ArrowFunctionExpression<'a>) {
        self.async_fn.push(f.r#async);
        walk::walk_arrow_function_expression(self, f);
        self.async_fn.pop();
    }
}

/// Host calls required by one file, plus every use site that forgets to await them.
pub fn required_host_calls(path: &Path, src: &str) -> Result<HostCalls, String> {
    let alloc = Allocator::default();
    let program = ast::parse(&alloc, path, src)?;

    let sem = SemanticBuilder::new().build(&program);
    let mut hosty: HashSet<String> = sem
        .semantic
        .scoping()
        .root_unresolved_references()
        .keys()
        .map(|k| k.as_str().to_string())
        .collect();
    for stmt in &program.body {
        declare_names(stmt, &mut hosty);
    }

    let mut usage = Usage {
        hosty: &hosty,
        source: src,
        async_fn: Vec::new(),
        all: Vec::new(),
        allowed: HashSet::new(),
    };
    usage.visit_program(&program);

    let names = HostCalls::names_from(&usage.all, &hosty);
    let mut unawaited: Vec<Misuse> = usage
        .all
        .iter()
        .filter(|c| !usage.allowed.contains(&c.start))
        .map(|c| Misuse {
            name: c.name.clone(),
            line: c.line,
            column: c.column,
        })
        .collect();
    unawaited.sort_by_key(|m| (m.line, m.column));
    unawaited.dedup();
    Ok(HostCalls { names, unawaited })
}

/// `declare const f` / `declare function f`: no runtime binding, so the host provides it
fn declare_names(stmt: &Statement<'_>, out: &mut HashSet<String>) {
    match stmt {
        Statement::VariableDeclaration(d) if d.declare => {
            for decl in &d.declarations {
                binding_names(&decl.id, out);
            }
        }
        Statement::FunctionDeclaration(f) if f.declare => {
            if let Some(id) = &f.id {
                out.insert(id.name.to_string());
            }
        }
        Statement::ExportDeclaration(e) => decl_names(&e.declaration, out),
        Statement::ExportDefaultDeclaration(e) => {
            if let ExportDefaultDeclarationKind::FunctionDeclaration(f) = &e.declaration {
                if f.declare {
                    if let Some(id) = &f.id {
                        out.insert(id.name.to_string());
                    }
                }
            }
        }
        _ => {}
    }
}

fn decl_names(decl: &Declaration<'_>, out: &mut HashSet<String>) {
    match decl {
        Declaration::VariableDeclaration(d) if d.declare => {
            for d in &d.declarations {
                binding_names(&d.id, out);
            }
        }
        Declaration::FunctionDeclaration(f) if f.declare => {
            if let Some(id) = &f.id {
                out.insert(id.name.to_string());
            }
        }
        _ => {}
    }
}

fn binding_names(p: &BindingPattern<'_>, out: &mut HashSet<String>) {
    match p {
        BindingPattern::BindingIdentifier(id) => {
            out.insert(id.name.to_string());
        }
        BindingPattern::ObjectPattern(o) => {
            for prop in &o.properties {
                binding_names(&prop.value, out);
            }
        }
        BindingPattern::ArrayPattern(a) => {
            for el in a.elements.iter().flatten() {
                binding_names(el, out);
            }
        }
        BindingPattern::AssignmentPattern(a) => binding_names(&a.left, out),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::path::PathBuf;

    fn analyse(src: &str) -> HostCalls {
        required_host_calls(&PathBuf::from("a.ts"), src).expect("parse")
    }

    fn calls(src: &str) -> Vec<String> {
        analyse(src).names
    }

    fn bad(src: &str) -> Vec<String> {
        analyse(src).unawaited.into_iter().map(|m| m.name).collect()
    }

    #[test]
    fn free_calls_are_host_calls() {
        let src = r#"
export async function go(s: string): Promise<string> {
  const t = await trimHost(s);
  return await notify(t);
}
"#;
        assert_eq!(calls(src), vec!["notify".to_string(), "trimHost".to_string()]);
        assert!(bad(src).is_empty(), "{:?}", bad(src));
    }

    #[test]
    fn local_functions_and_params_are_not_host_calls() {
        let src = r#"
function notify(x: string): string { return x; }
const trimHost = (x: string) => x;
export function go(s: string): string {
  const local = (v: string) => v;
  const shadow = (trimHost: (x: string) => string) => trimHost("inner");
  return notify(trimHost(local(s))) + shadow((v) => v);
}
"#;
        assert!(calls(src).is_empty(), "{:?}", calls(src));
    }

    #[test]
    fn block_scope_shadowing_is_respected() {
        let src = r#"
export function go(): number {
  {
    let hostFn = () => 1;
    hostFn();
  }
  hostFn();
  return 0;
}
"#;
        assert_eq!(calls(src), vec!["hostFn".to_string()]);
    }

    #[test]
    fn builtins_and_members_are_ignored() {
        let src = r#"
export function go(s: string): number {
  JSON.stringify(s);
  Math.max(1, 2);
  console.error(s);
  s.trim().toUpperCase();
  return parseInt(s, 10);
}
"#;
        assert!(calls(src).is_empty(), "{:?}", calls(src));
    }

    #[test]
    fn declare_keeps_it_a_host_call() {
        let src = r#"
declare const hostLog: (m: string) => Promise<string>;
export async function ping(m: string): Promise<string> {
  return await hostLog(m);
}
"#;
        assert_eq!(calls(src), vec!["hostLog".to_string()]);
    }

    #[test]
    fn exported_declare_is_a_host_call() {
        let src = r#"
export declare function hostRead(p: string): Promise<string>;
export async function go(p: string): Promise<string> {
  return await hostRead(p);
}
"#;
        assert_eq!(calls(src), vec!["hostRead".to_string()]);
    }

    #[test]
    fn cjk_names_work() {
        let src = r#"
export async function 跑(): Promise<number> { return await 记录(1); }
"#;
        assert_eq!(calls(src), vec!["记录".to_string()]);
    }

    // ---------------- await discipline ----------------

    #[test]
    fn awaited_returned_and_chained_uses_are_fine() {
        let src = r#"
export async function a(m: string): Promise<string> {
  const v = await hostLog(m);
  hostLog(m);
  hostLog(m).then(() => {}).catch(() => {});
  if (v) return await hostLog(v);
  return hostLog(v);
}
"#;
        assert!(bad(src).is_empty(), "{:?}", bad(src));
    }

    #[test]
    fn assign_without_await_is_a_misuse() {
        let src = r#"
export function a(m: string): string {
  const r = hostLog(m);
  return "x";
}
"#;
        assert_eq!(bad(src), vec!["hostLog".to_string()]);
    }

    #[test]
    fn condition_without_await_is_a_misuse() {
        let src = r#"
export function a(m: string): string {
  if (hostCheck(m)) return "y";
  return "x";
}
"#;
        assert_eq!(bad(src), vec!["hostCheck".to_string()]);
    }

    #[test]
    fn host_call_as_argument_of_another_host_call_is_a_misuse() {
        let src = r#"
export async function a(m: string): Promise<string> {
  return await hostLog(hostRead(m));
}
"#;
        // hostLog is awaited; hostRead is passed as a Promise and must be awaited too
        assert_eq!(bad(src), vec!["hostRead".to_string()]);
    }

    #[test]
    fn return_in_sync_function_is_a_misuse() {
        let src = r#"
export function a(m: string): string {
  return hostLog(m);
}
"#;
        assert_eq!(bad(src), vec!["hostLog".to_string()]);
    }

    #[test]
    fn report_has_line_and_column() {
        let src = "export function a(m: string): string {\n  const r = hostLog(m);\n  return r;\n}\n";
        let m = &analyse(src).unawaited[0];
        assert_eq!((m.name.as_str(), m.line, m.column), ("hostLog", 2, 13), "{m:?}");
    }
}
