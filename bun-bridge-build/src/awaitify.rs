//! Erase the sync/async difference for host calls.
//!
//! Business code calls a host function as if it were synchronous (`const s = hostRead(k)`), but a
//! host call is a cross-process round trip and therefore a `Promise` at runtime. This module
//! rewrites the scanned sources so that difference disappears: every function that (directly or
//! through the local call graph) reaches a host call becomes `async`, and every call on such a path
//! gets an `await`. Nothing else changes.
//!
//! The rewrite is textual and only inserts the two keywords, so comments, formatting and everything
//! else in the file survive byte for byte. It is applied to a mirror copy under `OUT_DIR`; the
//! original sources are never touched.
//!
//! Not rewritable, and therefore a build error instead of a silent wrong result:
//! - a call whose value would be used in a place where `await` is not allowed (parameter default,
//!   class field initializer, decorator);
//! - a function that cannot become async (generator, without a `function` keyword such as an object
//!   or class method, constructor, getter/setter).

use std::collections::{HashMap, HashSet};
use std::path::{Path, PathBuf};

use oxc_allocator::Allocator;
use oxc_ast::ast::*;
use oxc_ast_visit::{walk, Visit};

use oxc_span::GetSpan;
use oxc_syntax::scope::ScopeFlags;

use crate::{ast, hostcalls, imports};

#[derive(Debug, Clone)]
struct FnInfo {
    file: usize,
    /// `Function` / arrow span start: identifies the node, and doubles as the insert point
    span: u32,
    name: Option<String>,
    is_async: bool,
    is_generator: bool,
    /// Has a `function` keyword, so `async ` can be inserted in front of it
    can_async: bool,
    /// Return type annotation span (the type itself, without the colon), if any
    ret: Option<(u32, u32)>,
    needs_async: bool,
}

#[derive(Debug, Clone)]
struct CallSite {
    file: usize,
    name: String,
    /// Whole call expression span start (the key used by the await/rewrite checks)
    call_start: u32,
    /// Callee identifier start: where `await ` goes
    callee_start: u32,
    line: usize,
    column: usize,
    caller: Option<usize>,
    is_host: bool,
    target: Option<usize>,
    awaitable: bool,
    awaited: bool,
    needs_await: bool,
}

/// Rewrite result for the whole scan set
#[derive(Debug, Default)]
pub struct Plan {
    /// Rewritten sources, same order and length as the input
    pub sources: Vec<String>,
    /// Whether a file differs from its input
    pub changed: Vec<bool>,
    /// Functions that were turned async, by `(file index, name)`; the entry must await their result
    pub awakened: HashSet<(usize, String)>,
    /// Number of `await`s inserted
    pub awaits: usize,
}

struct Collector<'a> {
    file: usize,
    src: &'a str,
    host: &'a HashSet<String>,
    fns: Vec<FnInfo>,
    calls: Vec<CallSite>,
    stack: Vec<usize>,
    /// Call expressions whose value is consumed in an awaitable position
    awaitable: HashSet<u32>,
    /// Call expressions already wrapped in `await`
    awaited: HashSet<u32>,
    /// Callee identifier positions, so a plain mention can be told apart from a call
    callee_spans: HashSet<u32>,
    /// `(file, name, start, line)` for identifiers used as values (not called, not exported)
    value_uses: Vec<(usize, String, u32, usize)>,
}

impl<'a> Collector<'a> {
    fn caller(&self) -> Option<usize> {
        self.stack.last().copied()
    }

    fn allow(&mut self, e: &Expression<'a>) {
        self.awaitable.insert(e.span().start);
    }
}

