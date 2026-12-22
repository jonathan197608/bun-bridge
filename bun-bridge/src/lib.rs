//! bun-bridge —— Rust 主进程 ⇄ Bun 子进程的双向函数调用桥。
//!
//! 形态固定：**Rust 是父进程（主端，1.2 MB 级），Bun 是子进程（`bun compile --aot` 原生二进制）**。
//! 通道是 stdin/stdout 上的定长二进制帧；字符串 / 字节走 `/dev/shm` 零拷贝。
//!
//! 三行起步：
//!
//! ```no_run
//! # async fn demo() -> Result<(), Box<dyn std::error::Error>> {
//! // 子端路径：BUN_BRIDGE_CHILD 环境变量，或主二进制同目录的 rpc-child。
//! // 开发态最省事的是 build.rs 注入的 bun_bridge::child!()。
//! let bridge = bun_bridge::Bridge::start().await?;
//! let n = bridge.call("add", serde_json::json!([1, 2])).await?.into_val();
//! assert_eq!(n, serde_json::json!(3));
//! # Ok(()) }
//! ```
//!
//! 双向：父端也能被调用。
//!
//! ```no_run
//! # use std::sync::Arc;
//! # async fn demo() -> Result<(), Box<dyn std::error::Error>> {
//! let bridge = bun_bridge::Bridge::start().await?;
//! bridge.register("log", "s", "v", bun_bridge::handler(|msg: String, _| async move {
//!     eprintln!("child said: {msg}");
//!     Ok(bun_bridge::Out::Val(serde_json::Value::Null))
//! }));
//! # Ok(()) }
//! ```

mod bridge;
mod io_blocking;
pub mod methods;
pub mod rpc;
pub mod shm;
pub mod wire;

pub use bridge::{Bridge, BridgeConfig, BridgeError};
pub use rpc::{blob_ref, Handler, Out, Peer, RpcErr};
pub use wire::SigEntry;

/// 编译期由 `bun-bridge-build` 注入的子端产物路径。
///
/// **必须在使用方 crate 里展开**（`cargo:rustc-env` 只作用于产生它的 crate）：
///
/// ```ignore
/// let bridge = bun_bridge::Bridge::start_at(bun_bridge::child!()).await?;
/// ```
#[macro_export]
macro_rules! child {
    () => {
        ::std::path::Path::new(env!("BUN_BRIDGE_CHILD"))
    };
}

/// 把「入参元组 → 异步业务」包成 `Handler`，脏参数在边界变成 `bad params: …`。
///
/// ```
/// # use serde_json::Value;
/// let h = bun_bridge::handler(|(a, b): (i64, i64), _peer| async move {
///     Ok(bun_bridge::Out::Val(serde_json::json!(a + b)))
/// });
/// ```
pub fn handler<P, F, Fut>(f: F) -> Handler
where
    P: serde::de::DeserializeOwned + Send + 'static,
    F: Fn(P, std::sync::Arc<Peer>) -> Fut + Send + Sync + 'static,
    Fut: std::future::Future<Output = Result<Out, RpcErr>> + Send + 'static,
{
    std::sync::Arc::new(move |v: serde_json::Value, peer: std::sync::Arc<Peer>| {
        match serde_json::from_value::<P>(v) {
            Ok(p) => Box::pin(f(p, peer)) as rpc::Fut,
            Err(e) => Box::pin(async move { Err(RpcErr::bad_params(e.to_string())) }),
        }
    })
}
