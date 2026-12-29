//! Build-time half of bun-bridge: scan exported TS/JS functions -> emit the child entry -> `bun compile` (AOT when possible).
//!
//! Typical use, inside the consumer's `build.rs`:
//!
//! ```no_run
//! fn main() {
//!     // Every .ts and .js file under src/, at any depth
//!     bun_bridge_build::Build::new("src")
//!         .run_and_emit()
//!         .expect("bun-bridge build failed");
//! }
//! ```
//!
//! The artifact path is exported as `cargo:rustc-env=BUN_BRIDGE_CHILD=<abs>` to the runtime crate,
//! so user code only needs `Bridge::start()`.

pub mod bun;
mod ast;
pub mod awaitify;
pub mod codegen;
pub mod globals;
pub mod hostcalls;
pub mod imports;
pub mod scan;

use std::fmt;
use std::path::{Path, PathBuf};

pub use scan::FnSig;

#[derive(Debug)]
pub enum Error {
    /// The directory holds no `.ts` / `.js` file at all
    NoEntries,
    /// The entry is not an existing directory: fail closed instead of silently generating an empty child
    NotDir(String),
    Io(std::io::Error),
    Scan(scan::ScanError),
    /// A method name belongs to exactly one side; two exports of the same name in one file also count
    Duplicate(String),
    /// A host call path could not be rewritten into async/await (see `awaitify`)
    Rewrite(String),
    /// A source file did not parse (fail the build instead of dropping methods or host calls)
    Parse(String),
    /// Name or signature too long: the HI length field is u16, so reject it at build time instead of truncating on the wire
    NameTooLong(String),
    Bun(bun::BunError),
}

impl fmt::Display for Error {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Error::NoEntries => write!(f, "no .ts or .js file found under the entry directory"),
            Error::NotDir(p) => write!(
                f,
                "`{p}` is not a directory (pass the folder that holds your .ts/.js files; relative paths resolve against CARGO_MANIFEST_DIR)"
            ),
            Error::Io(e) => write!(f, "io: {e}"),
            Error::Scan(e) => write!(f, "scan: {e}"),
            Error::Parse(s) => write!(f, "parse: {s}"),
            Error::Rewrite(s) => write!(f, "rewrite: {s}"),
            Error::NameTooLong(n) => write!(f, "{n}"),
            Error::Duplicate(n) => write!(
                f,
                "duplicate method `{n}`: a method name belongs to exactly one side; rename one of them"
            ),
            Error::Bun(e) => write!(f, "{e}"),
        }
    }
}

impl std::error::Error for Error {}

impl From<std::io::Error> for Error {
    fn from(e: std::io::Error) -> Self {
        Error::Io(e)
    }
}
impl From<scan::ScanError> for Error {
    fn from(e: scan::ScanError) -> Self {
        Error::Scan(e)
    }
}
impl From<bun::BunError> for Error {
    fn from(e: bun::BunError) -> Self {
        Error::Bun(e)
    }
}

/// Build outcome
#[derive(Debug, Clone)]
pub struct Artifact {
    /// Absolute path of the child binary
    pub child: PathBuf,
    /// Generated entry TS file
    pub entry_ts: PathBuf,
    /// Scanned source files (absolute, sorted)
    pub entries: Vec<PathBuf>,
    /// Scanned methods (name + signature); order matches codegen
    pub methods: Vec<FnSig>,
    /// Methods that were dropped because another file in the scan set imports them
    pub hidden: Vec<String>,
    /// Bare calls the scanner classified as host-implemented (sorted, deduplicated).
    /// The Rust side must declare every one of them; the child warns at startup about the rest.
    pub host_calls: Vec<String>,
    /// bun target, e.g. `bun-linux-x64`
    pub target: String,
    /// Whether compilation was skipped because of `BUN_BRIDGE_SKIP=1`
    pub skipped: bool,
}

impl Artifact {
    /// Copy the child binary into a directory (for deployment or dist packaging); returns the new path.
    pub fn copy_to(&self, dir: &std::path::Path) -> std::io::Result<PathBuf> {
        std::fs::create_dir_all(dir)?;
        let name = self
            .child
            .file_name()
            .map(PathBuf::from)
            .unwrap_or_else(|| PathBuf::from("rpc-child"));
        let dst = dir.join(name);
        if !self.skipped {
            std::fs::copy(&self.child, &dst)?;
        }
        Ok(dst)
    }
}

