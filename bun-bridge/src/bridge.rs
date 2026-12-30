//! One-stop handle for the host (Rust parent): spawn the child, create the arena, run the IO threads, reap on drop.

use std::io;
use std::path::{Path, PathBuf};
use std::process::{Child, Command, Stdio};
use std::sync::Arc;
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use tokio::sync::Notify;

use serde_json::Value;

use crate::io_blocking;
use crate::rpc::{Handler, Out, Peer, RpcErr};
use crate::shm::{self, Shm};

/// Startup options. Every field has an env-var fallback; typical code only calls `Bridge::start()`.
#[derive(Debug, Clone)]
pub struct BridgeConfig {
    /// Child binary; defaults to the compile-time `BUN_BRIDGE_CHILD`, falling back to the env var of the same name.
    pub child: PathBuf,
    /// Bytes per slot (a 100 MB payload is ~133 MB once base64-encoded, hence the 1.3x headroom)
    pub shm_slot: usize,
    /// Number of slots (hard rule: `count >= 2 * concurrency + 2`)
    pub shm_count: usize,
    /// Arena file; defaults to `<tmp>/bun-bridge-<pid>-<nanos>.shm`
    pub shm_path: Option<PathBuf>,
    /// Default call timeout
    pub timeout: Duration,
    /// Extra command-line arguments passed to the child
    pub args: Vec<String>,
    /// Whether the child inherits stderr (default: yes, so its logs reach the parent's stderr)
    pub inherit_stderr: bool,
    /// Read-only globals pushed one-way to the child in HI (parent-only)
    pub readonly_globals: Vec<(String, Value)>,
}

impl Default for BridgeConfig {
    fn default() -> Self {
        Self {
            child: default_child(),
            shm_slot: env_usize("RPC_SHM_SLOT", 128 << 20),
            shm_count: env_usize("RPC_SHM_COUNT", 12),
            shm_path: std::env::var_os("RPC_SHM").map(PathBuf::from),
            // Cap at ~49.7 days so Instant + timeout cannot overflow on absurd env values.
            timeout: Duration::from_millis(env_timeout_ms()),
            args: Vec::new(),
            inherit_stderr: true,
            readonly_globals: Vec::new(),
        }
    }
}

impl BridgeConfig {
    /// Env overrides: `BUN_BRIDGE_CHILD` / `RPC_SHM` / `RPC_SHM_SLOT` / `RPC_SHM_COUNT` / `BUN_BRIDGE_TIMEOUT_MS`
    pub fn from_env() -> Self {
        Self::default()
    }

    pub fn child(mut self, p: impl Into<PathBuf>) -> Self {
        self.child = p.into();
        self
    }

    /// Heavy preset: 100 MB payloads at 10-way concurrency
    pub fn heavy(mut self) -> Self {
        self.shm_slot = 128 << 20;
        self.shm_count = 24;
        self.timeout = Duration::from_secs(60);
        self
    }

    /// Declare a read-only global pushed one-way to the child during HI negotiation.
    /// The child verifies the read-only flag and that its JS/TS sources never reassign the name.
    pub fn readonly_global(mut self, name: impl Into<String>, value: Value) -> Self {
        self.readonly_globals.push((name.into(), value));
        self
    }
}

fn env_usize(k: &str, d: usize) -> usize {
    std::env::var(k).ok().and_then(|v| v.parse().ok()).unwrap_or(d)
}

fn env_timeout_ms() -> u64 {
    std::env::var("BUN_BRIDGE_TIMEOUT_MS")
        .ok()
        .and_then(|v| v.parse::<u64>().ok())
        .unwrap_or(20_000)
        .min(u32::MAX as u64)
}

/// Default child path: the `BUN_BRIDGE_CHILD` env var, else `rpc-child` next to the main binary (deployed layout)
fn default_child() -> PathBuf {
    if let Some(p) = std::env::var_os("BUN_BRIDGE_CHILD") {
        return PathBuf::from(p);
    }
    let name = if cfg!(windows) { "rpc-child.exe" } else { "rpc-child" };
    std::env::current_exe()
        .ok()
        .and_then(|p| p.parent().map(|d| d.join(name)))
        .unwrap_or_else(|| PathBuf::from(name))
}

#[derive(Debug)]
pub enum BridgeError {
    ChildMissing(PathBuf),
    Spawn(io::Error),
    Shm(io::Error),
    Handshake(String),
}

