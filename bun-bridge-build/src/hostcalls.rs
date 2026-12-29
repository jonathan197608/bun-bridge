//! Host-call detection: a bare call in the child's sources that is neither a JS/Bun built-in nor
//! bound anywhere in the file must be implemented by the Rust host. Resolution is done on the AST
//! plus the semantic scopes, so shadowing, hoisting and block scopes need no heuristics.
//!
//! `declare const f` / `declare function f` are types only (no runtime value), so those names stay
//! host calls even though the binder gives them a symbol.
//!
//! Awaiting is not the business code's problem: [`crate::awaitify`] makes every function on a call
//! path async and inserts the `await`s, so a source may call a host function as if it were sync.

use std::collections::HashSet;
use std::path::Path;

use oxc_allocator::Allocator;
use oxc_ast::ast::*;
use oxc_ast_visit::{walk, Visit};
use oxc_semantic::{ReferenceId, SemanticBuilder, SymbolId};

use crate::ast;

/// JS / Bun / web globals: calling them is not a host call. Members (`x.trim()`) never reach here.
const BUILTINS: &[&str] = &[
    // language
    "AggregateError", "Array", "ArrayBuffer", "AsyncDisposableStack", "Atomics", "BigInt",
    "BigInt64Array", "BigUint64Array", "Boolean", "DataView", "Date", "DisposableStack", "Error",
    "EvalError", "FinalizationRegistry", "Float16Array", "Float32Array", "Float64Array",
    "Function", "Infinity", "Int16Array", "Int32Array", "Int8Array", "Iterator", "Intl", "JSON",
    "Map", "Math", "NaN", "Number", "Object", "Promise", "Proxy", "RangeError", "ReferenceError",
    "Reflect", "RegExp", "Set", "SharedArrayBuffer", "String", "SuppressedError", "Symbol",
    "ShadowRealm", "SyntaxError", "Temporal", "TypeError", "URIError", "Uint16Array",
    "Uint32Array", "Uint8Array", "Uint8ClampedArray", "WeakMap", "WeakRef", "WeakSet",
    "WebAssembly", "decodeURI", "decodeURIComponent", "encodeURI", "encodeURIComponent", "escape",
    "eval", "globalThis", "isFinite", "isNaN", "parseFloat", "parseInt", "structuredClone",
    "unescape", "undefined",
    // node / bun runtime
    "BuildError", "BuildMessage", "Bun", "Buffer", "Deno", "HTMLRewriter", "ResolveError",
    "ResolveMessage", "__dirname", "__filename", "assert", "async_hooks", "buffer",
    "child_process", "clearImmediate", "cluster", "constants", "dgram", "diagnostics_channel",
    "dns", "domain", "events", "exports", "ffi", "fs", "global", "http", "http2", "https",
    "inspector", "jsc", "module", "net", "os", "path", "perf_hooks", "process", "punycode",
    "querystring", "readline", "require", "sqlite", "stream", "string_decoder", "sys", "timers",
    "tls", "trace_events", "tty", "url", "util", "v8", "vm", "wasi", "worker_threads", "zlib",
    // web platform
    "AbortController", "AbortSignal", "Blob", "BroadcastChannel", "ByteLengthQueuingStrategy",
    "CloseEvent", "CompressionStream", "CountQueuingStrategy", "Crypto", "CryptoKey",
    "CustomEvent", "DOMException", "DecompressionStream", "ErrorEvent", "Event", "EventSource",
    "EventTarget", "File", "FileReader", "FormData", "Headers", "MessageChannel", "MessageEvent",
    "MessagePort", "Performance", "PerformanceEntry", "PerformanceMark", "PerformanceMeasure",
    "PerformanceObserver", "PerformanceObserverEntryList", "PerformanceResourceTiming",
    "PerformanceServerTiming", "PerformanceTiming", "ReadableByteStreamController",
    "ReadableStream", "ReadableStreamBYOBReader", "ReadableStreamBYOBRequest",
    "ReadableStreamDefaultController", "ReadableStreamDefaultReader", "Request", "Response",
    "SubtleCrypto", "TextDecoder", "TextDecoderStream", "TextEncoder", "TextEncoderStream",
    "TransformStream", "TransformStreamDefaultController", "URL", "URLPattern",
    "URLSearchParams", "WebSocket", "Worker", "WritableStream",
    "WritableStreamDefaultController", "WritableStreamDefaultWriter", "addEventListener", "atob",
    "alert", "btoa", "clearInterval", "clearTimeout", "confirm", "console", "crypto",
    "dispatchEvent", "fetch", "navigator", "onerror", "onmessage", "performance", "postMessage",
    "prompt", "queueMicrotask", "removeEventListener", "reportError", "self", "setImmediate",
    "setInterval", "setTimeout",
];

/// Is this identifier a built-in the runtime already provides?
pub(crate) fn is_builtin(name: &str) -> bool {
    BUILTINS.contains(&name)
}

/// Names called in the file whose callee is a plain identifier
#[derive(Default)]
struct Called {
    names: Vec<(String, Option<ReferenceId>)>,
}

