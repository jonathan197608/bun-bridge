//! Which exports are internal: an export that another file in the scan set imports is an
//! implementation detail, not part of the bridge surface, so it is not registered as a method.
//!
//! Everything here reads the AST (import/export declarations and namespace member access), never
//! raw bytes, so comments, strings, template literals and `import type` need no special casing.
//! Only relative / absolute specifiers are resolved; bare package names and aliases are not ours.
//! Extension-less specifiers try `.ts`, `.js` and `/index.*`; a `.js` specifier also tries the
//! matching `.ts`, which is what `NodeNext` style sources write.

use std::collections::{HashMap, HashSet};
use std::path::{Path, PathBuf};

use oxc_allocator::Allocator;
use oxc_ast::ast::*;
use oxc_ast_visit::{walk, Visit};
use oxc_semantic::{ReferenceId, SemanticBuilder, SymbolId};

use crate::ast;

/// Marker for "the whole module is pulled in" (`export * from`).
pub const ALL: &str = "*";

/// One import or re-export statement
#[derive(Default)]
struct Ref {
    spec: String,
    /// Named bindings (`import { a, b as c }`, `export { a } from`)
    names: Vec<String>,
    /// Namespace binding (`import * as ns from`)
    ns: Option<String>,
    /// `export * from`
    star: bool,
}

/// Runtime import/re-export specifiers of one file with their string-literal spans (`start..end`, including quotes).
/// Covers static import/export declarations plus static-analyzable `import("...")` and `require("...")`:
/// Bun bundles those into the child too, so readonly-global write scanning and mirrored-tree
/// specifier rewriting must see them (otherwise a dynamic import of an out-of-tree module bypasses
/// both checks).
pub(crate) fn specifiers_with_spans(path: &Path, src: &str) -> Result<Vec<(String, u32, u32)>, String> {
    let alloc = Allocator::default();
    let program = ast::parse(&alloc, path, src)?;
    let mut out = Vec::new();
    for stmt in &program.body {
        let source = match stmt {
            Statement::ImportDeclaration(d) if !d.import_kind.is_type() => Some(&d.source),
            Statement::ExportFromDeclaration(d) if !d.export_kind.is_type() => Some(&d.source),
            Statement::ExportAllDeclaration(d) if !d.export_kind.is_type() => Some(&d.source),
            _ => None,
        };
        if let Some(s) = source {
            out.push((
                s.value.as_str().unwrap_or_default().to_string(),
                s.span.start,
                s.span.end,
            ));
        }
    }
    // Only a free (unbound or ambient-declared) `require` is Bun's module loader. A local
    // `function require(...)` / `const require = ...` / parameter shadowing it is ordinary code,
    // and treating its string argument as a module specifier would rewrite user data or pull
    // unrelated files into the readonly-global write scan set.
    let sem = SemanticBuilder::new().build(&program);
    let scoping = sem.semantic.scoping();
    let mut unresolved: std::collections::HashSet<ReferenceId> = scoping
        .root_unresolved_references()
        .values()
        .flatten()
        .copied()
        .collect();
    let mut ambient_require: std::collections::HashSet<SymbolId> = std::collections::HashSet::new();
    for stmt in &program.body {
        match stmt {
            Statement::VariableDeclaration(d) if d.declare => {
                for decl in &d.declarations {
                    if let BindingPattern::BindingIdentifier(id) = &decl.id {
                        if id.name == "require" {
                            if let Some(sym) = id.symbol_id.get() {
                                ambient_require.insert(sym);
                            }
                        }
                    }
                }
            }
            Statement::FunctionDeclaration(f) if f.declare => {
                if f.id.as_ref().is_some_and(|id| id.name == "require") {
                    if let Some(Some(sym)) = f.id.as_ref().map(|id| id.symbol_id.get()) {
                        ambient_require.insert(sym);
                    }
                }
            }
            _ => {}
        }
    }
    for sym in ambient_require {
        unresolved.extend(scoping.get_resolved_reference_ids(sym).iter().copied());
    }
    struct DynamicSpecs<'a> {
        out: &'a mut Vec<(String, u32, u32)>,
        unresolved: &'a std::collections::HashSet<ReferenceId>,
    }
    impl<'a> DynamicSpecs<'a> {
        fn push(&mut self, value: String, span: oxc_span::Span) {
            self.out.push((value, span.start, span.end));
        }
        fn push_expr(&mut self, e: &Expression<'a>) {
            match e {
                Expression::StringLiteral(s) => {
                    self.push(s.value.as_str().unwrap_or_default().to_string(), s.span.clone());
                }
                // A no-substitution template is exactly as static as a string literal. Missing
                // it lets `import(\`./outside.ts\`)` bypass dependency scanning and specifier rewriting.
                Expression::TemplateLiteral(t) if t.expressions.is_empty() => {
                    if let Some(cooked) = t.quasis[0].value.cooked.as_ref().and_then(|v| v.as_str()) {
                        self.push(cooked.to_string(), t.span.clone());
                    }
                }
                _ => {}
            }
        }
    }
    impl<'a> Visit<'a> for DynamicSpecs<'a> {
        fn visit_import_expression(&mut self, e: &ImportExpression<'a>) {
            self.push_expr(&e.source);
            walk::walk_import_expression(self, e);
        }
        fn visit_call_expression(&mut self, e: &CallExpression<'a>) {
            if let Expression::Identifier(id) = &e.callee {
                if id.name == "require"
                    && id.reference_id.get().is_some_and(|rid| self.unresolved.contains(&rid))
                {
                    if let Some(arg) = e.arguments.first().and_then(|a| a.as_expression()) {
                        self.push_expr(arg);
                    }
                }
            }
            walk::walk_call_expression(self, e);
        }
    }
    let mut v = DynamicSpecs { out: &mut out, unresolved: &unresolved };
    v.visit_program(&program);
    out.sort_by_key(|(_, start, _)| *start);
    Ok(out)
}