impl std::fmt::Display for BridgeError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            BridgeError::ChildMissing(p) => write!(
                f,
                "child binary not found at {}: check that build.rs runs bun-bridge-build, or set BUN_BRIDGE_CHILD",
                p.display()
            ),
            BridgeError::Spawn(e) => write!(f, "spawn failed: {e}"),
            BridgeError::Shm(e) => write!(f, "shm failed: {e}"),
            BridgeError::Handshake(m) => write!(f, "handshake failed: {m}"),
        }
    }
}

impl std::error::Error for BridgeError {}

impl From<io::Error> for BridgeError {
    fn from(e: io::Error) -> Self {
        BridgeError::Spawn(e)
    }
}

/// How long `Drop` waits for the child to exit on its own after stdin EOF before killing it
const EXIT_GRACE: Duration = Duration::from_secs(2);

pub struct Bridge {
    peer: Arc<Peer>,
    child: Child,
    shm_path: Option<PathBuf>,
    /// Only the default, library-generated arena is unlinked on drop; a caller-supplied path may be shared.
    owns_shm: bool,
    /// Identity of the arena file created by us, so drop never unlinks a replaced path.
    shm_ident: Option<(u64, u64)>,
    writer_stop: Arc<Notify>,
    _reader: Option<std::thread::JoinHandle<()>>,
    _writer: Option<std::thread::JoinHandle<()>>,
}

impl Bridge {
    /// Start with default options (child path injected by build.rs).
    pub async fn start() -> Result<Self, BridgeError> {
        Self::start_with(BridgeConfig::default()).await
    }

    /// Start with an explicit child path (in development usually `bun_bridge::child!()`)
    pub async fn start_at(p: impl Into<PathBuf>) -> Result<Self, BridgeError> {
        Self::start_with(BridgeConfig::default().child(p)).await
    }

    pub async fn start_at_with_setup<F>(p: impl Into<PathBuf>, setup: F) -> Result<Self, BridgeError>
    where
        F: FnOnce(&Arc<Peer>) + 'static,
    {
        Self::start_with_setup(BridgeConfig::default().child(p), setup).await
    }

    /// Start and declare parent-side methods first: `setup` runs before HI, so its methods join the negotiation.
    ///
    /// ```no_run
    /// # async fn f() -> Result<(), Box<dyn std::error::Error>> {
    /// let b = bun_bridge::Bridge::start_with_setup(Default::default(), |peer| {
    ///     peer.register("log", "s", "s", bun_bridge::handler(|(m,): (String,), _| async move {
    ///         Ok(bun_bridge::Out::Val(serde_json::json!(m)))
    ///     })).expect("register log");
    /// })
    /// .await?;
    /// # Ok(()) }
    /// ```
    pub async fn start_with_setup<F>(cfg: BridgeConfig, setup: F) -> Result<Self, BridgeError>
    where
        F: FnOnce(&Arc<Peer>) + 'static,
    {
        Self::start_inner(cfg, Some(Box::new(setup))).await
    }

    pub async fn start_with(cfg: BridgeConfig) -> Result<Self, BridgeError> {
        Self::start_inner(cfg, None).await
    }

