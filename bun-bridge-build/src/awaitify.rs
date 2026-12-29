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
    /// Whole call expression span end: where the closing `)` goes when parenthesized
    call_end: u32,
    /// Callee start: where `await ` goes
    callee_start: u32,
    /// `await` has lower precedence than member access, so a call used as a member object needs `(await ...)`.
    paren: bool,
    line: usize,
    column: usize,
    caller: Option<usize>,
    is_host: bool,
    /// For `ns.foo()` / `default.foo()` calls: (imported binding, member name)
    member: Option<(String, String)>,
    /// For `ns[key]()` / `default[key]()` calls where `key` is not a literal: the imported binding.
    /// Resolved conservatively: if any export of that module becomes async, await the call.
    dynamic_module: Option<String>,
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
    /// Expression starts used as a member object, where an inserted `await` must be parenthesized
    need_parens: HashSet<u32>,
    /// Call expressions already wrapped in `await`
    awaited: HashSet<u32>,
    /// Callee identifier positions, so a plain mention can be told apart from a call
    callee_spans: HashSet<u32>,
    /// `(file, name, start, line)` for identifiers used as values (not called, not exported)
    value_uses: Vec<(usize, String, u32, usize)>,
    /// `(file, object, property, property_span_start, line)` for non-called member accesses
    member_uses: Vec<(usize, String, String, u32, usize)>,
    /// Lexical binding names per enclosing scope (module scope is index 0), with a flag marking
    /// bindings introduced by a function declaration or a function/arrow expression. Import
    /// bindings are intentionally excluded so passing an imported async function as a value is caught.
    scopes: Vec<HashMap<String, bool>>,
    /// Whether the binding currently being visited is initialized to a function expression.
    decl_fn: bool,
    /// Local names destructured out of a namespace import (`const { leaf } = u`), which also must
    /// be checked when used as values even though they are lexical bindings.
    ns_bound: HashSet<String>,
    /// Top-level `declare` names: readonly globals are valid value uses, while host functions still resolve as calls.
    ambient: HashSet<String>,
}

impl<'a> Collector<'a> {
    fn caller(&self) -> Option<usize> {
        self.stack.last().copied()
    }

    fn allow(&mut self, e: &Expression<'a>) {
        self.awaitable.insert(e.span().start);
    }

    /// Mark an awaitable position where bare `await` would be parsed with the wrong precedence
    /// (member access, optional chain, call/tag/constructor callee) or rejected by the grammar
    /// (`**` left operand).
    fn allow_paren(&mut self, e: &Expression<'a>) {
        self.allow(e);
        self.need_parens.insert(e.span().start);
    }

    /// A call/tagged-template used as a callee, tag or constructor needs `(await ...)`: bare
    /// `await f(x)(y)` binds `await` to the outer call and would try to invoke the Promise.
    fn allow_paren_callee(&mut self, e: &Expression<'a>) {
        let mut cur = e;
        while let Expression::ParenthesizedExpression(p) = cur {
            cur = &p.expression;
        }
        if matches!(
            cur,
            Expression::CallExpression(_)
                | Expression::TaggedTemplateExpression(_)
                | Expression::ChainExpression(_)
        ) {
            // Keep the outer span when the source already has parentheses around `cur`, so the
            // inserted parens do not double up (`new (await f())()` instead of `new ((await f()))()`).
            self.allow_paren(e);
        }
    }

    fn is_host_name(&self, name: &str) -> bool {
        // A local/parameter binding wins over an ambient host declaration with the same name.
        // Imports are deliberately absent from `scopes` and remain eligible for cross-file resolution.
        self.host.contains(name) && !self.scopes.iter().any(|scope| scope.contains_key(name))
    }
}

