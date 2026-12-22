//! 父端（Rust 主进程）的一体化句柄：spawn 子端 + 建 arena + 收发线程 + 生命周期回收。

use std::io;
use std::path::{Path, PathBuf};
use std::process::{Child, Command, Stdio};
use std::sync::Arc;
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use serde_json::Value;

use crate::io_blocking;
use crate::rpc::{Handler, Out, Peer, RpcErr};
use crate::shm::Shm;

/// 启动参数。全部有环境变量兜底，正常业务只写 `Bridge::start()`。
#[derive(Debug, Clone)]
pub struct BridgeConfig {
    /// 子端二进制；默认取编译期注入的 `BUN_BRIDGE_CHILD`，再退回 `BUN_BRIDGE_CHILD` 环境变量。
    pub child: PathBuf,
    /// 单槽大小（一个 100 MB 的 base64 约 133 MB，按 1.3× 留余量）
    pub shm_slot: usize,
    /// 槽位数（硬规则 `count ≥ 2 × 并发 + 2`）
    pub shm_count: usize,
    /// arena 文件；默认 `<tmp>/bun-bridge-<pid>-<nanos>.shm`
    pub shm_path: Option<PathBuf>,
    /// 默认调用超时
    pub timeout: Duration,
    /// 追加给子端的命令行参数
    pub args: Vec<String>,
    /// 子端 stderr 是否继承父进程（默认继承，日志直接进父端 stderr）
    pub inherit_stderr: bool,
}

impl Default for BridgeConfig {
    fn default() -> Self {
        Self {
            child: default_child(),
            shm_slot: env_usize("RPC_SHM_SLOT", 128 << 20),
            shm_count: env_usize("RPC_SHM_COUNT", 12),
            shm_path: std::env::var_os("RPC_SHM").map(PathBuf::from),
            timeout: Duration::from_millis(env_usize("BUN_BRIDGE_TIMEOUT_MS", 20_000) as u64),
            args: Vec::new(),
            inherit_stderr: true,
        }
    }
}

impl BridgeConfig {
    /// 环境变量覆盖：`BUN_BRIDGE_CHILD` / `RPC_SHM` / `RPC_SHM_SLOT` / `RPC_SHM_COUNT` / `BUN_BRIDGE_TIMEOUT_MS`
    pub fn from_env() -> Self {
        Self::default()
    }

    pub fn child(mut self, p: impl Into<PathBuf>) -> Self {
        self.child = p.into();
        self
    }

    /// 大字符串业务：100 MB × 10 并发
    pub fn heavy(mut self) -> Self {
        self.shm_slot = 128 << 20;
        self.shm_count = 24;
        self.timeout = Duration::from_secs(60);
        self
    }
}

fn env_usize(k: &str, d: usize) -> usize {
    std::env::var(k).ok().and_then(|v| v.parse().ok()).unwrap_or(d)
}

/// 子端默认路径：`BUN_BRIDGE_CHILD` 环境变量 → 主二进制同目录的 `rpc-child`（部署形态）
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
                "child binary not found at {} — 检查 build.rs 是否跑了 bun-bridge-build，或设 BUN_BRIDGE_CHILD",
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

pub struct Bridge {
    peer: Arc<Peer>,
    child: Child,
    shm_path: Option<PathBuf>,
    _reader: Option<std::thread::JoinHandle<()>>,
    _writer: Option<std::thread::JoinHandle<()>>,
}

impl Bridge {
    /// 用默认配置启动（子端路径来自 build.rs 注入）。
    pub async fn start() -> Result<Self, BridgeError> {
        Self::start_with(BridgeConfig::default()).await
    }

    /// 显式指定子端路径（开发态常用 `bun_bridge::child!()`）
    pub async fn start_at(p: impl Into<PathBuf>) -> Result<Self, BridgeError> {
        Self::start_with(BridgeConfig::default().child(p)).await
    }

    pub async fn start_at_with_setup<F>(p: impl Into<PathBuf>, setup: F) -> Result<Self, BridgeError>
    where
        F: FnOnce(&Arc<Peer>) + 'static,
    {
        Self::start_with_setup(BridgeConfig::default().child(p), setup).await
    }

    /// 带「父端方法声明」的启动：`setup` 在发 HI 之前执行，所以声明的方法会进协商表。
    ///
    /// ```no_run
    /// # async fn f() -> Result<(), Box<dyn std::error::Error>> {
    /// let b = bun_bridge::Bridge::start_with_setup(Default::default(), |peer| {
    ///     peer.register("log", "s", "s", bun_bridge::handler(|(m,): (String,), _| async move {
    ///         Ok(bun_bridge::Out::Val(serde_json::json!(m)))
    ///     }));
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