    async fn start_inner(
        cfg: BridgeConfig,
        setup: Option<Box<dyn FnOnce(&Arc<Peer>)>>,
    ) -> Result<Self, BridgeError> {
        if !cfg.child.exists() {
            return Err(BridgeError::ChildMissing(cfg.child.clone()));
        }

        // 1. Arena: the parent creates it, the child joins. Only a library-generated arena is unlinked.
        let user_shm = cfg.shm_path.is_some();
        let shm_path = cfg.shm_path.clone().unwrap_or_else(default_shm_path);
        if let Some(dir) = shm_path.parent() {
            let _ = std::fs::create_dir_all(dir);
        }
        // Only a file we actually created may be unlinked on any failure path; `Shm::create`
        // removes its own fresh file on failure and never deletes a pre-existing or replaced path.
        let mut shm_ident = None;
        let shm = match Shm::create(shm_path.to_string_lossy().as_ref(), cfg.shm_slot, cfg.shm_count) {
            Ok(s) => {
                shm_ident = s.fresh_identity();
                Some(Arc::new(s))
            }
            Err(e) => {
                eprintln!(
                    "[bun-bridge] shm unavailable at {}: {e} (strings and bytes cannot be transferred)",
                    shm_path.display()
                );
                None
            }
        };
        let cleanup_owned = |path: &Path| {
            if !user_shm {
                shm::remove_fresh(path, shm_ident);
            }
        };

        // Endpoint is created before spawn so invalid config fails without launching a child.
        let has_shm = shm.is_some();
        let (peer, out_rx) = Peer::new("rust-parent", 8192, shm, 1);
        peer.set_default_timeout(cfg.timeout);
        for (name, value) in &cfg.readonly_globals {
            if let Err(e) = peer.set_readonly_global(name.clone(), value.clone()) {
                cleanup_owned(&shm_path);
                return Err(BridgeError::Handshake(e.message));
            }
        }

        // Parent methods must be registered before HI. Run setup before spawn so a panicking
        // setup closure cannot leave a live child or a freshly-created arena behind.
        if let Some(f) = setup {
            if std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| f(&peer))).is_err() {
                cleanup_owned(&shm_path);
                return Err(BridgeError::Handshake("parent setup panicked".into()));
            }
        }

        // 2. Spawn: fd0/fd1 belong to the protocol, stderr is left for logs
        let mut cmd = Command::new(&cfg.child);
        cmd.args(&cfg.args)
            .env("RPC_SHM", &shm_path)
            .env("RPC_SHM_SLOT", cfg.shm_slot.to_string())
            .env("RPC_SHM_COUNT", cfg.shm_count.to_string())
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(if cfg.inherit_stderr {
                Stdio::inherit()
            } else {
                Stdio::null()
            });
        // Only tell the child about an arena the parent actually created. If `Shm::create` failed,
        // leaving RPC_SHM set would make the child create a second arena of its own (e.g. under a
        // different cwd for a relative path), producing asymmetric shm state between the two sides.
        if has_shm {
            cmd.env("RPC_SHM_JOIN", "1");
        } else {
            cmd.env_remove("RPC_SHM");
            cmd.env_remove("RPC_SHM_JOIN");
        }
        #[cfg(target_os = "linux")]
        #[allow(unused_unsafe)] // newer toolchains infer the enclosing `pre_exec` unsafe context
        {
            use std::os::unix::process::CommandExt;
            let ppid = unsafe { libc::getpid() };
            // No orphan child, however the parent dies. `pre_exec` is unsafe since Rust 1.84:
            // the closure runs between fork and exec, so only async-signal-safe syscalls are
            // permitted here (prctl/getppid/kill are direct syscalls and do not allocate).
            unsafe {
                cmd.pre_exec(move || {
                    unsafe { libc::prctl(libc::PR_SET_PDEATHSIG, libc::SIGKILL) };
                    // Close the fork/prctl race: parent already gone -> die now
                    if unsafe { libc::getppid() } != ppid {
                        unsafe { libc::kill(libc::getpid(), libc::SIGKILL) };
                    }
                    Ok(())
                });
            }
        }
        let mut child = match cmd.spawn() {
            Ok(c) => c,
            Err(e) => {
                cleanup_owned(&shm_path);
                return Err(BridgeError::Spawn(e));
            }
        };
        let child_out = child.stdout.take().expect("stdout piped");
        let child_in = child.stdin.take().expect("stdin piped");

        // 3. Endpoint: parent ids start at 1 (odd), child ids start at 2 (even)
        let writer_stop = Arc::new(Notify::new());
        let writer =
            match io_blocking::spawn_writer(peer.clone(), child_in, out_rx, writer_stop.clone()) {
            Ok(t) => t,
            Err(e) => {
                let _ = child.kill();
                let _ = child.wait();
                cleanup_owned(&shm_path);
                return Err(BridgeError::Spawn(e));
            }
        };
        let reader = match io_blocking::spawn_reader(peer.clone(), child_out) {
            Ok(t) => t,
            Err(e) => {
                writer_stop.notify_one();
                let _ = child.kill();
                let _ = child.wait();
                cleanup_owned(&shm_path);
                return Err(BridgeError::Spawn(e));
            }
        };
        peer.start(); // send HI: each side declares its method table

        Ok(Self {
            peer,
            child,
            shm_path: Some(shm_path),
            owns_shm: !user_shm,
            shm_ident,
            writer_stop,
            _reader: Some(reader),
            _writer: Some(writer),
        })
    }

    /// Underlying endpoint (for advanced use such as `call_mi` / blob helpers)
    pub fn peer(&self) -> &Arc<Peer> {
        &self.peer
    }

    /// Declare a method the Bun side may call. One char per param type (`s y n b z`); `ret` is one of `s j b v`.
    /// Must be called before HI (`Bridge::start_with_setup`); returns an error if called afterwards.
    pub fn register(&self, name: &str, params: &str, ret: &str, h: Handler) -> Result<(), RpcErr> {
        self.peer.register(name, params, ret, h)
    }

    /// Push a read-only global to the child. Must be called before HI (normally via
    /// `BridgeConfig::readonly_global` or `start_with_setup`), otherwise returns an error.
    pub fn set_readonly_global(
        &self,
        name: impl Into<String>,
        value: Value,
    ) -> Result<(), RpcErr> {
        self.peer.set_readonly_global(name, value)
    }

    /// Call a child method (returns `Out`: `Val(Value)` or `Bytes(Vec<u8>)`)
    pub async fn call(&self, method: &str, params: Value) -> Result<Out, RpcErr> {
        self.peer.call(method, params).await
    }

    pub async fn call_with_timeout(
        &self,
        method: &str,
        params: Value,
        timeout: Duration,
    ) -> Result<Out, RpcErr> {
        self.peer.call_with_timeout(method, params, timeout).await
    }

    /// Call with out-of-band bytes: put `blob_ref(i)` at the matching position in `params`
    pub async fn call_blob(
        &self,
        method: &str,
        params: Value,
        blobs: Vec<Vec<u8>>,
    ) -> Result<Out, RpcErr> {
        self.peer.call_blob(method, params, blobs).await
    }

    /// Fire-and-forget notification (no reply awaited)
    pub async fn notify(&self, method: &str, params: Value) -> bool {
        self.peer.notify(method, params).await
    }

    /// Wait for startup negotiation (`call` waits too, so this is rarely needed)
    pub async fn wait_ready(&self) -> Result<(), RpcErr> {
        self.peer.wait_ready().await
    }

    /// Negotiated union method table (index equals the wire `mi`)
    pub fn method_table(&self) -> Vec<String> {
        self.peer.method_table()
    }

    /// Whether the child is alive (false once the parent reads EOF)
    pub fn is_alive(&mut self) -> bool {
        matches!(self.child.try_wait(), Ok(None))
    }

    /// Child pid (for logging and supervision)
    pub fn child_pid(&self) -> u32 {
        self.child.id()
    }
}

