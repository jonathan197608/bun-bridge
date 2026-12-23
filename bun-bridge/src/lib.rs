//! bun-bridge — duplex function-call bridge between a Rust host process and a Bun child process.
//!
//! The topology is fixed: **Rust is the parent (host, ~1.2 MB), Bun is the child (a native binary built by `bun compile --aot`)**.
//! The channel is fixed-length binary frames over stdin/stdout; strings and bytes travel through `/dev/shm` with zero copy.
//!
//! Getting started, in three lines:
//!
//! ```no_run
//! # async fn demo() -> Result<(), Box<dyn std::error::Error>> {
//! // Child path: the BUN_BRIDGE_CHILD env var, or `rpc-child` next to the main binary.
//! // In development the simplest option is `bun_bridge::child!()`, injected by build.rs.
//! let bridge = bun_bridge::Bridge::start().await?;
//! let n = bridge.call("add", serde_json::json!([1, 2])).await?.into_val();
//! assert_eq!(n, serde_json::json!(3));
//! # Ok(()) }
//! ```
//!
//! Bidirectional: the parent can be called too.
//!
//! ```no_run
//! # use std::sync::Arc;
//! # async fn demo() -> Result<(), Box<dyn std::error::Error>> {
//! // Parent methods must be declared before HI via start_with_setup (register after HI fails).
//! let bridge = bun_bridge::Bridge::start_with_setup(Default::default(), |peer| {
//!     peer.register("log", "s", "v", bun_bridge::handler(|msg: String, _| async move {
//!         eprintln!("child said: {msg}");
//!         Ok(bun_bridge::Out::Val(serde_json::Value::Null))
//!     })).expect("register log");
//! }).await?;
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

/// Path of the child artifact, injected at compile time by `bun-bridge-build`.
///
/// **Must be expanded inside the consuming crate** (`cargo:rustc-env` only applies to the crate that emits it):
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

/// Wrap an `(args tuple) -> async body` function into a `Handler`; malformed args become `bad params: …` at the boundary.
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
