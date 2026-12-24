//! Static check for reassignment of parent-pushed read-only globals in the child's JS/TS sources.
//!
//! The parent decides the read-only global names at runtime (HI negotiation), while the child is
//! compiled ahead of time. So instead of knowing the names at build time, the build records every
//! write to a *free* (unbound) global identifier, plus writes through `globalThis.<name>` /
//! `globalThis[<expr>]` and `delete`, into `entry.ts`. At HI the child intersects that list with
//! the parent's read-only globals and fails closed on any overlap.
//!
//! Resolution uses oxc's semantic scopes, so local variables, parameters, imports, catch bindings,
//! block-scoped shadowing and `declare` ambient declarations never cause false positives.

use std::collections::HashSet;
use std::path::{Path, PathBuf};

use oxc_allocator::Allocator;
use oxc_ast::ast::*;
use oxc_ast_visit::{walk, Visit};
use oxc_semantic::{ReferenceId, SemanticBuilder, SymbolId};
use oxc_span::GetSpan;
use oxc_syntax::scope::ScopeFlags;

use crate::ast;

/// Wildcard entry: a dynamic `globalThis[key] = ...` can write any global, so it conflicts with
/// every read-only global pushed by the parent (but is harmless when none are pushed).
pub const GLOBAL_WRITE_ANY: &str = "*";

/// One write to a free global in child source, used for diagnostics when the HI check fails.
#[derive(Clone, Debug, PartialEq, Eq, PartialOrd, Ord)]
pub struct GlobalWrite {
    pub name: String,
    pub file: String,
    pub line: u32,
    pub column: u32,
}

/// Collect free-global writes across `sources` (parallel to `paths`).
pub fn global_writes(paths: &[PathBuf], sources: &[String]) -> Result<Vec<GlobalWrite>, String> {
    let mut out = Vec::new();
    for (path, src) in paths.iter().zip(sources.iter()) {
        collect_file(path, src, &mut out)?;
    }
    out.sort();
    out.dedup();
    Ok(out)
}

fn collect_file(path: &Path, src: &str, out: &mut Vec<GlobalWrite>) -> Result<(), String> {
    let alloc = Allocator::default();
    let program = ast::parse(&alloc, path, src)?;
    let sem = SemanticBuilder::new().build(&program);
    let scoping = sem.semantic.scoping();
    let mut unresolved: HashSet<ReferenceId> = scoping
        .root_unresolved_references()
        .values()
        .flatten()
        .copied()
        .collect();
    // `declare const X: ...` creates a semantic binding even though it emits no runtime code;
    // assignments to X still write to the global X. Resolve those references explicitly.
    let mut ambient = AmbientSymbols { syms: HashSet::new() };
    ambient.visit_program(&program);
    for sym in ambient.syms {
        unresolved.extend(scoping.get_resolved_reference_ids(sym).iter().copied());
    }
    let mut lines = vec![0usize];
    for (i, b) in src.bytes().enumerate() {
        if b == b'\n' {
            lines.push(i + 1);
        }
    }
    let mut visitor = Writes {
        unresolved,
        out,
        lines: &lines,
        file: path.to_string_lossy().to_string(),
        in_target: false,
    };
    visitor.visit_program(&program);
    Ok(())
}

/// Semantic symbol ids of ambient (`declare`) declarations: they have no runtime binding, so
/// references to them are references to globals provided by the host.
struct AmbientSymbols {
    syms: HashSet<SymbolId>,
}

fn binding_symbols(p: &BindingPattern<'_>, syms: &mut HashSet<SymbolId>) {
    match p {
        BindingPattern::BindingIdentifier(id) => {
            if let Some(s) = id.symbol_id.get() {
                syms.insert(s);
            }
        }
        BindingPattern::ObjectPattern(o) => {
            for prop in &o.properties {
                binding_symbols(&prop.value, syms);
            }
            if let Some(rest) = &o.rest {
                binding_symbols(&rest.argument, syms);
            }
        }
        BindingPattern::ArrayPattern(a) => {
            for el in a.elements.iter().flatten() {
                binding_symbols(el, syms);
            }
            if let Some(rest) = &a.rest {
                binding_symbols(&rest.argument, syms);
            }
        }
        BindingPattern::AssignmentPattern(a) => binding_symbols(&a.left, syms),
    }
}

impl<'a> Visit<'a> for AmbientSymbols {
    fn visit_variable_declaration(&mut self, d: &VariableDeclaration<'a>) {
        if d.declare {
            for decl in &d.declarations {
                binding_symbols(&decl.id, &mut self.syms);
            }
        }
    }