impl Drop for Bridge {
    fn drop(&mut self) {
        // Quietly close the endpoint and the child's stdin (EOF), let the child exit on its own,
        // then kill only if it has not exited within EXIT_GRACE; finally remove the arena.
        self.peer.silence();
        self.peer.shutdown_quiet("bridge dropped");
        self.writer_stop.notify_one();
        let deadline = Instant::now() + EXIT_GRACE;
        loop {
            match self.child.try_wait() {
                Ok(Some(_)) => break,
                Ok(None) if Instant::now() < deadline => {
                    std::thread::sleep(Duration::from_millis(10));
                }
                _ => break,
            }
        }
        if matches!(self.child.try_wait(), Ok(None)) {
            let _ = self.child.kill();
            let _ = self.child.wait();
        }
        if self.owns_shm {
            if let Some(p) = self.shm_path.take() {
                shm::remove_fresh(&p, self.shm_ident);
            }
        }
    }
}

fn default_shm_path() -> PathBuf {
    static SEQ: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);
    let nanos = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_nanos())
        .unwrap_or(0);
    // A monotonic per-process suffix prevents two bridges created in the same clock tick from
    // colliding on one arena path (which would hit the live-creator pid check and degrade to no shm).
    let seq = SEQ.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
    let name = format!("bun-bridge-{}-{nanos}-{seq}.shm", std::process::id());
    let base = if Path::new("/dev/shm").is_dir() {
        PathBuf::from("/dev/shm")
    } else {
        std::env::temp_dir()
    };
    base.join(name)
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::collections::HashSet;

    #[test]
    fn default_shm_paths_are_unique_within_one_process() {
        let paths: HashSet<_> = (0..64).map(|_| default_shm_path()).collect();
        assert_eq!(paths.len(), 64, "each bridge in one process needs its own arena path");
        assert!(paths.iter().all(|p| p.extension().is_some_and(|e| e == "shm")));
    }
}
