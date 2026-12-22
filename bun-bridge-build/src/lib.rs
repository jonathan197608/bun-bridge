//! Build-time half of bun-bridge: scan exported TS functions -> emit the child entry -> `bun compile` (AOT when possible).
//!
//! Typical use, inside the consumer's `build.rs`:
//!
//! ```no_run
//! fn main() {
//!     bun_bridge_build::Build::new(["src/bridge_api.ts"])
//!         .run_and_emit()
//!         .expect("bun-bridge build failed");
//! }
//! ```
//!
//! The artifact path is exported as `cargo:rustc-env=BUN_BRIDGE_CHILD=<abs>` to the runtime crate,
//! so user code only needs `Bridge::start()`.

pub mod bun;
pub mod codegen;
pub mod glob;
pub mod scan;

use std::fmt;
use std::path::{Path, PathBuf};

pub use scan::FnSig;

#[derive(Debug)]
pub enum Error {
    NoEntries,
    /// A pattern matched nothing: fail closed instead of silently generating an empty child
    NoMatch(String),
    Io(std::io::Error),
    Scan(scan::ScanError),
    /// A method name belongs to exactly one side; two exports of the same name in one file also count
    Duplicate(String),
    /// Name or signature too long: the HI length field is u16, so reject it at build time instead of truncating on the wire
    NameTooLong(String),
    Bun(bun::BunError),
}

impl fmt::Display for Error {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Error::NoEntries => write!(f, "no TS entry files given"),
            Error::NoMatch(p) => write!(
                f,
                "pattern `{p}` matched no files (relative paths resolve against CARGO_MANIFEST_DIR)"
            ),
            Error::Io(e) => write!(f, "io: {e}"),
            Error::Scan(e) => write!(f, "scan: {e}"),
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
    /// Entry files after glob expansion (absolute, sorted and deduplicated)
    pub entries: Vec<PathBuf>,
    /// Scanned methods (name + signature); order matches codegen
    pub methods: Vec<FnSig>,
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
    entries: Vec<PathBuf>,
    target: Option<String>,
    bun_bin: String,
    out: Option<PathBuf>,
    minify: bool,
    aot: bool,
    flat_names: bool,
}

impl Build {
    /// One or more TS files, glob supported: `src/**/*.ts`, `src/*.ts`, `src/api?.ts`.
    ///
    /// - Relative paths resolve against `CARGO_MANIFEST_DIR` (build.rs need not care about cwd)
    /// - `**` spans any number of directories (including zero); `*` and `?` stay within one segment
    /// - Character classes `[...]` and brace expansion `{a,b}` are unsupported; write more patterns instead
    /// - Results are sorted and deduplicated; a pattern matching nothing yields `Error::NoMatch`
    /// - Method names must be globally unique across files; a clash yields `Error::Duplicate`
    pub fn new<I, P>(entries: I) -> Self
    where
        I: IntoIterator<Item = P>,
        P: Into<PathBuf>,
    {
        Self {
            entries: entries.into_iter().map(Into::into).collect(),
            target: None,
            bun_bin: std::env::var("BUN_BRIDGE_BUN").unwrap_or_else(|_| "bun".to_string()),
            out: None,
            minify: true,
            aot: true,
            flat_names: false,
        }
    }

    pub fn entry(mut self, p: impl Into<PathBuf>) -> Self {
        self.entries.push(p.into());
        self
    }

    /// Target platform; defaults to the host (x86_64 = amd64). The `BUN_BRIDGE_TARGET` env var wins.
    /// Target platform. Accepts a bun name (`bun-linux-arm64`) or a cargo triple (`aarch64-unknown-linux-gnu`).
    /// When unset: cargo's `TARGET` (what `cargo build --target` requests), then `HOST`, then build-machine detection.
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
        let patterns: Vec<PathBuf> = self.entries.clone();
        let art = self.run()?;
        // Static prefix directory of each glob, so newly added files also retrigger the build
        for p in &patterns {
            if glob::is_glob(p) {
                println!("cargo:rerun-if-changed={}", glob::static_root(p).display());
            }
        }
        // Every actual entry file, so content edits retrigger the build
        for p in &art.entries {
            println!("cargo:rerun-if-changed={}", p.display());
        }
        println!("cargo:rerun-if-changed={}", art.entry_ts.display());
        println!("cargo:rerun-if-env-changed=BUN_BRIDGE_TARGET");
        println!("cargo:rerun-if-env-changed=BUN_BRIDGE_BUN");
        println!("cargo:rustc-env=BUN_BRIDGE_CHILD={}", art.child.display());
        println!("cargo:rustc-env=BUN_BRIDGE_TARGET_NAME={}", art.target);
        Ok(art)
    }

    /// Expand a pattern into (file, naming base directory).
    ///
    /// - glob: base = the pattern's static prefix (`src/**/*.ts` -> `src`); names carry only the sub-path
    /// - literal path: base = project root, so names carry the full relative path (safest without a declared origin)
    fn resolve_entries(&self) -> Result<Vec<(PathBuf, PathBuf)>, Error> {
        let root = manifest_root();
        let mut out: Vec<(PathBuf, PathBuf)> = Vec::new();
        for e in &self.entries {
            if glob::is_glob(e) {
                let hit = glob::expand(e, &root);
                if hit.is_empty() {
                    return Err(Error::NoMatch(e.display().to_string()));
                }
                let base = glob::static_root(e);
                let base_abs = if base.is_absolute() || root.as_os_str().is_empty() {
                    base
                } else {
                    root.join(base)
                };
                eprintln!("[bun-bridge] {} -> {} file(s)", e.display(), hit.len());
                for f in hit {
                    out.push((f, base_abs.clone()));
                }
            } else {
                out.push((e.clone(), root.clone()));
            }
        }
        // A literal path and a glob hit may overlap
        let mut seen = std::collections::HashSet::new();
        out.retain(|(p, _)| seen.insert(p.clone()));
        Ok(out)
    }

    fn run_inner(self, skip_compile: bool) -> Result<Artifact, Error> {
        if self.entries.is_empty() {
            return Err(Error::NoEntries);
        }
        let files = self.resolve_entries()?;
        if files.is_empty() {
            return Err(Error::NoEntries);
        }
        let out = self
            .out
            .clone()
            .or_else(|| std::env::var_os("OUT_DIR").map(PathBuf::from))
            .unwrap_or_else(|| PathBuf::from("target/bun-bridge"));
        std::fs::create_dir_all(&out)?;

        // 1. Protocol runtime (matches the bun-bridge runtime version one to one, embedded as-is)
        write_runtime(&out)?;

        // 2. Scan
        let mut all: Vec<(usize, FnSig)> = Vec::new();
        for (idx, (e, base)) in files.iter().enumerate() {
            let abs = std::path::absolute(e).unwrap_or_else(|_| e.clone());
            let fns = scan::scan_file(&abs)?;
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

        // 3. Emit the entry
        let entries_abs: Vec<PathBuf> = files
            .iter()
            .map(|(e, _)| std::path::absolute(e).unwrap_or_else(|_| e.clone()))
            .collect();
        let entry_ts = codegen::emit_entry(&out, &entries_abs, &all)?;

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
        let child = out.join(if cfg!(windows) { "rpc-child.exe" } else { "rpc-child" });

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
            target,
            skipped: skip_compile,
        })
    }
}

/// Project root: the base for method prefixes and glob-relative paths
fn manifest_root() -> PathBuf {
    std::env::var_os("CARGO_MANIFEST_DIR")
        .map(PathBuf::from)
        .or_else(|| std::env::current_dir().ok())
        .unwrap_or_else(|| PathBuf::from("."))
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