#[derive(Debug, Clone)]
pub struct Build {
    dir: PathBuf,
    target: Option<String>,
    bun_bin: String,
    out: Option<PathBuf>,
    minify: bool,
    aot: bool,
    flat_names: bool,
    expose_internal: bool,
}

impl Build {
    /// One directory, scanned recursively for every `.ts` and `.js` file.
    ///
    /// - Relative paths resolve against `CARGO_MANIFEST_DIR` (build.rs need not care about cwd)
    /// - `.d.ts` (types only, nothing to run), `node_modules` and dot-directories are skipped
    /// - A missing directory, or one holding no matching file, fails closed with `Error::NotDir` / `Error::NoEntries`
    /// - Files are sorted, so the generated entry and the method order are deterministic
    /// - Method names are `<path under the directory with dots>.<fn>`, unique across files
    /// - Plain `.js` takes its signature from the JSDoc block above each export
    pub fn new(dir: impl Into<PathBuf>) -> Self {
        Self {
            dir: dir.into(),
            target: None,
            bun_bin: std::env::var("BUN_BRIDGE_BUN").unwrap_or_else(|_| "bun".to_string()),
            out: None,
            minify: true,
            aot: true,
            flat_names: false,
            expose_internal: false,
        }
    }

    /// Target platform. Accepts a bun name (`bun-linux-arm64`) or a cargo triple (`aarch64-unknown-linux-gnu`).
    /// Priority: `Build::target(...)` > `BUN_BRIDGE_TARGET` > cargo's `TARGET` > `HOST` > build-machine detection.
    pub fn target(mut self, t: impl Into<String>) -> Self {
        self.target = Some(bun::normalize_target(&t.into()));
        self
    }

    pub fn bun(mut self, bin: impl Into<String>) -> Self {
        self.bun_bin = bin.into();
        self
    }

    pub fn out_dir(mut self, p: impl Into<PathBuf>) -> Self {
        self.out = Some(p.into());
        self
    }

    pub fn minify(mut self, on: bool) -> Self {
        self.minify = on;
        self
    }

    /// Compile the child with `--aot` (default: true).
    ///
    /// bun's `--aot` **cannot cross-compile**, so a target different from the host falls back to plain `--compile`
    /// with a warning (the cross-built binary is ~78 MB and starts through JIT). For AOT, build on the target arch.
    pub fn aot(mut self, on: bool) -> Self {
        self.aot = on;
        self
    }

    /// Drop the path prefix: wire names become the bare function name (default is `<dotted relative path>.<fn>`).
    ///
    /// The prefix keeps names unique across files: `add` in `src/user/api.ts` becomes `src.user.api.add`.
    /// Only turn it off for a single file or when you control naming yourself.
    pub fn flat_names(mut self) -> Self {
        self.flat_names = true;
        self
    }

    /// Also expose exports that another file imports (default: those are internal and stay hidden).
    ///
    /// The default treats "exported here, imported there" as an implementation detail: only exports
    /// nothing else in the scan set imports become bridge methods. Turn this on to bridge everything.
    pub fn expose_internal(mut self, on: bool) -> Self {
        self.expose_internal = on;
        self
    }

    /// Generate without compiling (for `cargo check` or offline builds; `BUN_BRIDGE_SKIP=1` also works)
    pub fn generate_only(self) -> Result<Artifact, Error> {
        self.run_inner(true)
    }

    pub fn run(self) -> Result<Artifact, Error> {
        let skip = std::env::var("BUN_BRIDGE_SKIP").map(|v| v == "1").unwrap_or(false);
        self.run_inner(skip)
    }

    /// Use this in `build.rs`: it also emits the cargo directives (rerun-if-changed / rustc-env).
    pub fn run_and_emit(self) -> Result<Artifact, Error> {
        let dir = self.dir.clone();
        let art = self.run()?;
        // The directory itself, so newly added or removed files also retrigger the build
        let abs_dir = if dir.is_absolute() {
            dir
        } else {
            manifest_root().join(dir)
        };
        println!("cargo:rerun-if-changed={}", abs_dir.display());
        // Every scanned file, so content edits retrigger the build
        for p in &art.entries {
            println!("cargo:rerun-if-changed={}", p.display());
        }
        // External imports also affect readonly-global write scanning; watch the full transitive
        // runtime source closure so an out-of-tree edit cannot leave a stale GLOBAL_WRITES list.
        if let Ok(deps) = imports::dependency_files(&art.entries) {
            for p in deps {
                println!("cargo:rerun-if-changed={}", p.display());
            }
        }
        println!("cargo:rerun-if-changed={}", art.entry_ts.display());
        println!("cargo:rerun-if-env-changed=BUN_BRIDGE_TARGET");
        println!("cargo:rerun-if-env-changed=BUN_BRIDGE_BUN");
        println!("cargo:rerun-if-env-changed=BUN_BRIDGE_SKIP");
        println!("cargo:rustc-env=BUN_BRIDGE_CHILD={}", art.child.display());
        println!("cargo:rustc-env=BUN_BRIDGE_TARGET_NAME={}", art.target);
        Ok(art)
    }

