//! Single parse entry: both the internal-export rule and the host-call rule read the AST, never
//! the raw bytes. One parse per file is enough for both, so callers parse once and hand the
//! program to the two analyzers.

use std::path::Path;

use oxc_allocator::Allocator;
use oxc_ast::ast::Program;
use oxc_parser::Parser;
use oxc_span::SourceType;

/// Source type from the file extension: `.ts` keeps TS syntax, `.js` is parsed as a module.
pub(crate) fn source_type(path: &Path) -> SourceType {
    SourceType::from_path(path).unwrap_or_else(|_| SourceType::mjs())
}

/// Parse a file into an owned-by-`alloc` program. A syntax error fails the build: silently
/// skipping a file would drop methods or host calls without anyone noticing.
pub(crate) fn parse<'a>(
    alloc: &'a Allocator,
    path: &Path,
    src: &'a str,
) -> Result<Program<'a>, String> {
    let ret = Parser::new(alloc, src, source_type(path)).parse();
    if let Some(e) = ret.diagnostics.first() {
        return Err(format!("{}: {e}", path.display()));
    }
    Ok(ret.program)
}