    fn visit_function(&mut self, f: &Function<'a>, _flags: ScopeFlags) {
        if f.declare {
            if let Some(Some(s)) = f.id.as_ref().map(|id| id.symbol_id.get()) {
                self.syms.insert(s);
            }
        }
    }

    fn visit_class(&mut self, c: &Class<'a>) {
        if c.declare {
            if let Some(Some(s)) = c.id.as_ref().map(|id| id.symbol_id.get()) {
                self.syms.insert(s);
            }
        }
    }
}

/// Peel wrappers that do not change runtime identity, e.g. `(globalThis as any)` or `globalThis!`.
fn unwrap_transparent<'a, 'b>(e: &'b Expression<'a>) -> &'b Expression<'a> {
    let mut cur = e;
    loop {
        cur = match cur {
            Expression::ParenthesizedExpression(p) => &p.expression,
            Expression::TSAsExpression(t) => &t.expression,
            Expression::TSSatisfiesExpression(t) => &t.expression,
            Expression::TSNonNullExpression(t) => &t.expression,
            _ => return cur,
        };
    }
}

fn is_unresolved_global_this<'a>(
    obj: &Expression<'a>,
    unresolved: &HashSet<ReferenceId>,
) -> bool {
    let Expression::Identifier(id) = unwrap_transparent(obj) else {
        return false;
    };
    id.name == "globalThis"
        && id
            .reference_id
            .get()
            .is_some_and(|rid| unresolved.contains(&rid))
}

fn computed_prop_name<'a>(expr: &Expression<'a>) -> Option<String> {
    match unwrap_transparent(expr) {
        Expression::StringLiteral(s) => Some(s.value.as_str()?.to_string()),
        Expression::TemplateLiteral(t) if t.expressions.is_empty() && t.quasis.len() == 1 => {
            Some(t.quasis[0].value.cooked.as_ref()?.as_str()?.to_string())
        }
        _ => None,
    }
}

/// `Some(Some(name))` = `globalThis.<name>` / `globalThis["<name>"]`,
/// `Some(None)` = dynamic `globalThis[expr]`, `None` = not an unbound `globalThis` member.
fn global_member<'a>(
    m: &MemberExpression<'a>,
    unresolved: &HashSet<ReferenceId>,
) -> Option<Option<String>> {
    match m {
        MemberExpression::StaticMemberExpression(s)
            if is_unresolved_global_this(&s.object, unresolved) =>
        {
            Some(Some(s.property.name.to_string()))
        }
        MemberExpression::ComputedMemberExpression(c)
            if is_unresolved_global_this(&c.object, unresolved) =>
        {
            Some(computed_prop_name(&c.expression))
        }
        _ => None,
    }
}

struct Writes<'a> {
    unresolved: HashSet<ReferenceId>,
    out: &'a mut Vec<GlobalWrite>,
    lines: &'a [usize],
    file: String,
    in_target: bool,
}

impl<'a> Writes<'a> {
    fn record(&mut self, name: String, offset: u32) {
        let pos = offset as usize;
        let line = self.lines.partition_point(|&start| start <= pos);
        let col = pos - self.lines[line - 1] + 1;
        self.out.push(GlobalWrite {
            name,
            file: self.file.clone(),
            line: line as u32,
            column: col as u32,
        });
    }

    fn with_target(&mut self, f: impl FnOnce(&mut Self)) {
        let prev = self.in_target;
        self.in_target = true;
        f(self);
        self.in_target = prev;
    }
}