/// (file, exported name) pairs that are used by another file. `ALL` means every export of that file.
pub fn referenced(files: &[PathBuf]) -> Result<HashSet<(PathBuf, String)>, String> {
    let known: HashSet<&PathBuf> = files.iter().collect();
    let mut parsed: Vec<(PathBuf, String, Vec<Ref>)> = Vec::with_capacity(files.len());
    for f in files {
        let src = std::fs::read_to_string(f).map_err(|e| format!("{}: {e}", f.display()))?;
        let refs = parse_imports(f, &src)?;
        parsed.push((f.clone(), src, refs));
    }
    // `export * as ns from "./m"` binds `ns` to the whole module `./m` for importers.
    let mut reexports: HashMap<(PathBuf, String), PathBuf> = HashMap::new();
    for (f, src, _) in &parsed {
        for (name, target) in export_namespace_stars(f, src)? {
            reexports.insert((f.clone(), name), target);
        }
    }
    let mut out: HashSet<(PathBuf, String)> = HashSet::new();
    for (f, src, refs) in &parsed {
        for r in refs {
            let Some(target) = resolve(f, &r.spec) else {
                continue;
            };
            if !known.contains(&target) {
                continue;
            }
            for n in &r.names {
                out.insert((target.clone(), n.clone()));
                // `import { u } from "./a"` where `a` re-exports `* as u from "./m"`:
                // `u.leaf` in this file is internal to `m`.
                if let Some(real) = reexports.get(&(target.clone(), n.clone())) {
                    if known.contains(real) {
                        for m in ns_members(f, src, n)? {
                            out.insert((real.clone(), m));
                        }
                    }
                }
            }
            if r.star {
                out.insert((target.clone(), ALL.to_string()));
            }
            if let Some(ns) = &r.ns {
                for m in ns_members(f, src, ns)? {
                    out.insert((target.clone(), m));
                }
            }
        }
    }
    Ok(out)
}

/// All runtime source files reachable from `files` through static relative/absolute imports and
/// re-exports. Used by checks that must see the whole child program (for example readonly-global
/// write scanning), not only the files under the entry directory. Cycles are visited once.
pub fn dependency_files(files: &[PathBuf]) -> Result<Vec<PathBuf>, String> {
    use std::collections::VecDeque;
    let mut seen = std::collections::HashSet::new();
    let mut queue = VecDeque::new();
    for f in files {
        let p = std::fs::canonicalize(f).unwrap_or_else(|_| f.clone());
        if seen.insert(p.clone()) {
            queue.push_back(p);
        }
    }
    let mut out = Vec::new();
    while let Some(file) = queue.pop_front() {
        let src = std::fs::read_to_string(&file)
            .map_err(|e| format!("{}: {e}", file.display()))?;
        for (spec, _, _) in specifiers_with_spans(&file, &src)? {
            let Some(target) = resolve(&file, &spec) else { continue };
            let ext = target.extension().and_then(|e| e.to_str());
            let name = target.file_name().and_then(|n| n.to_str()).unwrap_or_default();
            if !matches!(ext, Some("ts" | "tsx" | "js" | "jsx" | "mts" | "cts" | "mjs" | "cjs"))
                || name.ends_with(".d.ts")
                || name.ends_with(".d.mts")
                || name.ends_with(".d.cts")
            {
                continue;
            }
            if seen.insert(target.clone()) {
                queue.push_back(target);
            }
        }
        out.push(file);
    }
    out.sort();
    Ok(out)
}