impl<'a> Visit<'a> for Collector<'a> {
    fn visit_function(&mut self, f: &Function<'a>, flags: ScopeFlags) {
        let seg = &self.src[f.span.start as usize..(f.span.end as usize).min(self.src.len())];
        let idx = self.fns.len();
        self.fns.push(FnInfo {
            file: self.file,
            span: f.span.start,
            name: f.id.as_ref().map(|i| i.name.to_string()),
            is_async: f.r#async,
            is_generator: f.r#generator,
            can_async: seg.starts_with("function"),
            ret: type_span(self.src, f.return_type.as_deref()),
            needs_async: false,
        });
        self.stack.push(idx);
        walk::walk_function(self, f, flags);
        self.stack.pop();
    }

    fn visit_arrow_function_expression(&mut self, f: &ArrowFunctionExpression<'a>) {
        let idx = self.fns.len();
        self.fns.push(FnInfo {
            file: self.file,
            span: f.span.start,
            name: None,
            is_async: f.r#async,
            is_generator: false,
            can_async: true,
            ret: type_span(self.src, f.return_type.as_deref()),
            needs_async: false,
        });
        self.stack.push(idx);
        // Concise body (`=> expr`) is an expression node, not a statement: it is awaitable
        if let Some(e) = f.body.as_expression() {
            self.allow(e);
        }
        walk::walk_arrow_function_expression(self, f);
        self.stack.pop();
    }

    fn visit_call_expression(&mut self, e: &CallExpression<'a>) {
        if let Expression::Identifier(id) = &e.callee {
            let name = id.name.to_string();
            let start = e.span.start;
            let before = &self.src[..start as usize];
            let line = before.matches('\n').count() + 1;
            let column = before.rsplit('\n').next().map(|s| s.chars().count() + 1).unwrap_or(1);
            self.callee_spans.insert(id.span.start);
            self.calls.push(CallSite {
                file: self.file,
                is_host: self.host.contains(&name),
                name,
                call_start: start,
                callee_start: id.span.start,
                line,
                column,
                caller: self.caller(),
                target: None,
                awaitable: false,
                awaited: false,
                needs_await: false,
            });
        }
        // `f(await host(x))` is legal, and every host call gets its own await
        for a in &e.arguments {
            if let Some(x) = a.as_expression() {
                self.allow(x);
            }
        }
        walk::walk_call_expression(self, e);
    }

    fn visit_identifier_reference(&mut self, id: &IdentifierReference<'a>) {
        if !self.callee_spans.contains(&id.span.start) {
            let line = line_of(self.src, id.span.start);
            self.value_uses
                .push((self.file, id.name.to_string(), id.span.start, line));
        }
        walk::walk_identifier_reference(self, id);
    }

    // ---- positions where `await` is legal and the value is consumed ----
    fn visit_expression_statement(&mut self, s: &ExpressionStatement<'a>) {
        self.allow(&s.expression);
        walk::walk_expression_statement(self, s);
    }

    fn visit_await_expression(&mut self, e: &AwaitExpression<'a>) {
        self.awaited.insert(e.argument.span().start);
        walk::walk_await_expression(self, e);
    }

    fn visit_variable_declarator(&mut self, d: &VariableDeclarator<'a>) {
        if let Some(init) = &d.init {
            self.allow(init);
        }
        walk::walk_variable_declarator(self, d);
    }

    fn visit_assignment_expression(&mut self, a: &AssignmentExpression<'a>) {
        if a.operator == AssignmentOperator::Assign {
            self.allow(&a.right);
        }
        walk::walk_assignment_expression(self, a);
    }

    fn visit_return_statement(&mut self, s: &ReturnStatement<'a>) {
        if let Some(arg) = &s.argument {
            self.allow(arg);
        }
        walk::walk_return_statement(self, s);
    }

    fn visit_if_statement(&mut self, s: &IfStatement<'a>) {
        self.allow(&s.test);
        walk::walk_if_statement(self, s);
    }

    fn visit_while_statement(&mut self, s: &WhileStatement<'a>) {
        self.allow(&s.test);
        walk::walk_while_statement(self, s);
    }

    fn visit_do_while_statement(&mut self, s: &DoWhileStatement<'a>) {
        self.allow(&s.test);
        walk::walk_do_while_statement(self, s);
    }

    fn visit_for_statement(&mut self, s: &ForStatement<'a>) {
        if let Some(test) = &s.test {
            self.allow(test);
        }
        walk::walk_for_statement(self, s);
    }

    fn visit_conditional_expression(&mut self, c: &ConditionalExpression<'a>) {
        self.allow(&c.test);
        self.allow(&c.consequent);
        self.allow(&c.alternate);
        walk::walk_conditional_expression(self, c);
    }

    fn visit_binary_expression(&mut self, b: &BinaryExpression<'a>) {
        self.allow(&b.left);
        self.allow(&b.right);
        walk::walk_binary_expression(self, b);
    }

    fn visit_logical_expression(&mut self, l: &LogicalExpression<'a>) {
        self.allow(&l.left);
        self.allow(&l.right);
        walk::walk_logical_expression(self, l);
    }

    fn visit_unary_expression(&mut self, u: &UnaryExpression<'a>) {
        self.allow(&u.argument);
        walk::walk_unary_expression(self, u);
    }

    fn visit_static_member_expression(&mut self, m: &StaticMemberExpression<'a>) {
        self.allow(&m.object);
        walk::walk_static_member_expression(self, m);
    }

    fn visit_computed_member_expression(&mut self, m: &ComputedMemberExpression<'a>) {
        self.allow(&m.object);
        self.allow(&m.expression);
        walk::walk_computed_member_expression(self, m);
    }

    fn visit_array_expression(&mut self, a: &ArrayExpression<'a>) {
        for el in &a.elements {
            self.allow_el(el);
        }
        walk::walk_array_expression(self, a);
    }

    fn visit_object_property(&mut self, p: &ObjectProperty<'a>) {
        if !p.computed {
            self.allow(&p.value);
        }
        walk::walk_object_property(self, p);
    }

    fn visit_template_literal(&mut self, t: &TemplateLiteral<'a>) {
        for e in &t.expressions {
            self.allow(e);
        }
        walk::walk_template_literal(self, t);
    }

    fn visit_parenthesized_expression(&mut self, p: &ParenthesizedExpression<'a>) {
        self.allow(&p.expression);
        walk::walk_parenthesized_expression(self, p);
    }

    fn visit_spread_element(&mut self, s: &SpreadElement<'a>) {
        self.allow(&s.argument);
        walk::walk_spread_element(self, s);
    }
}

