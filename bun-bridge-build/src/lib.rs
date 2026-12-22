//! bun-bridge 的构建期部分：扫描 TS 导出函数 → 生成子端入口 → `bun compile`（AOT 自适应）。
//!
//! 典型用法（使用方的 `build.rs`）：
//!
//! ```no_run
//! fn main() {
//!     bun_bridge_build::Build::new(["src/bridge_api.ts"])
//!         .run_and_emit()
//!         .expect("bun-bridge build failed");
//! }
//! ```
//!
//! 产物路径会以 `cargo:rustc-env=BUN_BRIDGE_CHILD=<abs>` 传给运行时 crate，
//! 于是业务代码只要 `Bridge::start()`。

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
    /// 通配符一条都没匹配到：fail-close，避免静默生成空子端
    NoMatch(String),
    Io(std::io::Error),
    Scan(scan::ScanError),
    /// 一个方法名只能有一侧实现；同一个文件的导出里出现两次也算
    Duplicate(String),
    /// 方法名/签名超长：HI 帧长度字段是 u16，构建期就拒掉，避免线上静默截断
    NameTooLong(String),
    Bun(bun::BunError),
}

impl fmt::Display for Error {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Error::NoEntries => write!(f, "没有指定任何 TS 入口文件"),
            Error::NoMatch(p) => write!(
                f,
                "通配符 `{p}` 没有匹配到任何文件（相对路径以 CARGO_MANIFEST_DIR 为基准）"
            ),
            Error::Io(e) => write!(f, "io: {e}"),
            Error::Scan(e) => write!(f, "scan: {e}"),
            Error::NameTooLong(n) => write!(f, "{n}"),
            Error::Duplicate(n) => write!(
                f,
                "duplicate method `{n}`: 一个方法名只能有一侧实现，请重命名或只保留一处"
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

/// 构建结果
#[derive(Debug, Clone)]
pub struct Artifact {
    /// 子端二进制绝对路径
    pub child: PathBuf,
    /// 生成的入口 TS
    pub entry_ts: PathBuf,
    /// glob 展开后的实际入口文件（绝对路径，已排序去重）
    pub entries: Vec<PathBuf>,
    /// 扫描到的方法（名字 + 签名），顺序即生成顺序
    pub methods: Vec<FnSig>,
    /// bun 的 target，例如 `bun-linux-x64`
    pub target: String,
    /// 是否因为 `BUN_BRIDGE_SKIP=1` 跳过了编译
    pub skipped: bool,
}

impl Artifact {
    /// 把子端二进制拷到指定目录（部署 / 打包 dist 时用），返回新路径。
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
    /// 一个或多个 TS 文件，支持 glob：`src/**/*.ts`、`src/*.ts`、`src/api?.ts`。
    ///
    /// - 相对路径以 `CARGO_MANIFEST_DIR` 为基准（`build.rs` 里不用关心 cwd）
    /// - `**` 跨任意层目录（含 0 层）；`*` / `?` 只在单个路径段内生效
    /// - 不支持 `[...]` 与 `{a,b}`：需要时多写几条
    /// - 展开结果按路径排序、去重；一条 glob 都没匹配到 → `Error::NoMatch`
    /// - 所有文件的方法名必须全局唯一，撞名 → `Error::Duplicate`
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

    /// 目标平台，默认按宿主推断（x86_64 = amd64）。环境变量 `BUN_BRIDGE_TARGET` 优先。
    /// 目标平台。既接受 bun 名（`bun-linux-arm64`），也接受 cargo triple（`aarch64-unknown-linux-gnu`）。
    /// 不设的话按 `TARGET`（`cargo build --target` 的实际目标）→ `HOST` → 编译机推断。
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

    /// 是否用 `--aot` 编译子端（默认 true）。
    ///
    /// bun 的 `--aot` **不允许跨架构**：`target` 与宿主不一致时会自动降级成普通 `--compile`
    /// 并打印一行警告（交叉构建产物 81–89 MB，启动走 JIT）。要 AOT 就在目标架构的机器上构建。
    pub fn aot(mut self, on: bool) -> Self {
        self.aot = on;
        self
    }

    /// 关掉「路径前缀」：线上方法名只用源码里的函数名（默认是 `<相对路径点分>.<函数名>`）。
    ///
    /// 默认带前缀是为了跨文件天然不撞名：`src/user/api.ts` 的 `add` → `src.user.api.add`。
    /// 只有一个文件、或想自己控制命名时才关。
    pub fn flat_names(mut self) -> Self {
        self.flat_names = true;
        self
    }

    /// 只生成不编译（给 `cargo check` / 离线环境用，也可用 `BUN_BRIDGE_SKIP=1`）
    pub fn generate_only(self) -> Result<Artifact, Error> {
        self.run_inner(true)
    }

    pub fn run(self) -> Result<Artifact, Error> {
        let skip = std::env::var("BUN_BRIDGE_SKIP").map(|v| v == "1").unwrap_or(false);
        self.run_inner(skip)
    }

    /// 在 `build.rs` 里用：跑完顺便打印 cargo 指令（rerun-if-changed / rustc-env）。
    pub fn run_and_emit(self) -> Result<Artifact, Error> {
        let patterns: Vec<PathBuf> = self.entries.clone();
        let art = self.run()?;
        // glob 的静态前缀目录：新增文件也能触发重跑
        for p in &patterns {
            if glob::is_glob(p) {
                println!("cargo:rerun-if-changed={}", glob::static_root(p).display());
            }
        }
        // 每个实际入口文件：内容修改能触发重跑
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

    /// 把 pattern 展开成 (文件, 命名基准目录)。
    ///
    /// - glob：基准 = 该 pattern 的静态前缀目录（`src/**/*.ts` → `src`），方法名只带前缀之后的子路径
    /// - 字面路径：基准 = 项目根，方法名带完整相对路径（没声明起点，全路径最安全）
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
                eprintln!("[bun-bridge] {} → {} 个文件", e.display(), hit.len());
                for f in hit {
                    out.push((f, base_abs.clone()));
                }
            } else {
                out.push((e.clone(), root.clone()));
            }
        }
        // 字面路径 + glob 命中可能重复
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

        // 1. 协议运行时（与 bun-bridge 运行时版本一一对应，直接内嵌）
        write_runtime(&out)?;

        // 2. 扫描
        let mut all: Vec<(usize, FnSig)> = Vec::new();
        for (idx, (e, base)) in files.iter().enumerate() {
            let abs = std::path::absolute(e).unwrap_or_else(|_| e.clone());
            let fns = scan::scan_file(&abs)?;
            if fns.is_empty() {
                eprintln!(
                    "[bun-bridge] warn: {} 里没有扫描到 export 函数（跳过）",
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
                        "{}（{}:{} 与 {}:{}）",
                        f.name,
                        g.name_src,
                        g.line,
                        abs.display(),
                        f.line
                    )));
                }
                // 中文目录名在 UTF-8 下 3 字节/字，名字很容易变长；HI 帧长度字段上限 u16，
                // 这里按 4096 字节兜住，超了直接断链而不是让线上截断出一个假名字。
                const NAME_MAX: usize = 4096;
                for (what, v) in [("name", &f.name), ("params", &f.params), ("ret", &f.ret)] {
                    if v.len() > NAME_MAX {
                        return Err(Error::NameTooLong(format!(
                            "方法 {what} 过长（{} 字节 > {NAME_MAX}）：`{}`（{}:{}）",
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

        // 3. 生成入口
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
            // 必须走 cargo:warning，build script 的 stderr 在正常构建里会被 cargo 吞掉
            println!(
                "cargo:warning=bun-bridge: target {target} != host {host}，bun 的 --aot 不支持跨架构，已自动改用 bun compile --no-aot（约 78 MB、启动走 JIT）。要 AOT 请在 {target} 机器上构建"
            );
        }
        let child = out.join(if cfg!(windows) { "rpc-child.exe" } else { "rpc-child" });

        // 4. 编译
        if skip_compile {
            eprintln!(
                "[bun-bridge] BUN_BRIDGE_SKIP=1：只生成 {}，未编译子端",
                entry_ts.display()
            );
        } else {
            if !bun::probe(&self.bun_bin) {
                return Err(Error::Bun(bun::BunError::NotFound(self.bun_bin.clone())));
            }
            bun::compile(&self.bun_bin, &entry_ts, &out, &target, self.minify, aot)?;
            eprintln!(
                "[bun-bridge] {} 个方法 → {}（target {target}{}）",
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

/// 项目根：方法名前缀与 glob 相对路径都以它为基准
fn manifest_root() -> PathBuf {
    std::env::var_os("CARGO_MANIFEST_DIR")
        .map(PathBuf::from)
        .or_else(|| std::env::current_dir().ok())
        .unwrap_or_else(|| PathBuf::from("."))
}

/// 文件 → 方法名前缀（相对命名基准目录）：`src/user/api.ts` 相对 `src` → `user.api`。
///
/// 若相对化失败（文件在该目录之外），退化成文件名 `api`。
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
        // 只在内容变化时写，避免每次 build 都刷新 mtime 触发重编
        if std::fs::read_to_string(&p).ok().as_deref() != Some(*body) {
            std::fs::write(p, body)?;
        }
    }
    Ok(())
}