    /// Collect (file, naming base) pairs: recursive walk of the entry directory.
    ///
    /// The naming base is the directory itself, so `src/user/api.ts` becomes `user.api.<fn>`.
    fn collect_files(&self, exclude: Option<&Path>) -> Result<Vec<(PathBuf, PathBuf)>, Error> {
        let dir = if self.dir.is_absolute() {
            self.dir.clone()
        } else {
            manifest_root().join(&self.dir)
        };
        if !dir.is_dir() {
            return Err(Error::NotDir(self.dir.display().to_string()));
        }
        let base = std::path::absolute(&dir).unwrap_or_else(|_| dir.clone());
        let exclude_canon = exclude.map(canon);
        let mut files = Vec::new();
        walk(&base, &mut files, exclude_canon.as_deref())?;
        files.sort();
        if files.is_empty() {
            return Err(Error::NoEntries);
        }
        eprintln!(
            "[bun-bridge] {} -> {} file(s)",
            self.dir.display(),
            files.len()
        );
        Ok(files.into_iter().map(|f| (f, base.clone())).collect())
    }

    fn run_inner(self, skip_compile: bool) -> Result<Artifact, Error> {
        let out = self
            .out
            .clone()
            .or_else(|| std::env::var_os("OUT_DIR").map(PathBuf::from))
            .unwrap_or_else(|| PathBuf::from("target/bun-bridge"));
        std::fs::create_dir_all(&out)?;
        let files = self.collect_files(Some(&out))?;

        // 1. Protocol runtime (matches the bun-bridge runtime version one to one, embedded as-is)
        write_runtime(&out)?;

        // 2. Which exports are internal (imported by another file), then scan
        let canon_files: Vec<PathBuf> = files
            .iter()
            .map(|(e, _)| canon(e))
            .collect();
        let internals = if self.expose_internal {
            std::collections::HashSet::new()
        } else {
            imports::referenced(&canon_files).map_err(Error::Parse)?
        };

        let mut all: Vec<(usize, FnSig)> = Vec::new();
        let mut hidden: Vec<String> = Vec::new();
        let mut host_calls: Vec<String> = Vec::new();
        for (idx, (e, base)) in files.iter().enumerate() {
            let abs = std::path::absolute(e).unwrap_or_else(|_| e.clone());
            let fns = scan::scan_file(&abs)?;
            // Collect host calls before the export check: a file with no exports may still call out
            let src = std::fs::read_to_string(&abs)?;
            let hc = hostcalls::required_host_calls(&abs, &src).map_err(Error::Parse)?;
            for n in hc {
                if !host_calls.contains(&n) {
                    host_calls.push(n);
                }
            }
            if fns.is_empty() {
                eprintln!(
                    "[bun-bridge] warn: no exported functions in {} (skipped)",
                    abs.display()
                );
                continue;
            }
            for mut f in fns {
                if !self.flat_names {
                    let prefix = name_prefix(&abs, base);
                    if !prefix.is_empty() {
                        f.name = format!("{prefix}.{}", f.orig);
                    }
                }
                // An export another file imports is a helper, not bridge surface
                if imports::is_internal(&internals, &canon_files[idx], &f.orig) {
                    hidden.push(f.name);
                    continue;
                }
                if let Some((_, g)) = all.iter().find(|(_, g)| g.name == f.name) {
                    return Err(Error::Duplicate(format!(
                        "{} ({}:{} vs {}:{})",
                        f.name,
                        g.name_src,
                        g.line,
                        abs.display(),
                        f.line
                    )));
                }
                // CJK directory names run 3 bytes per char in UTF-8, so names grow fast; the HI length field caps at u16,
                // so cap at 4096 bytes here and fail the build rather than let the wire truncate a bogus name.
                const NAME_MAX: usize = 4096;
                for (what, v) in [("name", &f.name), ("params", &f.params), ("ret", &f.ret)] {
                    if v.len() > NAME_MAX {
                        return Err(Error::NameTooLong(format!(
                            "method {what} too long ({} bytes > {NAME_MAX}): `{}` ({}:{})",
                            v.len(),
                            f.name,
                            abs.display(),
                            f.line
                        )));
                    }
                }
                f.name_src = abs.display().to_string();
                all.push((idx, f));
            }
        }

        // Internal exports are dropped silently: that is the documented contract, not a problem to
        // report. Build scripts that care can read `Artifact::hidden`.
        hidden.sort();
        host_calls.sort();

        // 3. Host calls look synchronous in the source: mirror the tree and rewrite the call paths
        //    (async + await) so business code never has to think about the process boundary.
        let entries_abs: Vec<PathBuf> = files
            .iter()
            .map(|(e, _)| std::path::absolute(e).unwrap_or_else(|_| e.clone()))
            .collect();
        let sources: Vec<String> = files
            .iter()
            .map(|(e, _)| std::fs::read_to_string(e).map_err(Error::Io))
            .collect::<Result<_, _>>()?;
        // Static check: every free-global write in the child's full runtime source closure,
        // including out-of-tree imports, matched against the parent's readonly globals at HI time.
        let global_paths = imports::dependency_files(&entries_abs).map_err(Error::Parse)?;
        let global_sources: Vec<String> = global_paths
            .iter()
            .map(|p| std::fs::read_to_string(p).map_err(Error::Io))
            .collect::<Result<_, _>>()?;
        let mut global_writes =
            globals::global_writes(&global_paths, &global_sources).map_err(Error::Parse)?;
        // Keep generated diagnostics relative so no build-machine paths end up in the child binary.
        let global_base = canon(&files[0].1);
        for w in &mut global_writes {
            w.file = relative_display_path(Path::new(&w.file), &global_base);
        }
        let entry_files = if host_calls.is_empty() {
            entries_abs.clone()
        } else {
            let plan = awaitify::plan(&entries_abs, &sources).map_err(Error::Rewrite)?;
            let base = &files[0].1;
            let dst = out.join("src");
            let base_canon = std::fs::canonicalize(base).unwrap_or_else(|_| base.to_path_buf());
            mirror_tree(base, &dst)?;
            // Mirror-copied files are not awaitify-rewritten, but can still have relative imports
            // that escape `base`; fix those too so the mirrored tree resolves exactly like the source.
            rewrite_tree_external_specifiers(&dst, base, &base_canon)?;
            for (i, (e, _)) in files.iter().enumerate() {
                if !plan.changed[i] {
                    continue;
                }
                let rel = e.strip_prefix(base).unwrap_or(e.as_path());
                let p = dst.join(rel);
                if let Some(parent) = p.parent() {
                    std::fs::create_dir_all(parent)?;
                }
                // Rewritten files live under `dst`, so relative imports that leave `base` would
                // resolve against the mirrored tree instead of the original source tree. Point
                // those specifiers at the original absolute file (Bun accepts absolute imports).
                let text = rewrite_external_specifiers(&plan.sources[i], &entries_abs[i], &base_canon)
                    .map_err(Error::Parse)?;
                std::fs::write(&p, text)?;
            }
            let changed = plan.changed.iter().filter(|c| **c).count();
            eprintln!(
                "[bun-bridge] {changed} file(s) rewritten for host calls: {} await(s) inserted",
                plan.awaits
            );
            for (idx, f) in all.iter_mut() {
                if plan.awakened.contains(&(*idx, f.orig.clone())) {
                    f.is_async = true;
                }
            }
            files
                .iter()
                .map(|(e, _)| dst.join(e.strip_prefix(base).unwrap_or(e.as_path())))
                .collect()
        };
        let entry_ts = codegen::emit_entry(&out, &entry_files, &all, &host_calls, &global_writes)?;

        let target = self
            .target
            .clone()
            .or_else(|| std::env::var("BUN_BRIDGE_TARGET").ok().map(|t| bun::normalize_target(&t)))
            .unwrap_or_else(bun::default_target);
        let host = bun::host_target();
        let aot = self.aot && target == host;
        if self.aot && !aot {
            // Must go through cargo:warning; cargo swallows a build script's stderr on successful builds
            println!(
                "cargo:warning=bun-bridge: target {target} != host {host}; bun --aot cannot cross-compile, so using bun compile --no-aot (~78 MB, JIT startup). Build on a {target} machine for AOT"
            );
        }
        let child = out.join(bun::child_bin_name(&target));

        // 4. Compile
        if skip_compile {
            eprintln!(
                "[bun-bridge] BUN_BRIDGE_SKIP=1: emitted {} only, child not compiled",
                entry_ts.display()
            );
        } else {
            if !bun::probe(&self.bun_bin) {
                return Err(Error::Bun(bun::BunError::NotFound(self.bun_bin.clone())));
            }
            bun::compile(&self.bun_bin, &entry_ts, &out, &target, self.minify, aot)?;
            eprintln!(
                "[bun-bridge] {} method(s) -> {} (target {target}{})",
                all.len(),
                child.display(),
                if aot { ", aot" } else { ", jit" }
            );
        }

        Ok(Artifact {
            child,
            entry_ts,
            entries: entries_abs,
            methods: all.into_iter().map(|(_, f)| f).collect(),
            hidden,
            host_calls,
            target,
            skipped: skip_compile,
        })
    }
}