impl<'a> Collector<'a> {
    fn allow_el(&mut self, el: &ArrayExpressionElement<'a>) {
        if let Some(e) = el.as_expression() {
            self.allow(e);
        }
    }
}

/// Rewrite every file so host calls look synchronous.
pub fn plan(paths: &[PathBuf], sources: &[String]) -> Result<Plan, String> {
    let file_of: HashMap<PathBuf, usize> = paths.iter().enumerate().map(|(i, p)| (p.clone(), i)).collect();
    let mut fns: Vec<FnInfo> = Vec::new();
    let mut calls: Vec<CallSite> = Vec::new();
    let mut value_uses: Vec<(usize, String, u32, usize)> = Vec::new();

    // 1. Collect functions, calls and awaitable positions
    for (i, src) in sources.iter().enumerate() {
        let host: HashSet<String> =
            hostcalls::required_host_calls(&paths[i], src)?.into_iter().collect();
        let alloc = Allocator::default();
        let program = ast::parse(&alloc, &paths[i], src)?;
        let mut c = Collector {
            file: i,
            src,
            host: &host,
            fns: Vec::new(),
            calls: Vec::new(),
            stack: Vec::new(),
            awaitable: HashSet::new(),
            awaited: HashSet::new(),
            callee_spans: HashSet::new(),
            value_uses: Vec::new(),
        };
        c.visit_program(&program);
        let base = fns.len();
        for mut f in c.fns {
            f.needs_async = false;
            fns.push(f);
        }
        for mut s in c.calls {
            s.caller = s.caller.map(|x| x + base);
            s.awaitable = c.awaitable.contains(&s.call_start);
            s.awaited = c.awaited.contains(&s.call_start);
            calls.push(s);
        }
        value_uses.extend(c.value_uses);
    }

    // 2. Resolve call targets: local functions first, then imported ones
    let index: HashMap<(usize, u32), usize> = fns
        .iter()
        .enumerate()
        .map(|(i, f)| ((f.file, f.span), i))
        .collect();
    let mut locals: Vec<HashMap<String, u32>> = vec![HashMap::new(); sources.len()];
    let mut exports: Vec<HashMap<String, u32>> = vec![HashMap::new(); sources.len()];
    let mut imported: Vec<HashMap<String, (PathBuf, String)>> = vec![HashMap::new(); sources.len()];
    let mut export_refs: Vec<HashSet<u32>> = vec![HashSet::new(); sources.len()];

    for (i, src) in sources.iter().enumerate() {
        let alloc = Allocator::default();
        let program = ast::parse(&alloc, &paths[i], src)?;
        collect_names(
            &program,
            &paths[i],
            &mut locals[i],
            &mut exports[i],
            &mut imported[i],
            &mut export_refs[i],
        );
    }

    for s in &mut calls {
        if s.is_host {
            continue;
        }
        s.target = resolve_target(s.file, &s.name, &locals, &exports, &imported, &file_of, &index);
    }

    // 3. Propagate: a call to a function that must be async also needs `await`, which makes its own
    //    caller async, until nothing changes.
    loop {
        let mut changed = false;
        for s in &mut calls {
            let need = s.is_host || s.target.map(|t| fns[t].needs_async).unwrap_or(false);
            if need && !s.needs_await {
                s.needs_await = true;
                changed = true;
            }
        }
        for s in &calls {
            if !s.needs_await {
                continue;
            }
            if let Some(c) = s.caller {
                if !fns[c].needs_async {
                    fns[c].needs_async = true;
                    changed = true;
                }
            }
        }
        if !changed {
            break;
        }
    }

    // 4. Validate: everything must be rewritable, otherwise the source would silently be wrong
    for s in &calls {
        if s.needs_await && !s.awaited && !s.awaitable {
            return Err(format!(
                "{}:{}:{}: a host call to `{}` cannot be awaited here (parameter default, class field, decorator or another non-awaitable position); assign it to a variable inside the function body instead",
                paths[s.file].display(),
                s.line,
                s.column,
                s.name
            ));
        }
    }
    for f in &fns {
        if !f.needs_async || f.is_async {
            continue;
        }
        if f.is_generator {
            return Err(format!(
                "{}: a generator function cannot become async (needed because it reaches a host call)",
                paths[f.file].display()
            ));
        }
        if !f.can_async {
            return Err(format!(
                "{}: a method without a `function` keyword cannot be turned async automatically; add `async` to it by hand",
                paths[f.file].display()
            ));
        }
    }

    // 4b. A function that reaches a host call must be called, not passed around: a consumer
    //     (`arr.map(f)`, `setTimeout(f, 0)`, `const cb = f`) would receive a Promise.
    for (file, name, start, line) in &value_uses {
        if export_refs[*file].contains(start) {
            continue;
        }
        let is_async_fn = fns
            .iter()
            .any(|f| f.file == *file && f.needs_async && f.name.as_deref() == Some(name.as_str()));
        if is_async_fn {
            return Err(format!(
                "{}:{line}: `{name}` reaches a host call and therefore becomes async, but it is used as a value here; a consumer would get a Promise — call it at the call site instead",
                paths[*file].display()
            ));
        }
    }

    // 5. Emit: insert `async ` in front of the function and `await ` in front of the callee
    let mut out_sources = Vec::with_capacity(sources.len());
    let mut changed = Vec::with_capacity(sources.len());
    let mut awakened = HashSet::new();
    let mut awaits = 0usize;
    for (i, src) in sources.iter().enumerate() {
        let mut inserts: Vec<(u32, &str)> = Vec::new();
        for f in &fns {
            if f.file == i && f.needs_async && !f.is_async {
                inserts.push((f.span, "async "));
                // An async function must declare Promise<T>, so the annotation has to follow
                if let Some((start, end)) = f.ret {
                    inserts.push((start, "Promise<"));
                    inserts.push((end, ">"));
                }
                if let Some(n) = &f.name {
                    awakened.insert((i, n.clone()));
                }
            }
        }
        for s in &calls {
            if s.file == i && s.needs_await && !s.awaited {
                inserts.push((s.callee_start, "await "));
                awaits += 1;
            }
        }
        inserts.sort_by_key(|(p, _)| *p);
        inserts.dedup_by_key(|(p, _)| *p);
        if inserts.is_empty() {
            out_sources.push(src.clone());
            changed.push(false);
            continue;
        }
        let mut out = String::with_capacity(src.len() + inserts.len() * 6);
        let mut prev = 0usize;
        for (pos, text) in inserts {
            let p = pos as usize;
            out.push_str(&src[prev..p]);
            out.push_str(text);
            prev = p;
        }
        out.push_str(&src[prev..]);
        out_sources.push(out);
        changed.push(true);
    }

    Ok(Plan {
        sources: out_sources,
        changed,
        awakened,
        awaits,
    })
}