        // 1. arena：父端建，子端 join
        let shm_path = cfg.shm_path.clone().unwrap_or_else(default_shm_path);
        if let Some(dir) = shm_path.parent() {
            let _ = std::fs::create_dir_all(dir);
        }
        let shm = match Shm::create(shm_path.to_string_lossy().as_ref(), cfg.shm_slot, cfg.shm_count) {
            Ok(s) => Some(Arc::new(s)),
            Err(e) => {
                eprintln!(
                    "[bun-bridge] shm unavailable at {}: {e}（字符串/字节将无法传输）",
                    shm_path.display()
                );
                None
            }
        };

        // 2. spawn：fd0/fd1 归协议，stderr 留给日志
        let mut cmd = Command::new(&cfg.child);
        cmd.args(&cfg.args)
            .env("RPC_SHM", &shm_path)
            .env("RPC_SHM_JOIN", "1")
            .env("RPC_SHM_SLOT", cfg.shm_slot.to_string())
            .env("RPC_SHM_COUNT", cfg.shm_count.to_string())
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(if cfg.inherit_stderr {
                Stdio::inherit()
            } else {
                Stdio::null()
            });
        #[cfg(unix)]
        unsafe {
            use std::os::unix::process::CommandExt;
            // 父端任何方式死亡都不留孤儿
            cmd.pre_exec(|| {
                libc::prctl(libc::PR_SET_PDEATHSIG, libc::SIGKILL);
                Ok(())
            });
        }
        let mut child = cmd.spawn().map_err(BridgeError::Spawn)?;
        let child_out = child.stdout.take().expect("stdout piped");
        let child_in = child.stdin.take().expect("stdin piped");

        // 3. 端点：父端 id 从 1 起（奇数），子端从 2 起（偶数）
        let (peer, out_rx) = Peer::new("rust-parent", 8192, shm, 1);
        peer.set_default_timeout(cfg.timeout);
        // 父端自己的方法必须在发 HI 之前声明，否则进不了协商表
        if let Some(f) = setup {
            f(&peer);
        }
        let writer = io_blocking::spawn_writer(child_in, out_rx);
        let reader = io_blocking::spawn_reader(peer.clone(), child_out);
        peer.start(); // 发 HI：双方各自声明方法表

        Ok(Self {
            peer,
            child,
            shm_path: Some(shm_path),
            _reader: Some(reader),
            _writer: Some(writer),
        })
    }

    /// 底层端点（需要 `call_mi` / `blob` 等高级用法时用）
    pub fn peer(&self) -> &Arc<Peer> {
        &self.peer
    }

    /// 声明一个「Bun 可以调用我」的方法。`params` 每字符一个类型（`s y n b z`），`ret` 是 `s j b v`。
    pub fn register(&self, name: &str, params: &str, ret: &str, h: Handler) {
        self.peer.register(name, params, ret, h);
    }

    /// 调用子端方法（返回 `Out`：`Val(Value)` 或 `Bytes(Vec<u8>)`）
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

    /// 带外置字节的调用：`params` 里对应位置放 `blob_ref(i)`
    pub async fn call_blob(
        &self,
        method: &str,
        params: Value,
        blobs: Vec<Vec<u8>>,
    ) -> Result<Out, RpcErr> {
        self.peer.call_blob(method, params, blobs).await
    }

    /// 单向通知（不等返回）
    pub async fn notify(&self, method: &str, params: Value) -> bool {
        self.peer.notify(method, params).await
    }

    /// 等启动协商完成（`call` 内部也会等，一般不用显式调）
    pub async fn wait_ready(&self) -> Result<(), RpcErr> {
        self.peer.wait_ready().await
    }

    /// 协商后的并集方法表（下标即线上 `mi`）
    pub fn method_table(&self) -> Vec<String> {
        self.peer.method_table()
    }

    /// 子端还活着吗（父端已读到 EOF 时为 false）
    pub fn is_alive(&mut self) -> bool {
        matches!(self.child.try_wait(), Ok(None))
    }

    /// 子端 pid（日志 / 监督用）
    pub fn child_pid(&self) -> u32 {
        self.child.id()
    }
}

impl Drop for Bridge {
    fn drop(&mut self) {
        // 先关端点（让读线程退出），再收子端，最后删 arena
        self.peer.silence();
        self.peer.shutdown_quiet("bridge dropped");
        let _ = self.child.kill();
        let _ = self.child.wait();
        if let Some(p) = self.shm_path.take() {
            let _ = std::fs::remove_file(p);
        }
    }
}

fn default_shm_path() -> PathBuf {
    let nanos = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_nanos())
        .unwrap_or(0);
    let name = format!("bun-bridge-{}-{nanos}.shm", std::process::id());
    let base = if Path::new("/dev/shm").is_dir() {
        PathBuf::from("/dev/shm")
    } else {
        std::env::temp_dir()
    };
    base.join(name)
}