/// Copy a source tree so the rewritten files keep working relative imports.
/// Skips the `<out>` subtree (an `out_dir` nested inside the source tree would otherwise recurse forever),
/// while preserving user sources living beside it.
fn mirror_tree(src: &Path, dst: &Path) -> std::io::Result<()> {
    std::fs::create_dir_all(dst)?;
    // `dst` is `<out>/src`: skip the exact `<out>` subtree at any depth. Ancestor directories of
    // `<out>` are still traversed so user sources living beside a nested `out_dir` are mirrored.
    let out_c = canon(dst.parent().unwrap_or(dst));
    mirror_tree_inner(src, dst, &out_c)
}

fn mirror_tree_inner(src: &Path, dst: &Path, out_c: &Path) -> std::io::Result<()> {
    for entry in std::fs::read_dir(src)? {
        let entry = entry?;
        let file_name = entry.file_name();
        let name = file_name.to_string_lossy();
        if name == "node_modules" || name == ".git" || name.starts_with('.') {
            continue;
        }
        let from = entry.path();
        // Also guards against a symlink resolving inside the output directory.
        if canon(&from).starts_with(out_c) {
            continue;
        }
        let to = dst.join(entry.file_name());
        // Use file_type() (no symlink follow), matching walk(): a symlink to an ancestor
        // would otherwise recurse forever and overflow the stack.
        let ft = entry.file_type()?;
        if ft.is_dir() {
            mirror_tree_inner(&from, &to, out_c)?;
        } else if ft.is_file() {
            // Create directories lazily so traversing an ancestor of `<out>` never leaves empty
            // output-path branches in the mirrored tree.
            if let Some(parent) = to.parent() {
                std::fs::create_dir_all(parent)?;
            }
            std::fs::copy(&from, &to)?;
        }
    }
    Ok(())
}