fn collect_names(
    program: &Program<'_>,
    path: &Path,
    locals: &mut HashMap<String, u32>,
    exports: &mut HashMap<String, u32>,
    imported: &mut HashMap<String, (PathBuf, String)>,
    export_refs: &mut HashSet<u32>,
) {
    for stmt in &program.body {
        match stmt {
            Statement::FunctionDeclaration(f) => {
                if let Some(id) = &f.id {
                    locals.insert(id.name.to_string(), f.span.start);
                }
            }
            Statement::VariableDeclaration(d) => {
                for decl in &d.declarations {
                    if let (BindingPattern::BindingIdentifier(id), Some(init)) =
                        (&decl.id, &decl.init)
                    {
                        if matches!(
                            init,
                            Expression::ArrowFunctionExpression(_) | Expression::FunctionExpression(_)
                        ) {
                            locals.insert(id.name.to_string(), init.span().start);
                        }
                    }
                }
            }
            Statement::ExportDeclaration(e) => {
                match &e.declaration {
                    Declaration::FunctionDeclaration(f) => {
                        if let Some(id) = &f.id {
                            locals.insert(id.name.to_string(), f.span.start);
                            exports.insert(id.name.to_string(), f.span.start);
                        }
                    }
                    Declaration::VariableDeclaration(d) => {
                        for decl in &d.declarations {
                            if let (BindingPattern::BindingIdentifier(id), Some(init)) =
                                (&decl.id, &decl.init)
                            {
                                if matches!(
                                    init,
                                    Expression::ArrowFunctionExpression(_)
                                        | Expression::FunctionExpression(_)
                                ) {
                                    locals.insert(id.name.to_string(), init.span().start);
                                    exports.insert(id.name.to_string(), init.span().start);
                                }
                            }
                        }
                    }
                    _ => {}
                }
            }
            Statement::ExportNamedDeclaration(e) => {
                for s in &e.specifiers {
                    let local = module_name(&s.local);
                    let exported = module_name(&s.exported);
                    // `export { f }` mentions `f` but does not consume its value
                    export_refs.insert(module_name_span(&s.local));
                    if let Some(p) = locals.get(&local).copied() {
                        exports.insert(exported, p);
                    }
                }
            }
            Statement::ImportDeclaration(d) => {
                let spec = source_of(&d.source);
                if let Some(target) = imports::resolve(path, &spec) {
                    for s in d.specifiers.iter().flatten() {
                        if let ImportDeclarationSpecifier::ImportSpecifier(i) = s {
                            imported.insert(
                                i.local.name.to_string(),
                                (target.clone(), module_name(&i.imported)),
                            );
                        }
                    }
                }
            }
            _ => {}
        }
    }
}