impl<'a> Visit<'a> for Called {
    fn visit_call_expression(&mut self, e: &CallExpression<'a>) {
        if let Expression::Identifier(id) = &e.callee {
            self.names.push((id.name.to_string(), id.reference_id.get()));
        }
        walk::walk_call_expression(self, e);
    }

    fn visit_tagged_template_expression(&mut self, e: &TaggedTemplateExpression<'a>) {
        if let Expression::Identifier(id) = &e.tag {
            self.names.push((id.name.to_string(), id.reference_id.get()));
        }
        walk::walk_tagged_template_expression(self, e);
    }
}

/// Unresolved free identifiers (plus `declare` types), excluding JS/Bun/web built-ins.
/// A call to one of these is a host call; a bare value use of one fails closed in awaitify.
pub(crate) fn unresolved_names(path: &Path, src: &str) -> Result<HashSet<String>, String> {
    let alloc = Allocator::default();
    let program = ast::parse(&alloc, path, src)?;
    let sem = SemanticBuilder::new().build(&program);
    let mut names: HashSet<String> = sem
        .semantic
        .scoping()
        .root_unresolved_references()
        .keys()
        .map(|k| k.as_str().to_string())
        .collect();
    for stmt in &program.body {
        declare_names(stmt, &mut names);
    }
    names.retain(|n| !is_builtin(n));
    Ok(names)
}

/// Reference ids that resolve to host-provided names: unresolved globals plus ambient
/// `declare` bindings. A same-named parameter/local has a different symbol and is excluded.
fn host_reference_ids(path: &Path, src: &str) -> Result<HashSet<ReferenceId>, String> {
    let alloc = Allocator::default();
    let program = ast::parse(&alloc, path, src)?;
    let sem = SemanticBuilder::new().build(&program);
    let scoping = sem.semantic.scoping();
    let mut refs: HashSet<ReferenceId> = scoping
        .root_unresolved_references()
        .values()
        .flatten()
        .copied()
        .collect();
    let mut ambient = HashSet::new();
    for stmt in &program.body {
        declare_symbols(stmt, &mut ambient);
    }
    for sym in ambient {
        refs.extend(scoping.get_resolved_reference_ids(sym).iter().copied());
    }
    Ok(refs)
}

/// Top-level ambient names (`declare const/function`), which may be readonly globals rather than calls.
pub(crate) fn ambient_names(path: &Path, src: &str) -> Result<HashSet<String>, String> {
    let alloc = Allocator::default();
    let program = ast::parse(&alloc, path, src)?;
    let mut names = HashSet::new();
    for stmt in &program.body {
        declare_names(stmt, &mut names);
    }
    Ok(names)
}

/// Distinct host-implemented calls used by one file, sorted.
pub fn required_host_calls(path: &Path, src: &str) -> Result<Vec<String>, String> {
    let alloc = Allocator::default();
    let program = ast::parse(&alloc, path, src)?;
    // Populate reference ids on the same AST that `Called` visits.
    let _sem = SemanticBuilder::new().build(&program);

    let mut called = Called::default();
    called.visit_program(&program);
    let hosty = unresolved_names(path, src)?;
    let host_refs = host_reference_ids(path, src)?;

    let mut out: Vec<String> = called
        .names
        .into_iter()
        .filter(|(name, rid)| hosty.contains(name) && rid.is_some_and(|rid| host_refs.contains(&rid)))
        .map(|(name, _)| name)
        .collect();
    out.sort();
    out.dedup();
    Ok(out)
}

fn declare_symbols(stmt: &Statement<'_>, out: &mut HashSet<SymbolId>) {
    match stmt {
        Statement::VariableDeclaration(d) if d.declare => {
            for decl in &d.declarations {
                binding_symbols(&decl.id, out);
            }
        }
        Statement::FunctionDeclaration(f) if f.declare => {
            if let Some(Some(sym)) = f.id.as_ref().map(|id| id.symbol_id.get()) {
                out.insert(sym);
            }
        }
        Statement::ExportDeclaration(e) => declare_decl_symbols(&e.declaration, out),
        Statement::ExportDefaultDeclaration(e) => {
            if let ExportDefaultDeclarationKind::FunctionDeclaration(f) = &e.declaration {
                if f.declare {
                    if let Some(Some(sym)) = f.id.as_ref().map(|id| id.symbol_id.get()) {
                        out.insert(sym);
                    }
                }
            }
        }
        _ => {}
    }
}

fn declare_decl_symbols(decl: &Declaration<'_>, out: &mut HashSet<SymbolId>) {
    match decl {
        Declaration::VariableDeclaration(d) if d.declare => {
            for d in &d.declarations {
                binding_symbols(&d.id, out);
            }
        }
        Declaration::FunctionDeclaration(f) if f.declare => {
            if let Some(Some(sym)) = f.id.as_ref().map(|id| id.symbol_id.get()) {
                out.insert(sym);
            }
        }
        _ => {}
    }
}