/// Replace relative import specifiers that resolve outside `base` with absolute paths.
/// Rewritten sources are mirrored to `<out>/src`, so `../shared/x` there would no longer
/// reach `<base>/../shared/x`; Bun accepts absolute import specifiers and keeps resolution exact.
fn rewrite_external_specifiers(src: &str, from: &Path, base: &Path) -> Result<String, String> {
    let specs = imports::specifiers_with_spans(from, src)?;
    let mut edits: Vec<(usize, usize, String)> = Vec::new();
    for (spec, start, end) in specs {
        if !(spec.starts_with('.') || spec.starts_with('/')) {
            continue;
        }
        let Some(target) = imports::resolve(from, &spec) else {
            continue;
        };
        if target.starts_with(base) {
            continue;
        }
        let abs = json_string(&target.to_string_lossy().replace('\\', "/"));
        edits.push((start as usize, end as usize, abs));
    }
    if edits.is_empty() {
        return Ok(src.to_string());
    }
    edits.sort_by_key(|(s, _, _)| *s);
    let mut out = String::with_capacity(src.len() + 64 * edits.len());
    let mut prev = 0usize;
    for (start, end, replacement) in edits {
        if start < prev {
            return Err(format!("{}: overlapping import specifiers", from.display()));
        }
        out.push_str(&src[prev..start]);
        out.push_str(&replacement);
        prev = end;
    }
    out.push_str(&src[prev..]);
    Ok(out)
}