/// Where the return type itself starts and ends (the colon of `: T` is skipped)
fn type_span(src: &str, ann: Option<&TSTypeAnnotation<'_>>) -> Option<(u32, u32)> {
    let a = ann?;
    let s = a.span.start as usize;
    let e = (a.span.end as usize).min(src.len());
    let seg = &src[s..e];
    match seg.find(':') {
        Some(i) => {
            let after = s + i + 1;
            let rest = &src[after..e];
            let ws = rest.len() - rest.trim_start().len();
            Some(((after + ws) as u32, e as u32))
        }
        None => Some((s as u32, e as u32)),
    }
}

fn module_name_span(n: &ModuleExportName<'_>) -> u32 {
    match n {
        ModuleExportName::IdentifierName(i) => i.span.start,
        ModuleExportName::IdentifierReference(i) => i.span.start,
        ModuleExportName::StringLiteral(s) => s.span.start,
    }
}

fn line_of(src: &str, pos: u32) -> usize {
    src[..(pos as usize).min(src.len())].matches('\n').count() + 1
}

fn module_name(n: &ModuleExportName<'_>) -> String {
    match n {
        ModuleExportName::IdentifierName(i) => i.name.to_string(),
        ModuleExportName::IdentifierReference(i) => i.name.to_string(),
        ModuleExportName::StringLiteral(s) => s.value.as_str().unwrap_or_default().to_string(),
    }
}