impl<'a> Visit<'a> for Collector<'a> {
    fn visit_function(&mut self, f: &Function<'a>, flags: ScopeFlags) {
        if f.declare {
            return;
        }
        let seg = &self.src[f.span.start as usize..(f.span.end as usize).min(self.src.len())];
        let idx = self.fns.len();
        self.fns.push(FnInfo {
            file: self.file,
            span: f.span.start,
            is_async: f.r#async,
            is_generator: f.r#generator,
            can_async: seg.starts_with("function"),
            ret: type_span(self.src, f.return_type.as_deref()),
            needs_async: false,
        });
        self.stack.push(idx);
        if let Some(id) = &f.id {
            if let Some(scope) = self.scopes.last_mut() {
                scope.insert(id.name.to_string(), true);
            }
        }
        self.scopes.push(HashMap::new());
        let prev_decl_fn = self.decl_fn;
        self.decl_fn = false;
        walk::walk_function(self, f, flags);
        self.decl_fn = prev_decl_fn;
        self.scopes.pop();
        self.stack.pop();
    }

    fn visit_arrow_function_expression(&mut self, f: &ArrowFunctionExpression<'a>) {
        let idx = self.fns.len();
        self.fns.push(FnInfo {
            file: self.file,
            span: f.span.start,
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
        self.scopes.push(HashMap::new());
        let prev_decl_fn = self.decl_fn;
        self.decl_fn = false;
        walk::walk_arrow_function_expression(self, f);
        self.decl_fn = prev_decl_fn;
        self.scopes.pop();
        self.stack.pop();
    }

    fn visit_call_expression(&mut self, e: &CallExpression<'a>) {
        // (name, callee_start, static member, dynamic module binding)
        let info: Option<(String, u32, Option<(String, String)>, Option<String>)> = match &e.callee {
            Expression::Identifier(id) => Some((id.name.to_string(), id.span.start, None, None)),
            Expression::StaticMemberExpression(m) => {
                if let Expression::Identifier(obj) = &m.object {
                    self.callee_spans.insert(m.property.span.start);
                    Some((
                        format!("{}.{}", obj.name, m.property.name),
                        e.span.start,
                        Some((obj.name.to_string(), m.property.name.to_string())),
                        None,
                    ))
                } else {
                    None
                }
            }
            Expression::ComputedMemberExpression(m) => {
                if let Expression::Identifier(obj) = &m.object {
                    if let Some(prop) = static_prop_name(&m.expression) {
                        self.callee_spans.insert(m.expression.span().start);
                        Some((
                            format!("{}.{}", obj.name, prop),
                            e.span.start,
                            Some((obj.name.to_string(), prop)),
                            None,
                        ))
                    } else {
                        // Unknown property name: cannot resolve the callee statically, so record
                        // the module binding and conservatively await if any export turns async.
                        Some((
                            format!("{}[...]", obj.name),
                            e.callee.span().start,
                            None,
                            Some(obj.name.to_string()),
                        ))
                    }
                } else {
                    None
                }
            }
            _ => None,
        };
        if let Some((name, callee_start, member, dynamic_module)) = info {
            let start = e.span.start;
            let before = &self.src[..start as usize];
            let line = before.matches('\n').count() + 1;
            let column = before.rsplit('\n').next().map(|s| s.chars().count() + 1).unwrap_or(1);
            self.callee_spans.insert(callee_start);
            self.calls.push(CallSite {
                file: self.file,
                is_host: member.is_none() && dynamic_module.is_none() && self.is_host_name(&name),
                name,
                call_start: start,
                call_end: e.span.end,
                callee_start,
                paren: self.need_parens.contains(&start),
                line,
                column,
                caller: self.caller(),
                member,
                dynamic_module,
                target: None,
                awaitable: false,
                awaited: false,
                needs_await: false,
            });
        }
        // `f(await host(x))` is legal, and every host call gets its own await
        self.allow_paren_callee(&e.callee);
        for a in &e.arguments {
            if let Some(x) = a.as_expression() {
                self.allow(x);
            }
        }
        walk::walk_call_expression(self, e);
    }

    fn visit_import_declaration(&mut self, _d: &ImportDeclaration<'a>) {
        // Imports are resolved separately by collect_names; skipping them here keeps their
        // local names out of `scopes` so passing an imported async function as a value is caught.
    }

    fn visit_binding_identifier(&mut self, id: &BindingIdentifier<'a>) {
        if let Some(scope) = self.scopes.last_mut() {
            scope.insert(id.name.to_string(), self.decl_fn);
        }
        walk::walk_binding_identifier(self, id);
    }

    fn visit_block_statement(&mut self, b: &BlockStatement<'a>) {
        self.scopes.push(HashMap::new());
        walk::walk_block_statement(self, b);
        self.scopes.pop();
    }

    fn visit_identifier_reference(&mut self, id: &IdentifierReference<'a>) {
        let binding = self.scopes.iter().rev().find_map(|s| s.get(id.name.as_str()).copied());
        let check = match binding {
            Some(is_fn) => is_fn || self.ns_bound.contains(id.name.as_str()),
            None => !self.ambient.contains(id.name.as_str()), // ambient readonly globals are valid values
        };
        if !self.callee_spans.contains(&id.span.start) && check {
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

    fn visit_variable_declaration(&mut self, d: &VariableDeclaration<'a>) {
        if !d.declare {
            walk::walk_variable_declaration(self, d);
        }
    }

    fn visit_variable_declarator(&mut self, d: &VariableDeclarator<'a>) {
        if let Some(init) = &d.init {
            self.allow(init);
        }
        let prev = self.decl_fn;
        self.decl_fn = d.init.as_ref().and_then(fn_expr_span).is_some();
        walk::walk_variable_declarator(self, d);
        self.decl_fn = prev;
    }

    fn visit_assignment_expression(&mut self, a: &AssignmentExpression<'a>) {
        self.allow(&a.right);
        walk::walk_assignment_expression(self, a);
    }

    fn visit_return_statement(&mut self, s: &ReturnStatement<'a>) {
        if let Some(arg) = &s.argument {
            self.allow(arg);
        }
        walk::walk_return_statement(self, s);
    }

    fn visit_throw_statement(&mut self, s: &ThrowStatement<'a>) {
        // `throw await host(x);` is legal in an async function; member/optional-chain
        // precedence on the thrown expression is handled by the expression visitors.
        self.allow(&s.argument);
        walk::walk_throw_statement(self, s);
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
        // `for (hostInit(); ...; hostStep())`: both init (when it is a bare expression rather
        // than a declaration, so no VariableDeclarator visits it) and update are awaitable.
        if let Some(init) = &s.init {
            if let Some(e) = init.as_expression() {
                self.allow(e);
            }
        }
        if let Some(test) = &s.test {
            self.allow(test);
        }
        if let Some(update) = &s.update {
            self.allow(update);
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
        // `await x ** y` is a SyntaxError in JS; the left operand of `**` must be parenthesized.
        if b.operator == BinaryOperator::Exponential {
            self.allow_paren(&b.left);
        } else {
            self.allow(&b.left);
        }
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
        self.allow_paren(&m.object);
        if !self.callee_spans.contains(&m.property.span.start) {
            let obj = match &m.object {
                Expression::Identifier(id) => id.name.to_string(),
                _ => String::new(),
            };
            self.member_uses.push((
                self.file,
                obj,
                m.property.name.to_string(),
                m.property.span.start,
                line_of(self.src, m.property.span.start),
            ));
        }
        walk::walk_static_member_expression(self, m);
    }

    fn visit_chain_expression(&mut self, e: &ChainExpression<'a>) {
        self.awaitable.insert(e.expression.span().start);
        walk::walk_chain_expression(self, e);
    }

    fn visit_computed_member_expression(&mut self, m: &ComputedMemberExpression<'a>) {
        self.allow_paren(&m.object);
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
        if p.computed {
            self.awaitable.insert(p.key.span().start);
        }
        self.allow(&p.value);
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

    fn visit_ts_as_expression(&mut self, e: &TSAsExpression<'a>) {
        self.allow(&e.expression);
        walk::walk_ts_as_expression(self, e);
    }

    fn visit_ts_satisfies_expression(&mut self, e: &TSSatisfiesExpression<'a>) {
        self.allow(&e.expression);
        walk::walk_ts_satisfies_expression(self, e);
    }

    fn visit_ts_non_null_expression(&mut self, e: &TSNonNullExpression<'a>) {
        self.allow(&e.expression);
        walk::walk_ts_non_null_expression(self, e);
    }

    fn visit_switch_statement(&mut self, s: &SwitchStatement<'a>) {
        self.allow(&s.discriminant);
        walk::walk_switch_statement(self, s);
    }

    fn visit_switch_case(&mut self, c: &SwitchCase<'a>) {
        if let Some(test) = &c.test {
            self.allow(test);
        }
        walk::walk_switch_case(self, c);
    }

    fn visit_for_of_statement(&mut self, s: &ForOfStatement<'a>) {
        self.allow(&s.right);
        walk::walk_for_of_statement(self, s);
    }

    fn visit_for_in_statement(&mut self, s: &ForInStatement<'a>) {
        self.allow(&s.right);
        walk::walk_for_in_statement(self, s);
    }

    fn visit_new_expression(&mut self, e: &NewExpression<'a>) {
        self.allow_paren_callee(&e.callee);
        for a in &e.arguments {
            if let Some(x) = a.as_expression() {
                self.allow(x);
            }
        }
        walk::walk_new_expression(self, e);
    }

    fn visit_yield_expression(&mut self, e: &YieldExpression<'a>) {
        if let Some(arg) = &e.argument {
            self.allow(arg);
        }
        walk::walk_yield_expression(self, e);
    }

    fn visit_sequence_expression(&mut self, e: &SequenceExpression<'a>) {
        for x in &e.expressions {
            self.allow(x);
        }
        walk::walk_sequence_expression(self, e);
    }

    fn visit_tagged_template_expression(&mut self, e: &TaggedTemplateExpression<'a>) {
        self.allow_paren_callee(&e.tag);
        if let Expression::Identifier(id) = &e.tag {
            let start = e.span.start;
            let before = &self.src[..start as usize];
            let line = before.matches('\n').count() + 1;
            let column = before.rsplit('\n').next().map(|s| s.chars().count() + 1).unwrap_or(1);
            self.callee_spans.insert(id.span.start);
            self.calls.push(CallSite {
                file: self.file,
                is_host: self.is_host_name(id.name.as_str()),
                name: id.name.to_string(),
                call_start: start,
                call_end: e.span.end,
                callee_start: id.span.start,
                paren: self.need_parens.contains(&start),
                line,
                column,
                caller: self.caller(),
                member: None,
                dynamic_module: None,
                target: None,
                awaitable: false,
                awaited: false,
                needs_await: false,
            });
        }
        for x in &e.quasi.expressions {
            self.allow(x);
        }
        walk::walk_tagged_template_expression(self, e);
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
    // `imports::resolve` returns canonical paths, while `Build` passes `absolute` paths
    // (on macOS `/var` != `/private/var`) — index both spellings so cross-file imports resolve.
    let mut file_of: HashMap<PathBuf, usize> = paths.iter().enumerate().map(|(i, p)| (p.clone(), i)).collect();
    for (i, p) in paths.iter().enumerate() {
        if let Ok(c) = std::fs::canonicalize(p) {
            file_of.entry(c).or_insert(i);
        }
    }
    // 1. Collect module-level names (including namespace destructuring) before visiting calls,
    //    so `const { leaf } = u` resolves like `import { leaf } from "./util"`.
    let mut locals: Vec<HashMap<String, u32>> = vec![HashMap::new(); sources.len()];
    let mut exports: Vec<HashMap<String, u32>> = vec![HashMap::new(); sources.len()];
    let mut imported: Vec<HashMap<String, (PathBuf, String)>> = vec![HashMap::new(); sources.len()];
    let mut namespaces: Vec<HashMap<String, PathBuf>> = vec![HashMap::new(); sources.len()];
    let mut defaults: Vec<HashMap<String, PathBuf>> = vec![HashMap::new(); sources.len()];
    let mut export_refs: Vec<HashSet<u32>> = vec![HashSet::new(); sources.len()];
    let mut ns_bound: Vec<HashSet<String>> = vec![HashSet::new(); sources.len()];
    let mut fn_binds: HashMap<(usize, u32), String> = HashMap::new();
    let mut unresolved: Vec<HashSet<String>> = Vec::with_capacity(sources.len());
    let mut export_ns: Vec<HashMap<String, PathBuf>> = vec![HashMap::new(); sources.len()];
    // `export { a as b } from "./m"`: exported name -> (target module, source export name)
    let mut reexports: Vec<HashMap<String, (PathBuf, String)>> =
        vec![HashMap::new(); sources.len()];
    // `export * from "./m"`: modules whose runtime exports are re-exported by this file
    let mut star_reexports: Vec<Vec<PathBuf>> = vec![Vec::new(); sources.len()];

    for (i, src) in sources.iter().enumerate() {
        let alloc = Allocator::default();
        let program = ast::parse(&alloc, &paths[i], src)?;
        collect_names(
            &program,
            &paths[i],
            &mut locals[i],
            &mut exports[i],
            &mut imported[i],
            &mut namespaces[i],
            &mut defaults[i],
            &mut export_refs[i],
        );
        collect_reexports(&program, &paths[i], &mut reexports[i], &mut star_reexports[i]);
        collect_export_namespaces(&program, &paths[i], &mut export_ns[i]);
        collect_fn_binds(&program, i, &mut fn_binds);
        collect_ns_destructuring(
            &program,
            &paths[i],
            &namespaces[i],
            &mut imported[i],
            &mut ns_bound[i],
        )?;
        unresolved.push(hostcalls::unresolved_names(&paths[i], src)?);
    }

    // `import { u } from "./a"` where `a` has `export * as u from "./m"`: `u.leaf()` and
    // `u[key]()` in the importer resolve against `m`, just like a direct namespace import.
    for i in 0..sources.len() {
        let mut extra: Vec<(String, PathBuf)> = Vec::new();
        for (local, (target, exported)) in &imported[i] {
            if let Some(real) = file_of
                .get(target)
                .and_then(|ti| export_ns[*ti].get(exported))
            {
                extra.push((local.clone(), real.clone()));
            }
        }
        for (local, real) in extra {
            namespaces[i].entry(local).or_insert(real);
        }
    }

    // 2. Collect functions, calls and awaitable positions
    let mut fns: Vec<FnInfo> = Vec::new();
    let mut calls: Vec<CallSite> = Vec::new();
    let mut value_uses: Vec<(usize, String, u32, usize)> = Vec::new();
    let mut member_uses: Vec<(usize, String, String, u32, usize)> = Vec::new();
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
            need_parens: HashSet::new(),
            awaited: HashSet::new(),
            callee_spans: HashSet::new(),
            value_uses: Vec::new(),
            member_uses: Vec::new(),
            scopes: vec![HashMap::new()],
            decl_fn: false,
            ns_bound: ns_bound[i].clone(),
            ambient: hostcalls::ambient_names(&paths[i], src)?,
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
        member_uses.extend(c.member_uses);
    }

    // 3. Resolve call targets: local functions first, then imported ones
    let index: HashMap<(usize, u32), usize> = fns
        .iter()
        .enumerate()
        .map(|(i, f)| ((f.file, f.span), i))
        .collect();

    for s in &mut calls {
        if s.is_host {
            continue;
        }
        if let Some((obj, prop)) = &s.member {
            if let Some(target) = namespaces[s.file].get(obj).or_else(|| defaults[s.file].get(obj)) {
                let Some(ti) = file_of.get(target).copied() else {
                    return Err(format!(
                        "{}:{}:{}: imported module for `{}.{}` is outside the scan set",
                        paths[s.file].display(),
                        s.line,
                        s.column,
                        obj,
                        prop
                    ));
                };
                let exported = if namespaces[s.file].contains_key(obj) {
                    prop.as_str()
                } else {
                    "default"
                };
                let target_fn = resolve_export(
                    ti,
                    exported,
                    &exports,
                    &reexports,
                    &star_reexports,
                    &file_of,
                    &index,
                );
                let Some(target_fn) = target_fn else {
                    // A namespace/default member call we cannot resolve could reach a host call.
                    return Err(format!(
                        "{}:{}:{}: cannot resolve `{}.{}` to an exported function; awaitify fails closed instead of emitting a silent Promise",
                        paths[s.file].display(),
                        s.line,
                        s.column,
                        obj,
                        prop
                    ));
                };
                s.target = Some(target_fn);
                continue;
            }
        }
        s.target = resolve_target(
            s.file,
            &s.name,
            &locals,
            &exports,
            &imported,
            &defaults,
            &reexports,
            &star_reexports,
            &file_of,
            &index,
        );
    }

    // 3. Propagate: a call to a function that must be async also needs `await`, which makes its own
    //    caller async, until nothing changes.
    loop {
        let mut changed = false;
        for s in &mut calls {
            let need = if let Some(obj) = &s.dynamic_module {
                namespaces[s.file]
                    .get(obj)
                    .or_else(|| defaults[s.file].get(obj))
                    .and_then(|t| file_of.get(t).copied())
                    .map(|ti| {
                        any_export_needs_async(
                            ti,
                            &fns,
                            &exports,
                            &reexports,
                            &star_reexports,
                            &file_of,
                            &index,
                        )
                    })
                    .unwrap_or(false)
            } else {
                s.is_host || s.target.map(|t| fns[t].needs_async).unwrap_or(false)
            };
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
    //     (`arr.map(f)`, `setTimeout(f, 0)`, `const cb = f`, `arr.map(ns.f)`) would receive a Promise.
    //     Resolve local names by function span so anonymous arrows / named function expressions are
    //     covered too, and fail closed on unresolved identifiers used as values (a host shim or an
    //     unknown global would otherwise surface as a Promise or a runtime ReferenceError).
    let mut local_fn_names: HashMap<(usize, u32), String> = fn_binds;
    for (i, map) in locals.iter().enumerate() {
        for (name, span) in map {
            local_fn_names.entry((i, *span)).or_insert_with(|| name.clone());
        }
    }
    let async_local_names: HashSet<(usize, String)> = fns
        .iter()
        .filter(|f| f.needs_async)
        .filter_map(|f| local_fn_names.get(&(f.file, f.span)).map(|n| (f.file, n.clone())))
        .collect();
    for (file, name, start, line) in &value_uses {
        if export_refs[*file].contains(start)
            || namespaces[*file].contains_key(name)
            || defaults[*file].contains_key(name)
        {
            continue;
        }
        if async_local_names.contains(&(*file, name.clone())) {
            return Err(format!(
                "{}:{line}: `{name}` reaches a host call and therefore becomes async, but it is used as a value here; a consumer would get a Promise — call it at the call site instead",
                paths[*file].display()
            ));
        }
        if unresolved[*file].contains(name) {
            return Err(format!(
                "{}:{line}: `{name}` is unresolved and used as a value; declare it or call it inside an exported function instead",
                paths[*file].display()
            ));
        }
    }
    for (file, name, _start, line) in &value_uses {
        let Some((target, exported)) = imported[*file].get(name) else {
            continue;
        };
        let Some(ti) = file_of.get(target).copied() else {
            continue;
        };
        let Some(pos) = resolve_export(
            ti,
            exported,
            &exports,
            &reexports,
            &star_reexports,
            &file_of,
            &index,
        ) else {
            continue;
        };
        if fns[pos].needs_async {
            return Err(format!(
                "{}:{line}: `{name}` reaches a host call and therefore becomes async, but it is used as a value here; a consumer would get a Promise — call it at the call site instead",
                paths[*file].display()
            ));
        }
    }
    for (file, obj, prop, _start, line) in &member_uses {
        let (target, exported) = if let Some(p) = namespaces[*file].get(obj) {
            (p, prop.as_str())
        } else if let Some(p) = defaults[*file].get(obj) {
            (p, "default")
        } else {
            continue;
        };
        let Some(ti) = file_of.get(target).copied() else {
            continue;
        };
        let Some(fi) = resolve_export(
            ti,
            exported,
            &exports,
            &reexports,
            &star_reexports,
            &file_of,
            &index,
        ) else {
            continue;
        };
        if fns[fi].needs_async {
            return Err(format!(
                "{}:{line}: `{obj}.{prop}` reaches a host call and therefore becomes async, but it is used as a value here; a consumer would get a Promise — call it at the call site instead",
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
                // An async function must declare Promise<T>, so the annotation has to follow,
                // unless it already is Promise<T> / PromiseLike<T> (avoid Promise<Promise<T>>).
                if let Some((start, end)) = f.ret {
                    let ty = src[start as usize..end as usize].trim_start();
                    if !ty.starts_with("Promise<") && !ty.starts_with("PromiseLike<") {
                        inserts.push((start, "Promise<"));
                        inserts.push((end, ">"));
                    }
                }
                // Map the rewritten function's span back to every export bound to it (including
                // aliases, `export default`, named function expressions and parenthesized arrows),
                // so the generated wrapper is async, not sync.
                for (export_name, pos) in &exports[i] {
                    if *pos == f.span {
                        awakened.insert((i, export_name.clone()));
                    }
                }
            }
        }
        for s in &calls {
            if s.file == i && s.needs_await && !s.awaited {
                if s.paren {
                    inserts.push((s.callee_start, "(await "));
                    inserts.push((s.call_end, ")"));
                } else {
                    inserts.push((s.callee_start, "await "));
                }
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

/// `export * as ns from "./m"` exports a namespace object bound to the whole module `m`.
fn collect_export_namespaces(
    program: &Program<'_>,
    path: &Path,
    out: &mut HashMap<String, PathBuf>,
) {
    for stmt in &program.body {
        if let Statement::ExportAllDeclaration(d) = stmt {
            if d.export_kind.is_type() {
                continue;
            }
            if let Some(exported) = &d.exported {
                if let Some(target) =
                    imports::resolve(path, d.source.value.as_str().unwrap_or_default())
                {
                    out.insert(module_name(exported), target);
                }
            }
        }
    }
}

fn collect_names(
    program: &Program<'_>,
    path: &Path,
    locals: &mut HashMap<String, u32>,
    exports: &mut HashMap<String, u32>,
    imported: &mut HashMap<String, (PathBuf, String)>,
    namespaces: &mut HashMap<String, PathBuf>,
    defaults: &mut HashMap<String, PathBuf>,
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
                    if let (BindingPattern::BindingIdentifier(id), Some(pos)) =
                        (&decl.id, decl.init.as_ref().and_then(fn_expr_span))
                    {
                        locals.insert(id.name.to_string(), pos);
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
                            if let (BindingPattern::BindingIdentifier(id), Some(pos)) =
                                (&decl.id, decl.init.as_ref().and_then(fn_expr_span))
                            {
                                locals.insert(id.name.to_string(), pos);
                                exports.insert(id.name.to_string(), pos);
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
            Statement::ExportDefaultDeclaration(e) => match &e.declaration {
                ExportDefaultDeclarationKind::FunctionDeclaration(f) => {
                    exports.insert("default".to_string(), f.span.start);
                    if let Some(id) = &f.id {
                        locals.insert(id.name.to_string(), f.span.start);
                    }
                }
                ExportDefaultDeclarationKind::ArrowFunctionExpression(_)
                | ExportDefaultDeclarationKind::FunctionExpression(_) => {
                    exports.insert("default".to_string(), e.declaration.span().start);
                }
                _ => {}
            },
            Statement::ImportDeclaration(d) => {
                if d.import_kind.is_type() {
                    continue;
                }
                let spec = source_of(&d.source);
                if let Some(target) = imports::resolve(path, &spec) {
                    for s in d.specifiers.iter().flatten() {
                        match s {
                            ImportDeclarationSpecifier::ImportSpecifier(i) => {
                                if !i.import_kind.is_type() {
                                    imported.insert(
                                        i.local.name.to_string(),
                                        (target.clone(), module_name(&i.imported)),
                                    );
                                }
                            }
                            ImportDeclarationSpecifier::ImportNamespaceSpecifier(n) => {
                                namespaces.insert(n.local.name.to_string(), target.clone());
                            }
                            ImportDeclarationSpecifier::ImportDefaultSpecifier(def) => {
                                defaults.insert(def.local.name.to_string(), target.clone());
                            }
                        }
                    }
                }
            }
            _ => {}
        }
    }
}

/// Span of an arrow / function expression after stripping wrapping parentheses.
fn fn_expr_span(e: &Expression<'_>) -> Option<u32> {
    let e = unparen(e);
    match e {
        Expression::ArrowFunctionExpression(_) | Expression::FunctionExpression(_) => {
            Some(e.span().start)
        }
        _ => None,
    }
}

/// Map every `const name = (...) => ...` / `function expr` binding (including nested scopes) to
/// the function's span, so a function turned async can still be found by the value-use check.
fn collect_fn_binds(program: &Program<'_>, file: usize, out: &mut HashMap<(usize, u32), String>) {
    struct Binds<'a> {
        file: usize,
        out: &'a mut HashMap<(usize, u32), String>,
    }
    impl<'a> Visit<'a> for Binds<'_> {
        fn visit_variable_declarator(&mut self, d: &VariableDeclarator<'a>) {
            if let (BindingPattern::BindingIdentifier(id), Some(pos)) =
                (&d.id, d.init.as_ref().and_then(fn_expr_span))
            {
                self.out.insert((self.file, pos), id.name.to_string());
            }
            walk::walk_variable_declarator(self, d);
        }
    }
    let mut v = Binds { file, out };
    v.visit_program(program);
}

/// Resolve `const { leaf, other: alias } = ns` (namespace destructuring) into regular imported
/// bindings, so calls through the destructured name get `await` propagation. Anything not statically
/// resolvable fails closed: an unawaited Promise must never reach the wire.
fn collect_ns_destructuring(
    program: &Program<'_>,
    path: &Path,
    namespaces: &HashMap<String, PathBuf>,
    imported: &mut HashMap<String, (PathBuf, String)>,
    ns_bound: &mut HashSet<String>,
) -> Result<(), String> {
    struct Destruct<'a> {
        path: &'a Path,
        namespaces: &'a HashMap<String, PathBuf>,
        imported: &'a mut HashMap<String, (PathBuf, String)>,
        ns_bound: &'a mut HashSet<String>,
        err: Option<String>,
    }
    impl<'a> Destruct<'a> {
        fn fail(&mut self, what: &str) {
            if self.err.is_none() {
                self.err = Some(format!(
                    "{}: `{what}` cannot be statically resolved; awaitify fails closed instead of emitting a silent Promise",
                    self.path.display()
                ));
            }
        }
    }
    impl<'a> Visit<'a> for Destruct<'a> {
        fn visit_variable_declarator(&mut self, d: &VariableDeclarator<'a>) {
            if let (BindingPattern::ObjectPattern(op), Some(Expression::Identifier(o))) =
                (&d.id, &d.init)
            {
                if let Some(target) = self.namespaces.get(o.name.as_str()) {
                    if op.rest.is_some() {
                        self.fail("namespace rest destructuring");
                    }
                    for p in &op.properties {
                        if p.computed {
                            self.fail("computed namespace destructuring");
                            continue;
                        }
                        let key = match &p.key {
                            PropertyKey::StaticIdentifier(i) => i.name.to_string(),
                            PropertyKey::StringLiteral(s) => {
                                s.value.as_str().unwrap_or_default().to_string()
                            }
                            _ => {
                                self.fail("unsupported namespace destructuring key");
                                continue;
                            }
                        };
                        let BindingPattern::BindingIdentifier(b) = &p.value else {
                            self.fail("nested namespace destructuring");
                            continue;
                        };
                        self.imported
                            .insert(b.name.to_string(), (target.clone(), key));
                        self.ns_bound.insert(b.name.to_string());
                    }
                }
            }
            walk::walk_variable_declarator(self, d);
        }
    }

    let mut v = Destruct {
        path,
        namespaces,
        imported,
        ns_bound,
        err: None,
    };
    v.visit_program(program);
    match v.err {
        Some(e) => Err(e),
        None => Ok(()),
    }
}

/// `export { a as b } from "./m"` and `export * from "./m"` re-exports: their names resolve to the
/// original module's function, so a host-call chain crossing a barrel file still gets `async`/`await`.
fn collect_reexports(
    program: &Program<'_>,
    path: &Path,
    named: &mut HashMap<String, (PathBuf, String)>,
    stars: &mut Vec<PathBuf>,
) {
    for stmt in &program.body {
        match stmt {
            Statement::ExportFromDeclaration(d) if !d.export_kind.is_type() => {
                if let Some(target) = imports::resolve(path, &source_of(&d.source)) {
                    for s in &d.specifiers {
                        if !s.export_kind.is_type() {
                            named.insert(
                                module_name(&s.exported),
                                (target.clone(), module_name(&s.local)),
                            );
                        }
                    }
                }
            }
            Statement::ExportAllDeclaration(d)
                if !d.export_kind.is_type() && d.exported.is_none() =>
            {
                if let Some(target) = imports::resolve(path, &source_of(&d.source)) {
                    stars.push(target);
                }
            }
            _ => {}
        }
    }
}

/// Resolve an exported name through arbitrarily many barrel files to its defining function index.
fn resolve_export(
    file: usize,
    name: &str,
    exports: &[HashMap<String, u32>],
    reexports: &[HashMap<String, (PathBuf, String)>],
    star_reexports: &[Vec<PathBuf>],
    file_of: &HashMap<PathBuf, usize>,
    index: &HashMap<(usize, u32), usize>,
) -> Option<usize> {
    fn walk(
        file: usize,
        name: &str,
        seen: &mut HashSet<(usize, String)>,
        exports: &[HashMap<String, u32>],
        reexports: &[HashMap<String, (PathBuf, String)>],
        star_reexports: &[Vec<PathBuf>],
        file_of: &HashMap<PathBuf, usize>,
        index: &HashMap<(usize, u32), usize>,
    ) -> Option<usize> {
        if !seen.insert((file, name.to_string())) {
            return None; // cyclic re-export: fail closed instead of looping
        }
        if let Some(fi) = exports[file].get(name).and_then(|pos| index.get(&(file, *pos))) {
            return Some(*fi);
        }
        if let Some((target, original)) = reexports[file].get(name) {
            let ti = *file_of.get(target)?;
            if let Some(fi) = walk(
                ti,
                original,
                seen,
                exports,
                reexports,
                star_reexports,
                file_of,
                index,
            ) {
                return Some(fi);
            }
        }
        for target in &star_reexports[file] {
            if let Some(&ti) = file_of.get(target) {
                if let Some(fi) = walk(
                    ti,
                    name,
                    seen,
                    exports,
                    reexports,
                    star_reexports,
                    file_of,
                    index,
                ) {
                    return Some(fi);
                }
            }
        }
        None
    }
    walk(
        file,
        name,
        &mut HashSet::new(),
        exports,
        reexports,
        star_reexports,
        file_of,
        index,
    )
}

/// Whether any export reachable through a module (including re-exports) becomes async.
fn any_export_needs_async(
    file: usize,
    fns: &[FnInfo],
    exports: &[HashMap<String, u32>],
    reexports: &[HashMap<String, (PathBuf, String)>],
    star_reexports: &[Vec<PathBuf>],
    file_of: &HashMap<PathBuf, usize>,
    index: &HashMap<(usize, u32), usize>,
) -> bool {
    fn walk(
        file: usize,
        seen: &mut HashSet<usize>,
        fns: &[FnInfo],
        exports: &[HashMap<String, u32>],
        reexports: &[HashMap<String, (PathBuf, String)>],
        star_reexports: &[Vec<PathBuf>],
        file_of: &HashMap<PathBuf, usize>,
        index: &HashMap<(usize, u32), usize>,
    ) -> bool {
        if !seen.insert(file) {
            return false;
        }
        if exports[file].values().any(|pos| {
            index
                .get(&(file, *pos))
                .is_some_and(|&fi| fns[fi].needs_async)
        }) {
            return true;
        }
        for (target, _) in reexports[file].values() {
            if let Some(&ti) = file_of.get(target) {
                if walk(
                    ti,
                    seen,
                    fns,
                    exports,
                    reexports,
                    star_reexports,
                    file_of,
                    index,
                ) {
                    return true;
                }
            }
        }
        star_reexports[file].iter().any(|target| {
            file_of.get(target).is_some_and(|&ti| {
                walk(
                    ti,
                    seen,
                    fns,
                    exports,
                    reexports,
                    star_reexports,
                    file_of,
                    index,
                )
            })
        })
    }
    walk(
        file,
        &mut HashSet::new(),
        fns,
        exports,
        reexports,
        star_reexports,
        file_of,
        index,
    )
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

/// Static property name of `obj["leaf"]` / `obj['leaf']`; anything dynamic fails closed at the call site.
fn static_prop_name<'a>(e: &Expression<'a>) -> Option<String> {
    let Expression::StringLiteral(s) = unparen(e) else {
        return None;
    };
    Some(s.value.as_str().unwrap_or_default().to_string())
}

/// Strip parentheses so `const f = ((k) => ...)` and `export const f = ((k) => ...)` are seen as functions.
fn unparen<'a, 'b>(e: &'b Expression<'a>) -> &'b Expression<'a> {
    let mut cur = e;
    while let Expression::ParenthesizedExpression(p) = cur {
        cur = &p.expression;
    }
    cur
}

fn resolve_target(
    file: usize,
    name: &str,
    locals: &[HashMap<String, u32>],
    exports: &[HashMap<String, u32>],
    imported: &[HashMap<String, (PathBuf, String)>],
    defaults: &[HashMap<String, PathBuf>],
    reexports: &[HashMap<String, (PathBuf, String)>],
    star_reexports: &[Vec<PathBuf>],
    file_of: &HashMap<PathBuf, usize>,
    index: &HashMap<(usize, u32), usize>,
) -> Option<usize> {
    if let Some(pos) = locals[file].get(name) {
        return index.get(&(file, *pos)).copied();
    }
    if let Some((target, imported_name)) = imported[file].get(name) {
        let ti = *file_of.get(target)?;
        return resolve_export(
            ti,
            imported_name,
            exports,
            reexports,
            star_reexports,
            file_of,
            index,
        );
    }
    let target = defaults[file].get(name)?;
    let ti = *file_of.get(target)?;
    resolve_export(
        ti,
        "default",
        exports,
        reexports,
        star_reexports,
        file_of,
        index,
    )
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

    fn one_err(dir: &Path, name: &str, src: &str) -> String {
        let p = dir.join(name);
        std::fs::write(&p, src).unwrap();
        let paths = vec![std::fs::canonicalize(&p).unwrap()];
        plan(&paths, &[src.to_string()]).expect_err("must fail closed")
    }

    #[test]
    fn ambient_readonly_global_value_use_is_not_a_host_value() {
        let d = tmp("ambientvalue");
        let src = "declare const CONFIG: { suffix: string };\n\
                    const prefix = CONFIG.suffix;\n\
                    export function f(s: string): string { return hostGet(s) + prefix; }\n";
        let p = one(&d, "a.ts", src);
        assert!(p.changed[0]);
        assert!(p.sources[0].contains("return await hostGet(s) + prefix"), "{}", p.sources[0]);
    }

    #[test]
    fn ambient_host_name_shadowed_by_parameter_stays_sync() {
        let d = tmp("ambientshadow");
        let src = "declare const hostFn: (s: string) => string;\n\
                    export function f(s: string): string {\n\
                      const inner = (hostFn: (s: string) => string) => hostFn(s);\n\
                      return inner(s);\n                    }\n";
        let p = one(&d, "a.ts", src);
        assert!(!p.changed[0], "a parameter call is not a host call: {}", p.sources[0]);
        assert_eq!(p.awaits, 0);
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

    #[test]
    fn namespace_import_propagates_await_across_files() {
        let d = tmp("namespace");
        let util = d.join("util.ts");
        let a = d.join("a.ts");
        let su = "export function leaf(k: string): string {\n  return hostGet(k);\n}\n";
        let sa = "import * as u from \"./util\";\nexport function top(k: string): string {\n  return u.leaf(k) + \"!\";\n}\n";
        std::fs::write(&util, su).unwrap();
        std::fs::write(&a, sa).unwrap();
        let paths = vec![
            std::fs::canonicalize(&util).unwrap(),
            std::fs::canonicalize(&a).unwrap(),
        ];
        let p = plan(&paths, &[su.to_string(), sa.to_string()]).expect("plan");
        assert!(p.sources[0].contains("async function leaf"), "{}", p.sources[0]);
        assert!(p.sources[1].contains("async function top"), "{}", p.sources[1]);
        assert!(p.sources[1].contains("await u.leaf(k)"), "{}", p.sources[1]);
        assert_eq!(p.awaits, 2);
        let _ = std::fs::remove_dir_all(&d);
    }

    #[test]
    fn namespace_member_as_value_fails_closed() {
        let d = tmp("nsvalue");
        let util = d.join("util.ts");
        let a = d.join("a.ts");
        let su = "export function leaf(k: string): string {\n  return hostGet(k);\n}\n";
        let sa = "import * as u from \"./util\";\nexport function top(keys: string[]): string[] {\n  return keys.map(u.leaf);\n}\n";
        std::fs::write(&util, su).unwrap();
        std::fs::write(&a, sa).unwrap();
        let paths = vec![
            std::fs::canonicalize(&util).unwrap(),
            std::fs::canonicalize(&a).unwrap(),
        ];
        let err = plan(&paths, &[su.to_string(), sa.to_string()]).unwrap_err();
        assert!(err.contains("used as a value"), "{err}");
        let _ = std::fs::remove_dir_all(&d);
    }

    #[test]
    fn unresolved_namespace_member_fails_closed() {
        let d = tmp("nsunknown");
        let util = d.join("util.ts");
        let a = d.join("a.ts");
        let su = "export const obj = { leaf: (k: string) => hostGet(k) };\n";
        let sa = "import * as u from \"./util\";\nexport function top(k: string): string {\n  return u.obj(k);\n}\n";
        std::fs::write(&util, su).unwrap();
        std::fs::write(&a, sa).unwrap();
        let paths = vec![
            std::fs::canonicalize(&util).unwrap(),
            std::fs::canonicalize(&a).unwrap(),
        ];
        let err = plan(&paths, &[su.to_string(), sa.to_string()]).unwrap_err();
        assert!(err.contains("fails closed"), "{err}");
        let _ = std::fs::remove_dir_all(&d);
    }

    #[test]
    fn default_import_propagates_await() {
        let d = tmp("defaultimp");
        let util = d.join("util.ts");
        let a = d.join("a.ts");
        let su = "export default function readHost(k: string): string {\n  return hostGet(k);\n}\n";
        let sa = "import readHost from \"./util\";\nexport function top(k: string): string {\n  return readHost(k) + \"!\";\n}\n";
        std::fs::write(&util, su).unwrap();
        std::fs::write(&a, sa).unwrap();
        let paths = vec![
            std::fs::canonicalize(&util).unwrap(),
            std::fs::canonicalize(&a).unwrap(),
        ];
        let p = plan(&paths, &[su.to_string(), sa.to_string()]).expect("plan");
        assert!(p.sources[0].contains("async function readHost"), "{}", p.sources[0]);
        assert!(p.sources[1].contains("await readHost(k)"), "{}", p.sources[1]);
        let _ = std::fs::remove_dir_all(&d);
    }

    #[test]
    fn optional_call_gets_await() {
        let d = tmp("optional");
        let src = "export function f(m: string): string {\n  return hostGet?.(m);\n}\n";
        let p = one(&d, "a.ts", src);
        assert!(p.sources[0].contains("await hostGet?.(m)"), "{}", p.sources[0]);
        assert!(p.sources[0].contains("async function f"), "{}", p.sources[0]);
        let _ = std::fs::remove_dir_all(&d);
    }

    #[test]
    fn shadowed_local_name_does_not_false_positive() {
        let d = tmp("shadow");
        let src = "export function f(m: string): string {\n  return hostGet(m);\n}\nexport function g(): number {\n  const f = 42;\n  { let f = 7; return f; }\n}\n";
        let p = one(&d, "a.ts", src);
        assert!(p.sources[0].contains("async function f"), "{}", p.sources[0]);
        assert!(p.sources[0].contains("function g"), "{}", p.sources[0]);
        let _ = std::fs::remove_dir_all(&d);
    }

    #[test]
    fn arrow_function_export_is_reported_in_awakened() {
        let d = tmp("arrowawake");
        let src = "export const readHost = (k: string): string => hostGet(k);\n";
        let p = one(&d, "a.ts", src);
        assert!(p.sources[0].contains("async (k: string): Promise<string> => await hostGet(k)"), "{}", p.sources[0]);
        assert!(p.awakened.contains(&(0, "readHost".to_string())), "{:?}", p.awakened);
        let _ = std::fs::remove_dir_all(&d);
    }

    #[test]
    fn namespace_destructuring_propagates_await() {
        let d = tmp("nsdestr");
        let util = d.join("util.ts");
        let a = d.join("a.ts");
        let su = "export function leaf(k: string): string {\n  return hostGet(k);\n}\n";
        let sa = "import * as u from \"./util\";\nconst { leaf } = u;\nexport function top(k: string): string {\n  return leaf(k) + \"!\";\n}\n";
        std::fs::write(&util, su).unwrap();
        std::fs::write(&a, sa).unwrap();
        let paths = vec![
            std::fs::canonicalize(&util).unwrap(),
            std::fs::canonicalize(&a).unwrap(),
        ];
        let p = plan(&paths, &[su.to_string(), sa.to_string()]).expect("plan");
        assert!(p.sources[0].contains("async function leaf"), "{}", p.sources[0]);
        assert!(p.sources[1].contains("async function top"), "{}", p.sources[1]);
        assert!(p.sources[1].contains("await leaf(k)"), "{}", p.sources[1]);
        assert_eq!(p.awaits, 2);
        let _ = std::fs::remove_dir_all(&d);
    }

    #[test]
    fn namespace_destructuring_alias_and_value_use_fail_closed() {
        let d = tmp("nsalias");
        let util = d.join("util.ts");
        let a = d.join("a.ts");
        let su = "export function leaf(k: string): string {\n  return hostGet(k);\n}\n";
        std::fs::write(&util, su).unwrap();
        let pu = std::fs::canonicalize(&util).unwrap();
        let sa = "import * as u from \"./util\";\nconst { leaf: l } = u;\nexport function top(k: string): string {\n  return l(k) + \"!\";\n}\n";
        std::fs::write(&a, sa).unwrap();
        let pa = std::fs::canonicalize(&a).unwrap();
        let p = plan(&vec![pu.clone(), pa.clone()], &[su.to_string(), sa.to_string()]).expect("plan");
        assert!(p.sources[1].contains("await l(k)"), "{}", p.sources[1]);

        let sv = "import * as u from \"./util\";\nconst { leaf } = u;\nexport function top(keys: string[]): string[] {\n  return keys.map(leaf);\n}\n";
        std::fs::write(&a, sv).unwrap();
        let err = plan(&vec![pu, pa], &[su.to_string(), sv.to_string()]).unwrap_err();
        assert!(err.contains("used as a value"), "{err}");
        let _ = std::fs::remove_dir_all(&d);
    }

    #[test]
    fn namespace_destructuring_rest_fails_closed() {
        let d = tmp("nsrest");
        let util = d.join("util.ts");
        let a = d.join("a.ts");
        let su = "export function leaf(k: string): string {\n  return hostGet(k);\n}\n";
        let sa = "import * as u from \"./util\";\nconst { ...rest } = u;\nexport function top(k: string): string {\n  return rest.leaf(k);\n}\n";
        std::fs::write(&util, su).unwrap();
        std::fs::write(&a, sa).unwrap();
        let paths = vec![
            std::fs::canonicalize(&util).unwrap(),
            std::fs::canonicalize(&a).unwrap(),
        ];
        let err = plan(&paths, &[su.to_string(), sa.to_string()]).unwrap_err();
        assert!(err.contains("fails closed"), "{err}");
        let _ = std::fs::remove_dir_all(&d);
    }

    #[test]
    fn awaitable_expression_positions() {
        let d = tmp("awaitable");
        let src = "export function f(k: string): string {\n\
            \x20 const s = hostGet(k) as string;\n\
            \x20 const t = hostGet(k) satisfies string;\n\
            \x20 switch (hostGet(k)) { case hostGet(k): break; }\n\
            \x20 for (const c of hostGet(k)) { void c; }\n\
            \x20 for (const c in hostGet(k)) { void c; }\n\
            \x20 new Object(hostGet(k));\n\
            \x20 return hostGet(k)!;\n\
            }\n";
        let p = one(&d, "a.ts", src);
        assert_eq!(p.awaits, 8, "{}", p.sources[0]);
        assert!(p.sources[0].contains("await hostGet(k) as string"), "{}", p.sources[0]);
        assert!(p.sources[0].contains("await hostGet(k) satisfies string"), "{}", p.sources[0]);
        assert!(p.sources[0].contains("switch (await hostGet(k))"), "{}", p.sources[0]);
        assert!(p.sources[0].contains("case await hostGet(k):"), "{}", p.sources[0]);
        assert!(p.sources[0].contains("for (const c of await hostGet(k))"), "{}", p.sources[0]);
        assert!(p.sources[0].contains("for (const c in await hostGet(k))"), "{}", p.sources[0]);
        assert!(p.sources[0].contains("new Object(await hostGet(k))"), "{}", p.sources[0]);
        assert!(p.sources[0].contains("return await hostGet(k)!"), "{}", p.sources[0]);
        let alloc = Allocator::default();
        ast::parse(&alloc, &d.join("a.ts"), &p.sources[0])
            .expect("rewritten source must still parse as valid TS");
        let _ = std::fs::remove_dir_all(&d);
    }

    #[test]
    fn existing_promise_return_is_not_double_wrapped() {
        let d = tmp("promret");
        let src = "export function f(m: string): Promise<string> {\n  return hostGet(m);\n}\n";
        let p = one(&d, "a.ts", src);
        assert!(!p.sources[0].contains("Promise<Promise<"), "{}", p.sources[0]);
        assert!(p.sources[0].contains("async function f"), "{}", p.sources[0]);
        assert!(p.sources[0].contains("await hostGet(m)"), "{}", p.sources[0]);
        let _ = std::fs::remove_dir_all(&d);
    }

    #[test]
    fn anonymous_arrow_used_as_value_fails_closed() {
        let d = tmp("anonval");
        let src = "const cb = (k: string): string => hostGet(k);\n\
                   export function top(k: string): string {\n\
                   \x20 const arr = [k];\n\
                   \x20 return arr.map(cb)[0];\n\
                   }\n";
        let err = one_err(&d, "a.ts", src);
        assert!(err.contains("`cb` reaches a host call") && err.contains("used as a value"), "{err}");
        let _ = std::fs::remove_dir_all(&d);
    }

    #[test]
    fn function_expression_and_parenthesized_arrow_exports_are_awakened() {
        let d = tmp("fnexp");
        let src = "export const readHost = function named(k: string): string { return hostGet(k); };\n\
                   export const parenthesized = ((k: string): string => hostGet(k));\n";
        let p = one(&d, "a.ts", src);
        assert!(p.awakened.contains(&(0, "readHost".to_string())), "{:?}", p.awakened);
        assert!(p.awakened.contains(&(0, "parenthesized".to_string())), "{:?}", p.awakened);
        assert!(!p.awakened.iter().any(|(_, n)| n == "named"), "{:?}", p.awakened);
        let alloc = Allocator::default();
        ast::parse(&alloc, &d.join("a.ts"), &p.sources[0])
            .expect("rewritten source must still parse");
        let _ = std::fs::remove_dir_all(&d);
    }

    #[test]
    fn computed_namespace_member_call_propagates_await() {
        let d = tmp("compns");
        let util = d.join("util.ts");
        let a = d.join("a.ts");
        let su = "export function leaf(k: string): string { return hostGet(k); }\n";
        let sa = "import * as u from \"./util\";\n\
                  export function top(k: string): string {\n\
                  \x20 return u[\"leaf\"](k);\n\
                  }\n";
        std::fs::write(&util, su).unwrap();
        std::fs::write(&a, sa).unwrap();
        let paths = vec![std::fs::canonicalize(&util).unwrap(), std::fs::canonicalize(&a).unwrap()];
        let p = plan(&paths, &[su.to_string(), sa.to_string()]).expect("plan");
        assert!(p.sources[1].contains("async function top"), "{}", p.sources[1]);
        assert!(p.sources[1].contains("await u[\"leaf\"](k)"), "{}", p.sources[1]);
        let _ = std::fs::remove_dir_all(&d);
    }

    #[test]
    fn default_import_member_as_value_fails_closed() {
        let d = tmp("defval");
        let util = d.join("util.ts");
        let a = d.join("a.ts");
        let su = "export default function leaf(k: string): string { return hostGet(k); }\n";
        let sa = "import u from \"./util\";\n\
                  export function top(k: string): string {\n\
                  \x20 const arr = [k];\n\
                  \x20 return arr.map(u.leaf)[0];\n\
                  }\n";
        std::fs::write(&util, su).unwrap();
        std::fs::write(&a, sa).unwrap();
        let paths = vec![std::fs::canonicalize(&util).unwrap(), std::fs::canonicalize(&a).unwrap()];
        let err = plan(&paths, &[su.to_string(), sa.to_string()]).unwrap_err();
        assert!(err.contains("`u.leaf` reaches a host call") && err.contains("used as a value"), "{err}");
        let _ = std::fs::remove_dir_all(&d);
    }

    #[test]
    fn unresolved_identifier_used_as_value_fails_closed() {
        let d = tmp("unresval");
        let src = "export function getFn() { return hostGet; }\n";
        let err = one_err(&d, "a.ts", src);
        assert!(err.contains("`hostGet` is unresolved") && err.contains("used as a value"), "{err}");
        let _ = std::fs::remove_dir_all(&d);
    }

    #[test]
    fn dynamic_computed_member_call_propagates_await() {
        let d = tmp("dynkey");
        let u = d.join("u.ts");
        let a = d.join("a.ts");
        let su = "export function leaf(k: string): string { return hostGet(k); }\n";
        let sa = "import * as u from \"./u\";\nexport function top(k: string, key: string): string { return u[key](k); }\n";
        std::fs::write(&u, su).unwrap();
        std::fs::write(&a, sa).unwrap();
        let paths = vec![std::fs::canonicalize(&u).unwrap(), std::fs::canonicalize(&a).unwrap()];
        let p = plan(&paths, &[su.to_string(), sa.to_string()]).unwrap();
        assert!(p.sources[0].contains("await hostGet(k)"), "{}", p.sources[0]);
        assert!(p.sources[1].contains("export async function top"), "{}", p.sources[1]);
        assert!(p.sources[1].contains("return await u[key](k)"), "{}", p.sources[1]);
        let _ = std::fs::remove_dir_all(&d);
    }

    #[test]
    fn export_star_as_namespace_call_propagates_await() {
        let d = tmp("staras");
        let u = d.join("u.ts");
        let a = d.join("a.ts");
        let b = d.join("b.ts");
        let su = "export function leaf(k: string): string { return hostGet(k); }\n";
        let sa = "export * as u from \"./u\";\n";
        let sb = "import { u } from \"./a\";\nexport function top(k: string): string { return u.leaf(k); }\n";
        for (p, s) in [(&u, su), (&a, sa), (&b, sb)] {
            std::fs::write(p, s).unwrap();
        }
        let paths = [&u, &a, &b].iter().map(|p| std::fs::canonicalize(p).unwrap()).collect::<Vec<_>>();
        let p = plan(&paths, &[su.to_string(), sa.to_string(), sb.to_string()]).unwrap();
        assert!(p.sources[2].contains("export async function top"), "{}", p.sources[2]);
        assert!(p.sources[2].contains("await u.leaf(k)"), "{}", p.sources[2]);
        let _ = std::fs::remove_dir_all(&d);
    }

    #[test]
    fn type_only_export_star_as_is_not_a_runtime_namespace() {
        let d = tmp("typestaras");
        let u = d.join("u.ts");
        let a = d.join("a.ts");
        let b = d.join("b.ts");
        let su = "export function leaf(k: string): string { return hostGet(k); }\n";
        let sa = "export type * as u from \"./u\";\n";
        let sb = "import { u } from \"./a\";\nexport function top(k: string): string { return u.leaf(k); }\n";
        for (p, s) in [(&u, su), (&a, sa), (&b, sb)] {
            std::fs::write(p, s).unwrap();
        }
        let paths = [&u, &a, &b]
            .iter()
            .map(|p| std::fs::canonicalize(p).unwrap())
            .collect::<Vec<_>>();
        let p = plan(&paths, &[su.to_string(), sa.to_string(), sb.to_string()]).expect("plan");
        assert!(!p.sources[2].contains("await u.leaf"), "type-only namespace is not a runtime callee: {}", p.sources[2]);
        assert!(!p.sources[2].contains("async function top"), "{}", p.sources[2]);
        assert!(p.awakened.contains(&(0, "leaf".to_string())));
        let _ = std::fs::remove_dir_all(&d);
    }

    #[test]
    fn computed_object_key_is_awaitable() {
        let d = tmp("objkey");
        let src = "export function top(k: string): any { return { [hostKey()]: 1 }; }\n";
        let p = one(&d, "a.ts", src);
        assert!(p.sources[0].contains("[await hostKey()]"), "{}", p.sources[0]);
        assert!(p.sources[0].contains("export async function top"), "{}", p.sources[0]);
        let _ = std::fs::remove_dir_all(&d);
    }

    #[test]
    fn nested_function_expression_does_not_mark_local_bindings() {
        let d = tmp("nestedfn");
        // `cb` inside the arrow shadows the async exported `cb` with a plain string; it must not
        // be treated as a function binding (which would trigger a false 4b value-use error).
        let src = "export function cb(k: string): string { return hostGet(k); }\n\
                   export function top(k: string): string {\n\
                   \x20 const f = () => { const cb = k; return cb; };\n\
                   \x20 return f();\n\
                   }\n";
        let p = one(&d, "a.ts", src);
        assert!(p.sources[0].contains("async function cb"), "{}", p.sources[0]);
        assert!(p.sources[0].contains("const cb = k; return cb;"), "{}", p.sources[0]);
        let _ = std::fs::remove_dir_all(&d);
    }

    #[test]
    fn tagged_template_host_call_is_awaited() {
        let d = tmp("tagged");
        let src = "export function top(k: string): string { return hostTag`${k}`; }\n";
        let p = one(&d, "a.ts", src);
        assert!(p.sources[0].contains("await hostTag`${k}`"), "{}", p.sources[0]);
        assert!(p.sources[0].contains("Promise<string>"), "{}", p.sources[0]);
        let _ = std::fs::remove_dir_all(&d);
    }

    #[test]
    fn reexport_barrels_propagate_async_to_callers() {
        let d = tmp("reexports");
        let a = d.join("a.ts");
        let b = d.join("b.ts");
        let c = d.join("c.ts");
        let e = d.join("e.ts");
        let f = d.join("f.ts");
        let sa = "export function read(k: string): string { return hostGet(k); }\n";
        let sb = "export * from \"./a\";\n";
        let sc = "import { read } from \"./b\";\nexport function top(k: string): string { return read(k); }\n";
        let se = "export { read as textRead } from \"./a\";\n";
        let sf = "import { textRead } from \"./e\";\nexport function top2(k: string): string { return textRead(k); }\n";
        for (p, s) in [(&a, sa), (&b, sb), (&c, sc), (&e, se), (&f, sf)] {
            std::fs::write(p, s).unwrap();
        }
        let paths = [&a, &b, &c, &e, &f]
            .iter()
            .map(|p| std::fs::canonicalize(p).unwrap())
            .collect::<Vec<_>>();
        let p = plan(
            &paths,
            &[sa.to_string(), sb.to_string(), sc.to_string(), se.to_string(), sf.to_string()],
        )
        .expect("plan");
        assert!(p.sources[2].contains("async function top"), "{}", p.sources[2]);
        assert!(p.sources[2].contains("await read(k)"), "{}", p.sources[2]);
        assert!(p.sources[4].contains("async function top2"), "{}", p.sources[4]);
        assert!(p.sources[4].contains("await textRead(k)"), "{}", p.sources[4]);
        assert!(p.awakened.contains(&(2, "top".to_string())));
        assert!(p.awakened.contains(&(4, "top2".to_string())));
        let _ = std::fs::remove_dir_all(&d);
    }

    #[test]
    fn cyclic_reexports_fail_closed_without_hanging() {
        let d = tmp("reexportcycle");
        let a = d.join("a.ts");
        let b = d.join("b.ts");
        let sa = "export * from \"./b\";\nexport function read(k: string): string { return hostGet(k); }\n";
        let sb = "export * from \"./a\";\n";
        std::fs::write(&a, sa).unwrap();
        std::fs::write(&b, sb).unwrap();
        let paths = vec![std::fs::canonicalize(&a).unwrap(), std::fs::canonicalize(&b).unwrap()];
        let p = plan(&paths, &[sa.to_string(), sb.to_string()]).expect("plan");
        assert!(p.sources[0].contains("async function read"), "{}", p.sources[0]);
        let _ = std::fs::remove_dir_all(&d);
    }

    #[test]
    fn for_init_and_update_host_calls_are_awaited() {
        let d = tmp("forinit");
        let src = "export function f(): void { for (hostInit(); false; hostStep()) { break; } }\n";
        let p = one(&d, "a.ts", src);
        assert!(p.sources[0].contains("async function f"), "{}", p.sources[0]);
        assert!(p.sources[0].contains("for (await hostInit(); false; await hostStep())"), "{}", p.sources[0]);
        assert_eq!(p.awaits, 2);
        let _ = std::fs::remove_dir_all(&d);
    }

    #[test]
    fn host_call_used_as_member_object_is_parenthesized() {
        let d = tmp("memberobj");
        let src = "export function f(m: string): any {\n\
                     const a = hostGet(m).length;\n\
                     const b = hostGet(m)[0];\n\
                     const c = hostGet(m).trim();\n\
                     const e = hostGet(m)?.length;\n\
                     const g = hostGet(m) ** 2;\n\
                     const h = 2 ** hostGet(m);\n\
                     const k = hostTag`${m}`.length;\n\
                     return [a, b, c, e, g, h, k];\n\
                   }\n";
        let p = one(&d, "a.ts", src);
        let out = &p.sources[0];
        for expected in [
            "(await hostGet(m)).length",
            "(await hostGet(m))[0]",
            "(await hostGet(m)).trim()",
            "(await hostGet(m))?.length",
            "(await hostGet(m)) ** 2",
            "2 ** await hostGet(m)",
            "(await hostTag`${m}`).length",
        ] {
            assert!(out.contains(expected), "missing `{expected}` in:\n{out}");
        }
        assert_eq!(p.awaits, 7, "{out}");
        let _ = std::fs::remove_dir_all(&d);
    }

    #[test]
    fn async_call_used_as_call_callee_is_parenthesized() {
        let d = tmp("callcallee");
        let src = "const getTag = async (k: string): Promise<any> => {\n\
                     const s = hostGet(k);\n\
                     return (t: any) => s + t[0];\n\
                   };\n\
                   const makeCtor = async (k: string): Promise<any> => {\n\
                     const s = hostGet(k);\n\
                     return class { value = s.length; };\n\
                   };\n\
                   const make = async (k: string): Promise<(x: number) => number> => {\n\
                     const s = hostGet(k);\n\
                     return (x: number) => x + s.length;\n\
                   };\n\
                   export function f(m: string): any {\n\
                     const a = make(m)(1);\n\
                     const b = getTag(m)`x`;\n\
                     const c = new (makeCtor(m))();\n\
                     return [a, b, c];\n\
                   }\n";
        let p = one(&d, "a.ts", src);
        let out = &p.sources[0];
        for expected in [
            "const a = (await make(m))(1);",
            "const b = (await getTag(m))`x`;",
            "const c = new (await makeCtor(m))();",
        ] {
            assert!(out.contains(expected), "missing `{expected}` in:\n{out}");
        }
        let _ = std::fs::remove_dir_all(&d);
    }

    #[test]
    fn awaited_call_inside_optional_chain_is_parenthesized() {
        let d = tmp("optchain");
        let src = "export function f(m: string): any {\n\
                     const a = hostGet(m)?.();\n\
                     const b = hostGet(m)?.[0];\n\
                     const c = hostGet(m)?.trim();\n\
                     return [a, b, c];\n\
                   }\n";
        let p = one(&d, "a.ts", src);
        let out = &p.sources[0];
        for expected in [
            "(await hostGet(m))?.()",
            "(await hostGet(m))?.[0]",
            "(await hostGet(m))?.trim()",
        ] {
            assert!(out.contains(expected), "missing `{expected}` in:\n{out}");
        }
        assert_eq!(p.awaits, 3, "{out}");
        let _ = std::fs::remove_dir_all(&d);
    }

    #[test]
    fn host_call_in_throw_statement_is_awaited() {
        let d = tmp("throwstmt");
        let src = "export function f(m: string): never {\n\
                     if (m) throw hostGet(m);\n\
                     throw hostGet(m).message;\n\
                   }\n";
        let p = one(&d, "a.ts", src);
        let out = &p.sources[0];
        assert!(out.contains("throw await hostGet(m);"), "{out}");
        assert!(out.contains("throw (await hostGet(m)).message;"), "{out}");
        assert_eq!(p.awaits, 2, "{out}");
        let _ = std::fs::remove_dir_all(&d);
    }
}