/// Apply `rewrite_external_specifiers` to every source file copied into the mirrored tree.
/// `rel` maps a mirrored file back to its original path so relative specifiers resolve from there.
fn rewrite_tree_external_specifiers(
    dst: &Path,
    src_base: &Path,
    base_canon: &Path,
) -> std::io::Result<()> {
    for entry in std::fs::read_dir(dst)? {
        let entry = entry?;
        let from = entry.path();
        let ft = entry.file_type()?;
        if ft.is_dir() {
            rewrite_tree_external_specifiers(&from, src_base, base_canon)?;
        } else if ft.is_file() {
            let ext = from.extension().and_then(|e| e.to_str()).unwrap_or("");
            if !matches!(ext, "ts" | "tsx" | "js" | "jsx" | "mts" | "cts" | "mjs" | "cjs") {
                continue;
            }
            let Ok(rel) = from.strip_prefix(dst) else {
                continue;
            };
            let orig = src_base.join(rel);
            let text = std::fs::read_to_string(&from)?;
            let fixed = rewrite_external_specifiers(&text, &orig, base_canon)
                .map_err(|e| std::io::Error::new(std::io::ErrorKind::InvalidData, e))?;
            if fixed != text {
                std::fs::write(&from, fixed)?;
            }
        }
    }
    Ok(())
}

fn json_string(s: &str) -> String {
    let mut out = String::with_capacity(s.len() + 2);
    out.push('"');
    for c in s.chars() {
        match c {
            '"' => out.push_str("\\\""),
            '\\' => out.push_str("\\\\"),
            '\n' => out.push_str("\\n"),
            '\r' => out.push_str("\\r"),
            '\t' => out.push_str("\\t"),
            c if (c as u32) < 0x20 => {
                use std::fmt::Write as _;
                let _ = write!(out, "\\u{:04x}", c as u32);
            }
            c => out.push(c),
        }
    }
    out.push('"');
    out
}

/// Canonical path when the file exists; import resolution compares canonical paths
fn canon(p: &Path) -> PathBuf {
    std::fs::canonicalize(p)
        .or_else(|_| std::path::absolute(p))
        .unwrap_or_else(|_| p.to_path_buf())
}

/// Render `path` relative to `base` for generated diagnostics; never embed an absolute build path.
fn relative_display_path(path: &Path, base: &Path) -> String {
    let path_parts: Vec<_> = path.components().collect();
    let base_parts: Vec<_> = base.components().collect();
    let common = path_parts
        .iter()
        .zip(&base_parts)
        .take_while(|(a, b)| a == b)
        .count();
    let mut rel = PathBuf::new();
    for _ in common..base_parts.len() {
        rel.push("..");
    }
    for part in &path_parts[common..] {
        rel.push(part.as_os_str());
    }
    let rendered = rel.to_string_lossy().replace('\\', "/");
    if rendered.is_empty() { ".".into() } else { rendered }
}

/// Project root: the base for the entry directory and for method prefixes
fn manifest_root() -> PathBuf {
    std::env::var_os("CARGO_MANIFEST_DIR")
        .map(PathBuf::from)
        .or_else(|| std::env::current_dir().ok())
        .unwrap_or_else(|| PathBuf::from("."))
}

/// Recursive walk, depth first, sorted by name at every level (deterministic output)
fn walk(dir: &Path, out: &mut Vec<PathBuf>, exclude: Option<&Path>) -> std::io::Result<()> {
    let mut items: Vec<std::fs::DirEntry> = Vec::new();
    for e in std::fs::read_dir(dir)? {
        items.push(e?);
    }
    items.sort_by_key(|e| e.file_name());
    for e in items {
        let p = e.path();
        // A nested `out_dir` holds generated runtime sources: scanning them as business
        // exports breaks incremental builds with duplicate names / unsupported signatures.
        if let Some(ex) = exclude {
            if canon(&p).starts_with(ex) {
                continue;
            }
        }
        let ft = e.file_type()?;
        if ft.is_dir() {
            let name = e.file_name();
            let name = name.to_string_lossy();
            // Dependencies and tooling directories never hold bridge exports
            if name == "node_modules" || name.starts_with('.') {
                continue;
            }
            walk(&p, out, exclude)?;
        } else if ft.is_file() && is_source(&p) {
            out.push(p);
        }
    }
    Ok(())
}