fn binding_symbols(p: &BindingPattern<'_>, out: &mut HashSet<SymbolId>) {
    match p {
        BindingPattern::BindingIdentifier(id) => {
            if let Some(sym) = id.symbol_id.get() {
                out.insert(sym);
            }
        }
        BindingPattern::ObjectPattern(o) => {
            for prop in &o.properties {
                binding_symbols(&prop.value, out);
            }
            if let Some(rest) = &o.rest {
                binding_symbols(&rest.argument, out);
            }
        }
        BindingPattern::ArrayPattern(a) => {
            for el in a.elements.iter().flatten() {
                binding_symbols(el, out);
            }
            if let Some(rest) = &a.rest {
                binding_symbols(&rest.argument, out);
            }
        }
        BindingPattern::AssignmentPattern(a) => binding_symbols(&a.left, out),
    }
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

    fn calls(src: &str) -> Vec<String> {
        required_host_calls(&PathBuf::from("a.ts"), src).expect("parse")
    }

    #[test]
    fn free_calls_are_host_calls() {
        let src = r#"
export function go(s: string): string {
  const t = trimHost(s);
  return notify(t);
}
"#;
        assert_eq!(calls(src), vec!["notify".to_string(), "trimHost".to_string()]);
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
    fn ambient_host_name_shadowed_by_parameter_is_not_a_host_call() {
        let src = "declare const hostFn: (s: string) => string;\n\
                    export function go(s: string): string {\n\
                      const inner = (hostFn: (s: string) => string) => hostFn(s);\n                      return inner(s);\n                    }\n";
        assert!(calls(src).is_empty(), "only the shadowed parameter call exists: {:?}", calls(src));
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
export function 跑(): number { return 记录(1); }
"#;
        assert_eq!(calls(src), vec!["记录".to_string()]);
    }

    #[test]
    fn tagged_template_is_a_host_call() {
        let src = "export function top(k: string): string { return hostTag`${k}`; }\n";
        assert_eq!(calls(src), vec!["hostTag".to_string()]);
    }

    #[test]
    fn standard_runtime_builtins_are_not_host_calls() {
        let src = r#"
export function go(buf: ArrayBuffer): number {
  const v = new DataView(buf);
  const shared = new SharedArrayBuffer(4);
  Atomics.store(new Int32Array(shared), 0, 1);
  clearImmediate(setImmediate(() => {}));
  return AggregateError.length + v.byteLength + (typeof DOMException === "function" ? 1 : 0);
}
"#;
        assert!(calls(src).is_empty(), "unexpected host calls: {:?}", calls(src));
        let names = unresolved_names(&PathBuf::from("a.ts"), src).unwrap();
        assert!(names.is_empty(), "unexpected unresolved globals: {names:?}");
    }

    #[test]
    fn remaining_bun_runtime_globals_are_not_host_calls() {
        let src = r#"
export function go(x: boolean): string {
  assert(x);
  const t = Temporal.Now.plainDateTimeISO().toString();
  const f = fs.readFileSync;
  const h = HTMLRewriter;
  const s = sqlite;
  const a = alert;
  const p = path.join("a", "b");
  const b = BuildError;
  return t + p + String(Number(!!f) + Number(!!h) + Number(!!s) + Number(!!a) + Number(!!b));
}
"#;
        assert!(calls(src).is_empty(), "unexpected host calls: {:?}", calls(src));
        let names = unresolved_names(&PathBuf::from("a.ts"), src).unwrap();
        assert!(names.is_empty(), "unexpected unresolved globals: {names:?}");
    }

    #[test]
    fn bun_web_globals_are_not_host_calls() {
        let src = r#"
export function go(url: string): number {
  const evt = new CustomEvent("ping");
  const pat = new URLPattern({ pathname: "/a/*" });
  const wasm = WebAssembly.validate(new Uint8Array([0, 97, 115, 109]));
  addEventListener("x", () => {});
  removeEventListener("x", () => {});
  dispatchEvent(evt);
  postMessage("ok");
  return Number(pat) + Number(wasm) + (typeof PerformanceObserver === "function" ? 1 : 0)
    + (typeof MessageEvent === "function" ? 1 : 0)
    + (typeof CloseEvent === "function" ? 1 : 0)
    + (typeof ErrorEvent === "function" ? 1 : 0)
    + (typeof SubtleCrypto === "function" ? 1 : 0)
    + (typeof Worker === "function" ? 1 : 0)
    + (typeof PerformanceEntry === "function" ? 1 : 0)
    + (typeof PerformanceMark === "function" ? 1 : 0)
    + (typeof PerformanceMeasure === "function" ? 1 : 0)
    + (typeof ReadableByteStreamController === "function" ? 1 : 0)
    + (typeof TransformStreamDefaultController === "function" ? 1 : 0)
    + (typeof WritableStreamDefaultWriter === "function" ? 1 : 0)
    + (typeof self === "object" ? 1 : 0);
}
"#;
        assert!(calls(src).is_empty(), "unexpected host calls: {:?}", calls(src));
        let names = unresolved_names(&PathBuf::from("a.ts"), src).unwrap();
        assert!(names.is_empty(), "unexpected unresolved globals: {names:?}");
    }
}
