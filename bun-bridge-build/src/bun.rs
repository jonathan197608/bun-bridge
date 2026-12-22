//! 找 bun、挑 target、跑 `bun compile`（本机 AOT / 交叉 --no-aot）。

use std::path::{Path, PathBuf};
use std::process::Command;

#[derive(Debug)]
pub enum BunError {
    NotFound(String),
    Failed(String),
    Spawn(std::io::Error),
}

impl std::fmt::Display for BunError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            BunError::NotFound(b) => write!(
                f,
                "找不到 bun 可执行文件（`{b}`）——装 Bun 1.5+，或设 BUN_BRIDGE_BUN=/path/to/bun，\
                 或设 BUN_BRIDGE_SKIP=1 跳过子端编译"
            ),
            BunError::Failed(m) => write!(f, "bun build 失败：{m}"),
            BunError::Spawn(e) => write!(f, "无法执行 bun：{e}"),
        }
    }
}

impl std::error::Error for BunError {}

/// cargo triple → bun target 名。
///
/// `x86_64-unknown-linux-gnu` → `bun-linux-x64`；`aarch64-apple-darwin` → `bun-darwin-arm64`；
/// `x86_64-unknown-linux-musl` → `bun-linux-x64-musl`。不认识的返回 `None`。
pub fn triple_to_bun(triple: &str) -> Option<String> {
    let segs: Vec<&str> = triple.split('-').collect();
    let arch = *segs.first()?;
    let a = match arch {
        "x86_64" | "amd64" => "x64",
        "aarch64" | "arm64" => "arm64",
        _ => return None, // bun 没有 32 位产物
    };
    let os = segs
        .iter()
        .find(|s| matches!(**s, "linux" | "darwin" | "macos" | "windows"))?;
    let o = match *os {
        "linux" => "linux",
        "darwin" | "macos" => "darwin",
        _ => "windows",
    };
    let musl = o == "linux" && segs.iter().any(|s| *s == "musl");
    Some(if musl {
        format!("bun-{o}-{a}-musl")
    } else {
        format!("bun-{o}-{a}")
    })
}

fn from_parts(os: &str, arch: &str) -> String {
    let o = match os {
        "linux" => "linux",
        "macos" => "darwin",
        "windows" => "windows",
        other => other,
    };
    let a = match arch {
        "x86_64" => "x64",
        "aarch64" => "arm64",
        other => other,
    };
    format!("bun-{o}-{a}")
}

/// 目标平台的 bun target。
///
/// 顺序：`TARGET`（cargo 传给 build script 的 **实际编译目标**，`cargo build --target` 会改它）
/// → `HOST`（跑编译的机器）→ 编译期常量。所以交叉编译时拿到的就是交叉目标，不是宿主。
pub fn default_target() -> String {
    for k in ["TARGET", "HOST"] {
        if let Ok(t) = std::env::var(k) {
            if let Some(b) = triple_to_bun(&t) {
                return b;
            }
        }
    }
    from_parts(std::env::consts::OS, std::env::consts::ARCH)
}

/// 跑构建的机器（`HOST`），用来判断能不能用 `--aot`
pub fn host_target() -> String {
    if let Ok(t) = std::env::var("HOST") {
        if let Some(b) = triple_to_bun(&t) {
            return b;
        }
    }
    from_parts(std::env::consts::OS, std::env::consts::ARCH)
}

/// 把用户给的 target 归一：接受 bun 名（`bun-linux-x64`）或 cargo triple（`x86_64-unknown-linux-gnu`）
pub fn normalize_target(t: &str) -> String {
    if t.starts_with("bun-") {
        return t.to_string();
    }
    triple_to_bun(t).unwrap_or_else(|| t.to_string())
}

/// 编译子端二进制，返回产物路径。
pub fn compile(
    bun_bin: &str,
    entry: &Path,
    out: &Path,
    target: &str,
    minify: bool,
    aot: bool,
) -> Result<PathBuf, BunError> {
    let bin = out.join(if cfg!(windows) { "rpc-child.exe" } else { "rpc-child" });
    let mut cmd = Command::new(bun_bin);
    // 统一走 `bun compile`（= `bun build --compile --aot` 的等价简写），
    // 再用 --aot / --no-aot 显式表达意图，不依赖"省略即关闭"的隐式行为。
    cmd.arg("compile");
    if aot {
        // 真原生：39.9 MB 量级，启动无 JIT。`--no-compile-function-source` 只在这里合法。
        cmd.arg("--aot").arg("--no-compile-function-source");
    } else {
        // 交叉构建：bun 不允许跨架构 AOT（`--aot can't cross-compile`），官网要求显式 --no-aot
        cmd.arg("--no-aot");
    }
    cmd.arg("--trim")
        .arg("--trim-locales=en")
        // 纯静态 TS 不需要 eval / new Function
        .arg("--disallow-code-generation-from-strings=strict")
        .arg("--target")
        .arg(target)
        .arg("--outfile")
        .arg(&bin);
    if minify {
        cmd.arg("--minify");
    }
    cmd.arg(entry);

    let output = cmd.output().map_err(BunError::Spawn)?;
    if !output.status.success() {
        return Err(BunError::Failed(format!(
            "{}\n{}",
            output.status,
            String::from_utf8_lossy(&output.stderr)
        )));
    }
    if !bin.exists() {
        return Err(BunError::Failed(format!(
            "bun 退出码 0 但产物不存在：{}",
            bin.display()
        )));
    }
    Ok(bin)
}

/// bun 是否可用（用于给出友好报错）
pub fn probe(bun_bin: &str) -> bool {
    Command::new(bun_bin)
        .arg("--version")
        .output()
        .map(|o| o.status.success())
        .unwrap_or(false)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn triple_mapping() {
        assert_eq!(triple_to_bun("x86_64-unknown-linux-gnu").as_deref(), Some("bun-linux-x64"));
        assert_eq!(triple_to_bun("aarch64-unknown-linux-gnu").as_deref(), Some("bun-linux-arm64"));
        assert_eq!(triple_to_bun("x86_64-unknown-linux-musl").as_deref(), Some("bun-linux-x64-musl"));
        assert_eq!(triple_to_bun("aarch64-apple-darwin").as_deref(), Some("bun-darwin-arm64"));
        assert_eq!(triple_to_bun("x86_64-apple-darwin").as_deref(), Some("bun-darwin-x64"));
        assert_eq!(triple_to_bun("x86_64-pc-windows-msvc").as_deref(), Some("bun-windows-x64"));
        assert_eq!(triple_to_bun("i686-unknown-linux-gnu"), None); // bun 无 32 位
        assert_eq!(triple_to_bun("x86_64-unknown-freebsd"), None);
    }

    #[test]
    fn normalize_accepts_both_forms() {
        assert_eq!(normalize_target("bun-linux-arm64"), "bun-linux-arm64");
        assert_eq!(normalize_target("aarch64-unknown-linux-gnu"), "bun-linux-arm64");
        assert_eq!(normalize_target("weird"), "weird");
    }
}