impl<'a> Visit<'a> for Writes<'_> {
    fn visit_identifier_reference(&mut self, id: &IdentifierReference<'a>) {
        if self.in_target {
            if id
                .reference_id
                .get()
                .is_some_and(|rid| self.unresolved.contains(&rid))
            {
                self.record(id.name.to_string(), id.span.start);
            }
        }
    }

    fn visit_member_expression(&mut self, m: &MemberExpression<'a>) {
        if self.in_target {
            if let Some(prop) = global_member(m, &self.unresolved) {
                self.record(prop.unwrap_or_else(|| GLOBAL_WRITE_ANY.to_string()), m.span().start);
                return; // do not walk object/expression as assignment targets
            }
            let saved = self.in_target;
            self.in_target = false;
            walk::walk_member_expression(self, m);
            self.in_target = saved;
            return;
        }
        walk::walk_member_expression(self, m);
    }

    fn visit_assignment_expression(&mut self, e: &AssignmentExpression<'a>) {
        self.with_target(|s| walk::walk_assignment_target(s, &e.left));
        walk::walk_expression(self, &e.right);
    }

    fn visit_update_expression(&mut self, e: &UpdateExpression<'a>) {
        self.with_target(|s| walk::walk_simple_assignment_target(s, &e.argument));
    }

    fn visit_for_in_statement(&mut self, s: &ForInStatement<'a>) {
        if let ForStatementLeft::VariableDeclaration(d) = &s.left {
            walk::walk_variable_declaration(self, d);
        } else {
            self.with_target(|v| walk::walk_for_statement_left(v, &s.left));
        }
        walk::walk_expression(self, &s.right);
        walk::walk_statement(self, &s.body);
    }

    fn visit_for_of_statement(&mut self, s: &ForOfStatement<'a>) {
        if let ForStatementLeft::VariableDeclaration(d) = &s.left {
            walk::walk_variable_declaration(self, d);
        } else {
            self.with_target(|v| walk::walk_for_statement_left(v, &s.left));
        }
        walk::walk_expression(self, &s.right);
        walk::walk_statement(self, &s.body);
    }

    fn visit_unary_expression(&mut self, e: &UnaryExpression<'a>) {
        if e.operator == UnaryOperator::Delete {
            self.with_target(|s| walk::walk_expression(s, &e.argument));
        } else {
            walk::walk_unary_expression(self, e);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn write_names(src: &str) -> Vec<String> {
        let p = PathBuf::from("a.ts");
        global_writes(&[p], &[src.to_string()])
            .unwrap()
            .into_iter()
            .map(|w| w.name)
            .collect()
    }

    #[test]
    fn detects_free_global_reassignments_and_updates() {
        let src = r#"
declare const CONFIG: { env: string };
CONFIG = { env: "dev" };
CONFIG += 1;
CONFIG.env = "x";
++CONFIG;
CONFIG++;
delete CONFIG;
[CONFIG] = [1];
({ a: CONFIG } = { a: 2 });
for (CONFIG of [1, 2]) {}
for (CONFIG in { a: 1 }) {}
globalThis.CONFIG = 1;
globalThis["CONFIG"] = 2;
globalThis[dynamicKey] = 3;
"#;
        let names = write_names(src);
        for expected in ["CONFIG", GLOBAL_WRITE_ANY] {
            assert!(names.contains(&expected.to_string()), "missing {expected} in {names:?}");
        }
    }

    #[test]
    fn ignores_local_bindings_property_writes_and_declarations() {
        let src = r#"
declare const CONFIG: string;
export function f(CONFIG: number, other: { CONFIG: number }) {
  CONFIG = 2; // parameter shadow: not a global write
  other.CONFIG = 3; // property write: not a global binding write
  const obj = { CONFIG: 4 };
  let local = CONFIG;
  return local + obj.CONFIG;
}
const CONFIG2 = CONFIG.toUpperCase();
"#;
        assert!(write_names(src).is_empty(), "{:?}", write_names(src));
    }

    #[test]
    fn detects_ambient_global_writes() {
        let src = r#"
declare global { var CONFIG: string; }
CONFIG = "x";
"#;
        let names = write_names(src);
        assert!(names.contains(&"CONFIG".to_string()), "missing CONFIG in {names:?}");
    }

    #[test]
    fn detects_optional_member_delete() {
        let names = write_names("delete globalThis?.CONFIG;");
        assert!(names.contains(&"CONFIG".to_string()), "missing CONFIG in {names:?}");
    }

    #[test]
    fn detects_parenthesized_and_ts_cast_global_this_writes() {
        let names = write_names(
            "(globalThis as any).CONFIG = 1;\n\
             (globalThis as any)[\"CONFIG\"] = 2;\n\
             (globalThis).CONFIG = 3;\n\
             (globalThis as any)[dynamicKey] = 4;\n\
             delete (globalThis as any).CONFIG;\n",
        );
        assert!(names.contains(&"CONFIG".to_string()), "missing CONFIG in {names:?}");
        assert!(names.contains(&GLOBAL_WRITE_ANY.to_string()), "missing wildcard in {names:?}");
    }

    #[test]
    fn reports_source_location() {
        let src = "const a = 1;\nCONFIG = 2;\n";
        let w = global_writes(&[PathBuf::from("src/api.ts")], &[src.to_string()]).unwrap();
        assert_eq!(w.len(), 1);
        assert_eq!(w[0].name, "CONFIG");
        assert_eq!(w[0].line, 2);
        assert_eq!(w[0].column, 1);
    }
}
