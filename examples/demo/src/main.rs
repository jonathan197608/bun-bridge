// Demo: bidirectional function calls between a Rust host and a Bun child.
//
// Child methods are scanned from src/api.ts by build.rs and compiled into `rpc-child`;
// this file only writes business code: it calls child methods and declares one the child can call back.

use std::time::Duration;

use bun_bridge::{handler, Bridge, BridgeConfig, Out};
use serde_json::{json, Value};

#[tokio::main]
async fn main() -> Result<(), Box<dyn std::error::Error>> {
    // 1. Startup: shm defaults to 128 MiB x 12 slots, enough for 100 MB strings at some concurrency
    let bridge = Bridge::start_with_setup(
        BridgeConfig::default()
            .child(bun_bridge::child!())
            .readonly_global("DEMO_CONFIG", json!({ "mode": "prod", "retries": 3 })),
        |peer| {
            // Names must not clash with the child (hard rule); the child owns add/upper/..., so this one is log
            // Implements a bare call made by the child (api.ts calls `hostLog` without declaring it);
            // the build classifies it as host-implemented and the child checks it at negotiation
            peer.register(
                "hostLog",
                "s",
                "s",
                handler(|(msg,): (String,), _peer| async move {
                    Ok(Out::Val(json!(format!("host saw {} bytes", msg.len()))))
                }),
            )
            .expect("register hostLog");
            peer.register(
                "log",
                "s",
                "s",
                handler(|(msg,): (String,), _peer| async move {
                    println!("[parent] child said: {msg}");
                    Ok(Out::Val(json!(format!("ack({})", msg.len()))))
                }),
            )
            .expect("register log");
        },
    )
    .await?;

    bridge.wait_ready().await?;
    println!("method table (union, index = mi): {:?}", bridge.method_table());
    let cfg = bridge.call("api.readConfig", json!([])).await?;
    println!("readonly global = {cfg}");

    // 2. Call the child with scalar args
    let n = bridge.call("api.add", json!([1, 2])).await?;
    println!("add(1,2) = {n}");

    // 3. Strings (shared memory regardless of size)
    let s = bridge.call("api.upper", json!(["hello bun"])).await?;
    println!("upper = {s}");

    // CJK directory, file and function names (wire name = 示例目录.演示模块.求和)
    let c = bridge
        .call("示例目录.演示模块.求和", json!([20, 22]))
        .await?;
    println!("cjk.求和(20,22) = {c}");
    let g = bridge
        .call("示例目录.演示模块.打招呼", json!(["世界"]))
        .await?;
    println!("cjk.打招呼 = {g}");
    // CJK name + async + string (through shared memory)
    let big = "中文长串".repeat(2000);
    let e = bridge
        .call("示例目录.演示模块.延迟回显", json!([big, 1]))
        .await?;
    let e_len = e.as_str().map(|x| x.chars().count()).unwrap_or(0);
    println!("cjk.延迟回显 = {e_len} chars");

    // A method from the second file (extra.ts), pulled in by the directory scan
    let rv = bridge.call("extra.reverse", json!(["bun-bridge"])).await?;
    println!("reverse = {}", rv.as_str().unwrap_or_default());

    // A bare call in the child routed back to a Rust method, with no explicit bridge code
    let hs = bridge.call("api.askHost", json!(["hi host"])).await?;
    println!("askHost = {}", hs.as_str().unwrap_or_default());

    // Same host method, called with plain synchronous source code (no async/await in api.ts)
    let hs2 = bridge.call("api.askHostSync", json!(["sync style"])).await?;
    println!("askHostSync = {}", hs2.as_str().unwrap_or_default());

    // Plain JavaScript (plain/text.js): the signature comes from the JSDoc above each export
    let plain = bridge.call("plain.text.shout", json!(["plain js"])).await?;
    println!("js.shout = {}", plain.as_str().unwrap_or_default());
    let plain2 = bridge.call("plain.text.sum", json!([19, 23])).await?;
    println!("js.sum(19,23) = {plain2}");

    // 4. 1 MiB string round trip
    let big = "x".repeat(1 << 20);
    let t = std::time::Instant::now();
    let echoed = bridge.call("api.echoBig", json!([&big])).await?;
    println!(
        "echoBig 1 MiB: {} bytes, {:?}",
        echoed.as_str().map(|s| s.len()).unwrap_or(0),
        t.elapsed()
    );

    // 5. Every scalar kind: s y n b z
    let mixed = bridge
        .call_blob(
            "api.mix",
            json!(["héllo", bun_bridge::blob_ref(0), 42, true, Value::Null]),
            vec![vec![7u8; 16]],
        )
        .await?;
    println!("mix = {mixed}");

    // 6. Bytes on the way back
    let back = bridge.call_blob("api.bytes", json!([bun_bridge::blob_ref(0)]), vec![vec![1, 2, 3, 4]]).await?;
    println!("bytes back = {:?}", back.into_bytes());

    // 7. Bidirectional: the child calls the parent's log
    let ack = bridge.call("api.callParent", json!(["rust"])).await?;
    println!("callParent = {ack}");

    // 8. Error propagation (message only; anything past 512 B is truncated)
    match bridge.call("api.fail", json!([])).await {
        Ok(v) => println!("unexpected ok: {v}"),
        Err(e) => println!("fail → {e}"),
    }

    // 9. Timeout
    match bridge
        .call_with_timeout("api.slow", json!([500]), Duration::from_millis(50))
        .await
    {
        Ok(v) => println!("unexpected ok: {v}"),
        Err(e) => println!("slow(50ms timeout) → {e}"),
    }

    println!("child pid = {}, alive = {}", bridge.child_pid(), true);
    Ok(())
}
