//! Locate bun, pick a target, run `bun compile` (AOT locally, `--no-aot` when cross-compiling).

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
                "cannot find the bun executable (`{b}`) - install Bun 1.5+, or set BUN_BRIDGE_BUN=/path/to/bun, \
                 or set BUN_BRIDGE_SKIP=1 to skip building the child"
            ),
            BunError::Failed(m) => write!(f, "bun build failed: {m}"),
            BunError::Spawn(e) => write!(f, "cannot run bun: {e}"),
        }
    }
}

impl std::error::Error for BunError {}

/// cargo triple -> bun target name.
///
/// `x86_64-unknown-linux-gnu` → `bun-linux-x64`；`aarch64-apple-darwin` → `bun-darwin-arm64`；
/// `x86_64-unknown-linux-musl` -> `bun-linux-x64-musl`. Unrecognized triples yield `None`.
pub fn triple_to_bun(triple: &str) -> Option<String> {
    let segs: Vec<&str> = triple.split('-').collect();
    let arch = *segs.first()?;
    let a = match arch {
        "x86_64" | "amd64" => "x64",
        "aarch64" | "arm64" => "arm64",
        _ => return None, // bun ships no 32-bit artifacts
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

/// bun target of the build target.
///
/// Order: cargo's `TARGET` (the **actual build target** handed to the build script; `cargo build --target` changes it)
/// -> `HOST` (the machine running the build) -> a compile-time constant. Cross builds therefore see the cross target.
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

/// Build machine (`HOST`), used to decide whether `--aot` is possible
pub fn host_target() -> String {
    if let Ok(t) = std::env::var("HOST") {
        if let Some(b) = triple_to_bun(&t) {
            return b;
        }
    }
    from_parts(std::env::consts::OS, std::env::consts::ARCH)
}

/// Normalize a user target: accepts a bun name (`bun-linux-x64`) or a cargo triple (`x86_64-unknown-linux-gnu`)
pub fn normalize_target(t: &str) -> String {
    if t.starts_with("bun-") {
        return t.to_string();
    }
    triple_to_bun(t).unwrap_or_else(|| t.to_string())
}

/// Output filename for the compiled child, derived from the **target** rather than the build
/// machine OS so cross-compiling from Linux/macOS to Windows still produces `rpc-child.exe`.
pub fn child_bin_name(target: &str) -> &'static str {
    if target.contains("windows") {
        "rpc-child.exe"
    } else {
        "rpc-child"
    }
}

/// Compile the child binary and return the artifact path.
pub fn compile(
    bun_bin: &str,
    entry: &Path,
    out: &Path,
    target: &str,
    minify: bool,
    aot: bool,
) -> Result<PathBuf, BunError> {
    let bin = out.join(child_bin_name(target));
    let mut cmd = Command::new(bun_bin);
    // Always go through `bun compile` (shorthand for `bun build --compile --aot`),
    // then state intent explicitly with --aot / --no-aot instead of relying on an implicit default.
    cmd.arg("compile");
    if aot {
        // True native: ~39.9 MB with no JIT at startup. `--no-compile-function-source` is only valid here.
        cmd.arg("--aot").arg("--no-compile-function-source");
    } else {
        // Cross build: bun rejects cross-arch AOT (`--aot can't cross-compile`), and the docs require an explicit --no-aot
        cmd.arg("--no-aot");
    }
    cmd.arg("--trim")
        .arg("--trim-locales=en")
        // Static TS needs neither eval nor new Function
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
            "bun exited 0 but produced no artifact: {}",
            bin.display()
        )));
    }
    Ok(bin)
}

/// Whether bun is usable (for friendly errors)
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
        assert_eq!(triple_to_bun("i686-unknown-linux-gnu"), None); // bun has no 32-bit build
        assert_eq!(triple_to_bun("x86_64-unknown-freebsd"), None);
    }

    #[test]
    fn normalize_accepts_both_forms() {
        assert_eq!(normalize_target("bun-linux-arm64"), "bun-linux-arm64");
        assert_eq!(normalize_target("aarch64-unknown-linux-gnu"), "bun-linux-arm64");
        assert_eq!(normalize_target("weird"), "weird");
    }

    #[test]
    fn child_bin_name_follows_target() {
        assert_eq!(child_bin_name("bun-windows-x64"), "rpc-child.exe");
        assert_eq!(child_bin_name("x86_64-pc-windows-msvc"), "rpc-child.exe");
        assert_eq!(child_bin_name("bun-linux-x64"), "rpc-child");
        assert_eq!(child_bin_name("bun-darwin-arm64"), "rpc-child");
    }
}