/// `export * as ns from "./m"` declarations of one file: (exported name, resolved module)
fn export_namespace_stars(path: &Path, src: &str) -> Result<Vec<(String, PathBuf)>, String> {
    let alloc = Allocator::default();
    let program = ast::parse(&alloc, path, src)?;
    let mut out = Vec::new();
    for stmt in &program.body {
        if let Statement::ExportAllDeclaration(d) = stmt {
            if d.export_kind.is_type() {
                continue;
            }
            if let Some(exported) = &d.exported {
                if let Some(target) =
                    resolve(path, d.source.value.as_str().unwrap_or_default())
                {
                    out.push((module_name(exported), target));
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

/// Import / re-export statements of one file, straight from the module-level AST
fn parse_imports(path: &Path, src: &str) -> Result<Vec<Ref>, String> {
    let alloc = Allocator::default();
    let program = ast::parse(&alloc, path, src)?;
    let mut out = Vec::new();
    for stmt in &program.body {
        match stmt {
            // `import x, { a as b } , * as ns from "./m"` and `import "./m"`
            Statement::ImportDeclaration(d) => {
                // `import type { A } from` is erased at runtime
                if d.import_kind.is_type() {
                    continue;
                }
                let mut r = Ref {
                    spec: d.source.value.as_str().unwrap_or_default().to_string(),
                    ..Default::default()
                };
                for s in d.specifiers.iter().flatten() {
                    match s {
                        ImportDeclarationSpecifier::ImportSpecifier(i) => {
                            if i.import_kind.is_type() {
                                continue;
                            }
                            r.names.push(module_name(&i.imported));
                        }
                        ImportDeclarationSpecifier::ImportDefaultSpecifier(_) => {}
                        ImportDeclarationSpecifier::ImportNamespaceSpecifier(n) => {
                            r.ns = Some(n.local.name.to_string());
                        }
                    }
                }
                out.push(r);
            }
            // `export { a, b as c } from "./m"`
            Statement::ExportFromDeclaration(d) => {
                if d.export_kind.is_type() {
                    continue;
                }
                let mut r = Ref {
                    spec: d.source.value.as_str().unwrap_or_default().to_string(),
                    ..Default::default()
                };
                for s in &d.specifiers {
                    if s.export_kind.is_type() {
                        continue;
                    }
                    r.names.push(module_name(&s.local));
                }
                out.push(r);
            }
            // `export * from "./m"` or `export * as ns from "./m"` (`export type *` is erased)
            Statement::ExportAllDeclaration(d) => {
                if d.export_kind.is_type() {
                    continue;
                }
                let mut r = Ref {
                    spec: d.source.value.as_str().unwrap_or_default().to_string(),
                    star: d.exported.is_none(),
                    ..Default::default()
                };
                if let Some(exported) = &d.exported {
                    r.ns = Some(module_name(exported));
                }
                out.push(r);
            }
            _ => {}
        }
    }
    Ok(out)
}

fn module_name(n: &ModuleExportName<'_>) -> String {
    match n {
        ModuleExportName::IdentifierName(i) => i.name.to_string(),
        ModuleExportName::IdentifierReference(i) => i.name.to_string(),
        ModuleExportName::StringLiteral(s) => {
            s.value.as_str().unwrap_or_default().to_string()
        }
    }
}

/// Members touched through a namespace binding (`ns.foo`, `const { foo } = ns`), from AST nodes
fn ns_members(path: &Path, src: &str, ns: &str) -> Result<Vec<String>, String> {
    struct Members {
        refs: HashSet<ReferenceId>,
        out: Vec<String>,
    }
    impl<'a> Members {
        fn is_namespace(&self, id: &IdentifierReference<'a>) -> bool {
            id.reference_id.get().is_some_and(|rid| self.refs.contains(&rid))
        }
        fn binding_key(&mut self, p: &BindingProperty<'a>) {
            if p.computed {
                self.out.push(ALL.to_string());
                return;
            }
            match &p.key {
                PropertyKey::StaticIdentifier(i) => self.out.push(i.name.to_string()),
                PropertyKey::StringLiteral(s) => {
                    self.out.push(s.value.as_str().unwrap_or_default().to_string())
                }
                _ => self.out.push(ALL.to_string()),
            }
        }
    }
    impl<'a> Visit<'a> for Members {
        fn visit_member_expression(&mut self, m: &MemberExpression<'a>) {
            match m {
                MemberExpression::StaticMemberExpression(s) => {
                if let Expression::Identifier(o) = &s.object {
                    if self.is_namespace(o) {
                        self.out.push(s.property.name.to_string());
                    }
                }
                }
                MemberExpression::ComputedMemberExpression(c) => {
                    if let Expression::Identifier(o) = &c.object {
                        if self.is_namespace(o) {
                            // `u["leaf"]` names one member; `u[key]` may touch any export.
                            match &c.expression {
                                Expression::StringLiteral(s) => {
                                    self.out.push(s.value.as_str().unwrap_or_default().to_string())
                                }
                                _ => self.out.push(ALL.to_string()),
                            }
                        }
                    }
                }
                _ => {}
            }
            walk::walk_member_expression(self, m);
        }
        fn visit_variable_declarator(&mut self, d: &VariableDeclarator<'a>) {
            if let (BindingPattern::ObjectPattern(op), Some(Expression::Identifier(o))) =
                (&d.id, &d.init)
            {
                if self.is_namespace(o) {
                    for p in &op.properties {
                        self.binding_key(p);
                    }
                    if op.rest.is_some() {
                        self.out.push(ALL.to_string());
                    }
                }
            }
            walk::walk_variable_declarator(self, d);
        }
    }

    let alloc = Allocator::default();
    let program = ast::parse(&alloc, path, src)?;
    let sem = SemanticBuilder::new().build(&program);
    let scoping = sem.semantic.scoping();
    // Resolve the module-level namespace binding once. Comparing names alone misclassifies
    // parameters/locals that shadow it and can silently remove a real export from the bridge.
    let refs = scoping
        .symbol_ids()
        .find(|sym| {
            scoping.symbol_name(*sym) == ns
                && scoping.symbol_scope_id(*sym) == scoping.root_scope_id()
        })
        .map(|sym| scoping.get_resolved_reference_ids(sym).iter().copied().collect())
        .unwrap_or_default();
    let mut v = Members { refs, out: Vec::new() };
    v.visit_program(&program);
    Ok(v.out)
}

pub(crate) fn resolve(from: &Path, spec: &str) -> Option<PathBuf> {
    if !(spec.starts_with('.') || spec.starts_with('/')) {
        return None; // bare package name or alias: not part of the scan set
    }
    let base = if spec.starts_with('/') {
        PathBuf::from(spec)
    } else {
        from.parent()?.join(spec)
    };
    const EXTS: &[&str] = &["ts", "tsx", "js", "jsx", "mts", "cts", "mjs", "cjs"];
    let mut cands: Vec<PathBuf> = Vec::new();
    if base.extension().is_some() {
        cands.push(base.clone());
        // NodeNext writes `./api.js` for a `./api.ts` source (and likewise for mjs/cjs/jsx)
        let alt = match base.extension().and_then(|e| e.to_str()) {
            Some("js") => Some("ts"),
            Some("jsx") => Some("tsx"),
            Some("mjs") => Some("mts"),
            Some("cjs") => Some("cts"),
            _ => None,
        };
        if let Some(alt) = alt {
            cands.push(base.with_extension(alt));
        }
    } else {
        for ext in EXTS {
            let mut p = base.as_os_str().to_owned();
            p.push(".");
            p.push(ext);
            cands.push(PathBuf::from(p));
        }
        for ext in EXTS {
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
    fn shadowed_namespace_does_not_hide_real_exports() {
        let d = tmp("nsshadow");
        std::fs::write(
            d.join("util.ts"),
            "export function leaf(a: number): number { return a }\n",
        )
        .unwrap();
        std::fs::write(
            d.join("api.ts"),
            "import * as u from \"./util\";\n\
             export function top(a: number): number {\n\
               const inner = (u: { leaf: (n: number) => number }) => u.leaf(a);\n               return inner({ leaf: (n) => n });\n             }\n",
        )
        .unwrap();
        let files = vec![
            std::fs::canonicalize(d.join("util.ts")).unwrap(),
            std::fs::canonicalize(d.join("api.ts")).unwrap(),
        ];
        let set = referenced(&files).unwrap();
        assert!(!is_internal(&set, &files[0], "leaf"), "a parameter shadow must not hide the export: {set:?}");
        let _ = std::fs::remove_dir_all(&d);
    }

    #[test]
    fn shadowed_namespace_destructuring_does_not_hide_real_exports() {
        let d = tmp("nsdestrshadow");
        std::fs::write(
            d.join("util.ts"),
            "export function leaf(a: number): number { return a }\n",
        )
        .unwrap();
        std::fs::write(
            d.join("api.ts"),
            "import * as u from \"./util\";\n\
             export function top(a: number): number {\n\
               const inner = (u: { leaf: number }) => { const { leaf } = u; return leaf; };\n\
               return a + inner({ leaf: 1 });\n             }\n",
        )
        .unwrap();
        let files = vec![
            std::fs::canonicalize(d.join("util.ts")).unwrap(),
            std::fs::canonicalize(d.join("api.ts")).unwrap(),
        ];
        let set = referenced(&files).unwrap();
        assert!(!is_internal(&set, &files[0], "leaf"), "a shadowed destructuring source must not hide the export: {set:?}");
        let _ = std::fs::remove_dir_all(&d);
    }

    #[test]
    fn namespace_destructuring_hides_members() {
        let d = tmp("nsdestr");
        std::fs::write(
            d.join("util.ts"),
            "export function used(a: number): number { return a }\nexport function untouched(a: number): number { return a }\n",
        )
        .unwrap();
        std::fs::write(
            d.join("api.ts"),
            "import * as u from \"./util\";\nconst { used, untouched: alias } = u;\nexport function add(a: number): number { return used(a) + alias(a); }\n",
        )
        .unwrap();
        let files = vec![
            std::fs::canonicalize(d.join("util.ts")).unwrap(),
            std::fs::canonicalize(d.join("api.ts")).unwrap(),
        ];
        let set = referenced(&files).unwrap();
        assert!(is_internal(&set, &files[0], "used"), "{set:?}");
        assert!(is_internal(&set, &files[0], "untouched"), "{set:?}");
        let _ = std::fs::remove_dir_all(&d);
    }

    #[test]
    fn namespace_rest_destructuring_hides_everything() {
        let d = tmp("nsrest");
        std::fs::write(d.join("util.ts"), "export function used(a: number): number { return a }\n").unwrap();
        std::fs::write(
            d.join("api.ts"),
            "import * as u from \"./util\";\nconst { ...rest } = u;\nexport function add(a: number): number { return rest.used(a); }\n",
        )
        .unwrap();
        let files = vec![
            std::fs::canonicalize(d.join("util.ts")).unwrap(),
            std::fs::canonicalize(d.join("api.ts")).unwrap(),
        ];
        let set = referenced(&files).unwrap();
        assert!(is_internal(&set, &files[0], "used"), "{set:?}");
        let _ = std::fs::remove_dir_all(&d);
    }

    #[test]
    fn type_only_imports_and_comments_do_not_hide() {
        let d = tmp("typeonly");
        std::fs::write(d.join("util.ts"), "export function helper(a: number): number { return a }\n")
            .unwrap();
        std::fs::write(
            d.join("api.ts"),
            "// import { helper } from \"./util\";\n\
             /* import { helper } from \"./util\"; */\n\
             import type { helper } from \"./util\";\n\
             const s = \"import { helper } from './util'\";\n\
             export function add(a: number): number { return a }\n",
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
    fn alias_and_default_imports() {
        let d = tmp("alias");
        std::fs::write(
            d.join("util.ts"),
            "export function helper(a: number): number { return a }\nexport function other(a: number): number { return a }\n",
        )
        .unwrap();
        std::fs::write(
            d.join("api.ts"),
            "import { helper as h } from \"./util\";\nexport function add(a: number): number { return h(a) }\n",
        )
        .unwrap();
        let files = vec![
            std::fs::canonicalize(d.join("util.ts")).unwrap(),
            std::fs::canonicalize(d.join("api.ts")).unwrap(),
        ];
        let set = referenced(&files).unwrap();
        assert!(is_internal(&set, &files[0], "helper"), "{set:?}");
        assert!(!is_internal(&set, &files[0], "other"), "{set:?}");
        let _ = std::fs::remove_dir_all(&d);
    }

    #[test]
    fn computed_namespace_member_hides_members() {
        let d = tmp("computed");
        std::fs::write(
            d.join("util.ts"),
            "export function leaf(a: number): number { return a }\nexport function other(a: number): number { return a }\n",
        )
        .unwrap();
        std::fs::write(
            d.join("api.ts"),
            "import * as u from \"./util\";\nexport function top(a: number): number { return u[\"leaf\"](a) }\n",
        )
        .unwrap();
        let files = vec![
            std::fs::canonicalize(d.join("util.ts")).unwrap(),
            std::fs::canonicalize(d.join("api.ts")).unwrap(),
        ];
        let set = referenced(&files).unwrap();
        assert!(is_internal(&set, &files[0], "leaf"), "{set:?}");
        assert!(!is_internal(&set, &files[0], "other"), "{set:?}");
        let _ = std::fs::remove_dir_all(&d);
    }

    #[test]
    fn namespace_reexport_hides_only_used_members() {
        let d = tmp("staras");
        std::fs::write(
            d.join("util.ts"),
            "export function leaf(a: number): number { return a }\nexport function other(a: number): number { return a }\n",
        )
        .unwrap();
        std::fs::write(d.join("a.ts"), "export * as u from \"./util\";\n").unwrap();
        std::fs::write(
            d.join("b.ts"),
            "import { u } from \"./a\";\nexport function top(a: number): number { return u.leaf(a) }\n",
        )
        .unwrap();
        let files = vec![
            std::fs::canonicalize(d.join("util.ts")).unwrap(),
            std::fs::canonicalize(d.join("a.ts")).unwrap(),
            std::fs::canonicalize(d.join("b.ts")).unwrap(),
        ];
        let set = referenced(&files).unwrap();
        assert!(is_internal(&set, &files[0], "leaf"), "{set:?}");
        assert!(!is_internal(&set, &files[0], "other"), "{set:?}");
        assert!(is_internal(&set, &files[1], "u"), "{set:?}");
        let _ = std::fs::remove_dir_all(&d);
    }

    #[test]
    fn shadowed_require_is_not_a_module_specifier() {
        let p = PathBuf::from("a.ts");
        let shadowed = "function require(p: string): string { return p; }\n\
                        export const s = require(\"./business.ts\");\n";
        let specs = specifiers_with_spans(&p, shadowed).unwrap();
        assert!(specs.is_empty(), "local require must not be treated as an import: {specs:?}");

        let shadowed_param = "export function f(require: (s: string) => string): string {\n\
                              return require(\"./business.ts\");\n}\n";
        assert!(specifiers_with_spans(&p, shadowed_param).unwrap().is_empty());

        let ambient = "declare function require(s: string): any;\n\
                       const r = require(\"./real.ts\");\n\
                       const d = import(\"./dyn.ts\");\n";
        let specs = specifiers_with_spans(&p, ambient).unwrap();
        assert_eq!(specs.len(), 2, "{specs:?}");
        assert_eq!(specs[0].0, "./real.ts");
        assert_eq!(specs[1].0, "./dyn.ts");
    }

    #[test]
    fn static_template_dynamic_imports_are_module_specifiers() {
        let p = PathBuf::from("a.ts");
        let src = "const a = import(`./dyn.ts`);\n\
                   const b = require(`./req.ts`);\n\
                   const c = import(`./${name}.ts`);\n";
        let specs = specifiers_with_spans(&p, src).unwrap();
        assert_eq!(specs.len(), 2, "only no-substitution templates are static: {specs:?}");
        assert_eq!(specs[0].0, "./dyn.ts");
        assert_eq!(specs[1].0, "./req.ts");
    }

    #[test]
    fn type_only_star_reexport_does_not_hide_runtime_exports() {
        let d = tmp("typestar");
        std::fs::write(d.join("a.ts"), "export function one(a: number): number { return a }\n")
            .unwrap();
        std::fs::write(d.join("index.ts"), "export type * from \"./a\";\n").unwrap();
        std::fs::write(d.join("ns.ts"), "export type * as u from \"./a\";\n").unwrap();
        let files = vec![
            std::fs::canonicalize(d.join("a.ts")).unwrap(),
            std::fs::canonicalize(d.join("index.ts")).unwrap(),
            std::fs::canonicalize(d.join("ns.ts")).unwrap(),
        ];
        let set = referenced(&files).unwrap();
        assert!(!is_internal(&set, &files[0], "one"), "type-only star must not hide runtime exports: {set:?}");
        let _ = std::fs::remove_dir_all(&d);
    }
}