fn source_of(s: &StringLiteral<'_>) -> String {
    s.value.as_str().unwrap_or_default().to_string()
}

fn resolve_target(
    file: usize,
    name: &str,
    locals: &[HashMap<String, u32>],
    exports: &[HashMap<String, u32>],
    imported: &[HashMap<String, (PathBuf, String)>],
    file_of: &HashMap<PathBuf, usize>,
    index: &HashMap<(usize, u32), usize>,
) -> Option<usize> {
    if let Some(pos) = locals[file].get(name) {
        return index.get(&(file, *pos)).copied();
    }
    let (target, imported_name) = imported[file].get(name)?;
    let ti = *file_of.get(target)?;
    let pos = exports[ti].get(imported_name)?;
    index.get(&(ti, *pos)).copied()
}

#[cfg(test)]
mod tests {
    use super::*;

    fn tmp(tag: &str) -> PathBuf {
        let p = std::env::temp_dir().join(format!("bb-aw-{tag}-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&p);
        std::fs::create_dir_all(&p).unwrap();
        p
    }

    fn one(dir: &Path, name: &str, src: &str) -> Plan {
        let p = dir.join(name);
        std::fs::write(&p, src).unwrap();
        let paths = vec![std::fs::canonicalize(&p).unwrap()];
        plan(&paths, &[src.to_string()]).expect("plan")
    }

    #[test]
    fn sync_host_call_gets_await_and_async() {
        let d = tmp("one");
        let src = "export function f(m: string): string {\n  return hostGet(m);\n}\n";
        let p = one(&d, "a.ts", src);
        assert!(p.changed[0]);
        assert!(p.sources[0].contains("async function f"), "{}", p.sources[0]);
        assert!(p.sources[0].contains("return await hostGet(m)"), "{}", p.sources[0]);
        assert_eq!(p.awaits, 1);
        assert!(p.awakened.contains(&(0, "f".to_string())));
        let _ = std::fs::remove_dir_all(&d);
    }

    #[test]
    fn callers_are_propagated() {
        let d = tmp("chain");
        let src = "function inner(s: string): string {\n  return hostGet(s);\n}\nexport function outer(s: string): string {\n  return inner(s) + \"!\";\n}\n";
        let p = one(&d, "a.ts", src);
        let out = &p.sources[0];
        assert!(out.contains("async function inner"), "{out}");
        assert!(out.contains("async function outer"), "{out}");
        assert!(out.contains("await hostGet(s)"), "{out}");
        assert!(out.contains("await inner(s)"), "{out}");
        let _ = std::fs::remove_dir_all(&d);
    }

    #[test]
    fn already_awaited_is_left_alone() {
        let d = tmp("already");
        let src = "export async function f(m: string): Promise<string> {\n  return await hostGet(m);\n}\n";
        let p = one(&d, "a.ts", src);
        assert!(!p.changed[0], "{}", p.sources[0]);
        assert_eq!(p.awaits, 0);
        let _ = std::fs::remove_dir_all(&d);
    }

    #[test]
    fn arrow_function_is_made_async() {
        let d = tmp("arrow");
        let src = "export const f = (m: string): string => hostGet(m);\n";
        let p = one(&d, "a.ts", src);
        assert!(p.sources[0].contains("async (m: string)"), "{}", p.sources[0]);
        assert!(p.sources[0].contains("await hostGet(m)"), "{}", p.sources[0]);
        let _ = std::fs::remove_dir_all(&d);
    }

    #[test]
    fn passing_an_async_ified_function_as_a_value_fails() {
        let d = tmp("value");
        let p = d.join("a.ts");
        let src = "function toAsync(k: string): string {\n  return hostGet(k);\n}\nexport function all(keys: string[]): string[] {\n  return keys.map(toAsync);\n}\n";
        std::fs::write(&p, src).unwrap();
        let paths = vec![std::fs::canonicalize(&p).unwrap()];
        let err = plan(&paths, &[src.to_string()]).unwrap_err();
        assert!(err.contains("used as a value"), "{err}");
        let _ = std::fs::remove_dir_all(&d);
    }

    #[test]
    fn re_export_is_not_a_value_use() {
        let d = tmp("reexport");
        let src = "function read(k: string): string {\n  return hostGet(k);\n}\nexport { read };\n";
        let p = one(&d, "a.ts", src);
        assert!(p.sources[0].contains("async function read"), "{}", p.sources[0]);
        let _ = std::fs::remove_dir_all(&d);
    }

    #[test]
    fn three_level_chain_crossing_files_is_fully_async() {
        let d = tmp("three");
        let a = d.join("a.ts");
        let b = d.join("b.ts");
        let c = d.join("c.ts");
        let sa = "export function leaf(k: string): string {\n  return hostGet(k);\n}\n";
        let sb = "import { leaf } from \"./a\";\nexport function mid(k: string): string {\n  return leaf(k);\n}\n";
        let sc = "import { mid } from \"./b\";\nexport function top(k: string): string {\n  return mid(k);\n}\n";
        std::fs::write(&a, sa).unwrap();
        std::fs::write(&b, sb).unwrap();
        std::fs::write(&c, sc).unwrap();
        let paths = vec![
            std::fs::canonicalize(&a).unwrap(),
            std::fs::canonicalize(&b).unwrap(),
            std::fs::canonicalize(&c).unwrap(),
        ];
        let p = plan(&paths, &[sa.to_string(), sb.to_string(), sc.to_string()]).expect("plan");
        assert!(p.sources[0].contains("async function leaf"), "{}", p.sources[0]);
        assert!(p.sources[1].contains("async function mid"), "{}", p.sources[1]);
        assert!(p.sources[1].contains("await leaf(k)"), "{}", p.sources[1]);
        assert!(p.sources[2].contains("async function top"), "{}", p.sources[2]);
        assert!(p.sources[2].contains("await mid(k)"), "{}", p.sources[2]);
        assert_eq!(p.awaits, 3);
        let _ = std::fs::remove_dir_all(&d);
    }

    #[test]
    fn default_parameter_is_not_rewritable() {
        let d = tmp("param");
        let p = d.join("a.ts");
        let src = "export function f(a: string = hostGet()): string {\n  return a;\n}\n";
        std::fs::write(&p, src).unwrap();
        let paths = vec![std::fs::canonicalize(&p).unwrap()];
        let err = plan(&paths, &[src.to_string()]).unwrap_err();
        assert!(err.contains("cannot be awaited here"), "{err}");
        let _ = std::fs::remove_dir_all(&d);
    }

    #[test]
    fn imported_function_carries_the_rewrite_across_files() {
        let d = tmp("cross");
        let a = d.join("a.ts");
        let b = d.join("b.ts");
        let sa = "export function readHost(k: string): string {\n  return hostGet(k);\n}\n";
        let sb = "import { readHost } from \"./a\";\nexport function useIt(k: string): string {\n  return readHost(k);\n}\n";
        std::fs::write(&a, sa).unwrap();
        std::fs::write(&b, sb).unwrap();
        let paths = vec![
            std::fs::canonicalize(&a).unwrap(),
            std::fs::canonicalize(&b).unwrap(),
        ];
        let p = plan(&paths, &[sa.to_string(), sb.to_string()]).expect("plan");
        assert!(p.sources[0].contains("async function readHost"), "{}", p.sources[0]);
        assert!(p.sources[1].contains("async function useIt"), "{}", p.sources[1]);
        assert!(p.sources[1].contains("await readHost(k)"), "{}", p.sources[1]);
        let _ = std::fs::remove_dir_all(&d);
    }
}