/// `.ts` / `.js` count; `.d.ts` is declarations only (no runtime body), so it is skipped
fn is_source(p: &Path) -> bool {
    let name = p
        .file_name()
        .map(|n| n.to_string_lossy().to_ascii_lowercase())
        .unwrap_or_default();
    if name.ends_with(".d.ts") {
        return false;
    }
    name.ends_with(".ts") || name.ends_with(".js")
}

/// File -> method prefix (relative to the naming base): `src/user/api.ts` against `src` gives `user.api`.
///
/// If relativization fails (the file lies outside), fall back to the file name `api`.
fn name_prefix(p: &Path, root: &Path) -> String {
    let rel = p.strip_prefix(root).unwrap_or(p);
    let rel: &Path = if rel.starts_with("..") {
        Path::new(p.file_name().unwrap_or_default())
    } else {
        rel
    };
    rel.with_extension("")
        .to_string_lossy()
        .replace('\\', "/")
        .replace('/', ".")
        .replace('-', "_")
        .trim_matches('.')
        .to_string()
}

const RUNTIME: &[(&str, &str)] = &[
    ("wire.ts", include_str!("../ts/wire.ts")),
    ("rpc.ts", include_str!("../ts/rpc.ts")),
    ("shm.ts", include_str!("../ts/shm.ts")),
    ("methods.ts", include_str!("../ts/methods.ts")),
];

fn write_runtime(out: &Path) -> std::io::Result<()> {
    for (name, body) in RUNTIME {
        let p = out.join(name);
        // Write only on change, so a rebuild is not triggered by a fresh mtime alone
        if std::fs::read_to_string(&p).ok().as_deref() != Some(*body) {
            std::fs::write(p, body)?;
        }
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn external_relative_import_is_rewritten_to_absolute() {
        let d = std::env::temp_dir().join(format!("bb-ext-import-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&d);
        std::fs::create_dir_all(d.join("src")).unwrap();
        std::fs::create_dir_all(d.join("shared")).unwrap();
        let shared = d.join("shared/h.ts");
        std::fs::write(&shared, "export const P = 'p:';\n").unwrap();
        let src = "import { P } from \"../shared/h\";\nexport function f(k: string): string { return P + hostGet(k); }\n";
        let entry = d.join("src/a.ts");
        std::fs::write(&entry, src).unwrap();
        let base = canon(&d.join("src"));
        let out = rewrite_external_specifiers(src, &entry, &base).unwrap();
        let expected = format!(
            "import {{ P }} from \"{}\";\nexport function f(k: string): string {{ return P + hostGet(k); }}\n",
            canon(&shared).to_string_lossy().replace('\\', "/")
        );
        assert_eq!(out, expected);
        // Internal relative imports stay relative so the mirrored tree keeps working.
        std::fs::write(d.join("src/b.ts"), "export const B = 1;\n").unwrap();
        let src2 = "import { B } from \"./b\";\nexport function g(): number { return B + hostGet(1); }\n";
        assert_eq!(rewrite_external_specifiers(src2, &entry, &base).unwrap(), src2);
        let _ = std::fs::remove_dir_all(&d);
    }

    #[test]
    fn mirror_tree_skips_nested_out_dir() {
        let d = std::env::temp_dir().join(format!("bb-mirror-out-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&d);
        std::fs::create_dir_all(d.join("src/generated/src")).unwrap();
        std::fs::write(d.join("src/a.ts"), "export const A = 1;\n").unwrap();
        std::fs::write(d.join("src/generated/src/entry.ts"), "// generated\n").unwrap();
        let dst = d.join("src/generated/src");
        mirror_tree(&d.join("src"), &dst).unwrap();
        assert!(d.join("src/generated/src/a.ts").exists());
        assert!(d.join("src/generated/src/entry.ts").exists());
        assert!(!d.join("src/generated/src/generated").exists());
        let _ = std::fs::remove_dir_all(&d);
    }

    #[test]
    fn mirror_tree_keeps_user_sources_beside_nested_out_dir() {
        let d = std::env::temp_dir().join(format!("bb-mirror-sibling-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&d);
        std::fs::create_dir_all(d.join("src/generated/out/src")).unwrap();
        std::fs::write(d.join("src/a.ts"), "export const A = 1;\n").unwrap();
        std::fs::write(d.join("src/generated/api.ts"), "export const B = 2;\n").unwrap();
        std::fs::write(d.join("src/generated/out/src/entry.ts"), "// generated\n").unwrap();
        let dst = d.join("src/generated/out/src");
        mirror_tree(&d.join("src"), &dst).unwrap();
        assert!(d.join("src/generated/out/src/a.ts").exists());
        assert!(d.join("src/generated/out/src/generated/api.ts").exists(), "user source beside nested out_dir must be mirrored");
        assert!(!d.join("src/generated/out/src/generated/out").exists(), "nested out_dir must not recurse");
        let _ = std::fs::remove_dir_all(&d);
    }

    #[test]
    fn nested_out_dir_generated_files_are_not_scanned_as_entries() {
        let d = std::env::temp_dir().join(format!("bb-nested-out-scan-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&d);
        std::fs::create_dir_all(d.join("src")).unwrap();
        std::fs::write(
            d.join("src/api.ts"),
            "declare function host(): number;\nexport function f(): number { return host(); }\n",
        )
        .unwrap();
        let out = d.join("src/generated");
        let art = Build::new(d.join("src")).out_dir(&out).generate_only().unwrap();
        assert_eq!(art.methods.len(), 1, "generated runtime must not be scanned: {:?}", art.methods);
        assert!(out.join("wire.ts").exists());
        assert!(out.join("src/api.ts").exists());
        // Second build now sees the generated runtime inside src/, which must still be excluded.
        let art2 = Build::new(d.join("src")).out_dir(&out).generate_only().unwrap();
        assert_eq!(art2.methods.len(), 1, "incremental build scanned generated runtime: {:?}", art2.methods);
        let _ = std::fs::remove_dir_all(&d);
    }

    #[test]
    fn readonly_global_writes_include_external_imports() {
        let d = std::env::temp_dir().join(format!("bb-global-ext-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&d);
        std::fs::create_dir_all(d.join("src")).unwrap();
        std::fs::create_dir_all(d.join("shared")).unwrap();
        std::fs::write(d.join("shared/h.ts"), "CONFIG = 1;\n").unwrap();
        std::fs::write(
            d.join("src/a.ts"),
            "import \"../shared/h\";\nexport function f(): number { return 1; }\n",
        )
        .unwrap();
        let out = d.join("out");
        Build::new(d.join("src"))
            .out_dir(&out)
            .generate_only()
            .unwrap();
        let entry = std::fs::read_to_string(out.join("entry.ts")).unwrap();
        assert!(entry.contains("name: \"CONFIG\""), "external write missing: {entry}");
        // Generated imports intentionally use absolute paths for files outside the entry tree;
        // only diagnostics must remain relative so they do not expose the build machine layout.
        let writes = entry.lines().find(|line| line.contains("const GLOBAL_WRITES")).unwrap();
        assert!(writes.contains("file: \"../shared/h.ts\""), "diagnostic must stay relative: {writes}");
        assert!(!writes.contains(&d.to_string_lossy().to_string()), "build path leaked in diagnostic: {writes}");
        let _ = std::fs::remove_dir_all(&d);
    }

    #[test]
    fn mirrored_unchanged_files_also_rewrite_external_imports() {
        let d = std::env::temp_dir().join(format!("bb-mirror-ext-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&d);
        std::fs::create_dir_all(d.join("src")).unwrap();
        std::fs::create_dir_all(d.join("shared")).unwrap();
        let shared = d.join("shared/h.ts");
        std::fs::write(&shared, "export const P = 'p:';\n").unwrap();
        std::fs::write(
            d.join("src/a.ts"),
            "import { P } from \"../shared/h\";\nexport function f(k: string): string { return P + hostGet(k); }\n",
        )
        .unwrap();
        std::fs::write(
            d.join("src/b.ts"),
            "import { P } from \"../shared/h\";\nexport const Q = P + '!';\n",
        )
        .unwrap();
        let out = d.join("out");
        Build::new(d.join("src"))
            .out_dir(&out)
            .generate_only()
            .unwrap();
        let abs = canon(&shared).to_string_lossy().replace('\\', "/");
        for name in ["a.ts", "b.ts"] {
            let body = std::fs::read_to_string(out.join("src").join(name)).unwrap();
            assert!(body.contains(&abs), "{name}: {body}");
        }
        let _ = std::fs::remove_dir_all(&d);
    }
}
