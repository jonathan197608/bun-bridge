// 演示：Rust 主进程 ⇄ Bun 子进程的双向函数调用。
//
// 子端方法由 build.rs 从 src/api.ts 自动扫描并编译进 `rpc-child`，
// 这里只写业务：调子端的方法，并声明一个「子端可以调我」的方法。

use std::time::Duration;

use bun_bridge::{handler, Bridge, Out};
use serde_json::{json, Value};

#[tokio::main]
async fn main() -> Result<(), Box<dyn std::error::Error>> {
    // 1. 启动：shm 默认 128 MiB × 12 槽，足够 100 MB 字符串 × 若干并发
    let bridge = Bridge::start_at_with_setup(bun_bridge::child!(), |peer| {
        // 名字不能与子端重名（协议铁律），子端用的是 add/upper/…，这里用 log
        peer.register(
            "log",
            "s",
            "s",
            handler(|(msg,): (String,), _peer| async move {
                println!("[parent] child said: {msg}");
                Ok(Out::Val(json!(format!("ack({})", msg.len()))))
            }),
        );
    })
    .await?;

    bridge.wait_ready().await?;
    println!("方法表（并集，下标即 mi）: {:?}", bridge.method_table());

    // 2. 调子端：标量参数
    let n = bridge.call("api.add", json!([1, 2])).await?;
    println!("add(1,2) = {n}");

    // 3. 字符串（无论大小都走共享内存）
    let s = bridge.call("api.upper", json!(["hello bun"])).await?;
    println!("upper = {s}");

    // 中文目录名 + 中文文件名 + 中文函数名（方法论名 = 数据处理.订单导出.求和）
    let c = bridge
        .call("数据处理.订单导出.求和", json!([20, 22]))
        .await?;
    println!("中文文件.求和(20,22) = {c}");
    let g = bridge
        .call("数据处理.订单导出.打招呼", json!(["世界"]))
        .await?;
    println!("中文文件.打招呼 = {g}");
    // 中文名 + async + 字符串（走共享内存）
    let big = "中文长串".repeat(2000);
    let e = bridge
        .call("数据处理.订单导出.延迟回显", json!([big, 1]))
        .await?;
    let e_len = e.as_str().map(|x| x.chars().count()).unwrap_or(0);
    println!("中文文件.延迟回显 = {e_len} 个字符");

    // 第二个文件（extra.ts）里的方法：glob 收进来的
    let rv = bridge.call("extra.reverse", json!(["bun-桥"])).await?;
    println!("reverse = {}", rv.as_str().unwrap_or_default());

    // 4. 1 MiB 字符串往返
    let big = "x".repeat(1 << 20);
    let t = std::time::Instant::now();
    let echoed = bridge.call("api.echoBig", json!([&big])).await?;
    println!(
        "echoBig 1 MiB: {} bytes, {:?}",
        echoed.as_str().map(|s| s.len()).unwrap_or(0),
        t.elapsed()
    );

    // 5. 全类型参数 s y n b z
    let mixed = bridge
        .call_blob(
            "api.mix",
            json!(["héllo", bun_bridge::blob_ref(0), 42, true, Value::Null]),
            vec![vec![7u8; 16]],
        )
        .await?;
    println!("mix = {mixed}");

    // 6. 字节回程
    let back = bridge.call_blob("api.bytes", json!([bun_bridge::blob_ref(0)]), vec![vec![1, 2, 3, 4]]).await?;
    println!("bytes back = {:?}", back.into_bytes());

    // 7. 双向：子端内部回调父端的 log
    let ack = bridge.call("api.callParent", json!(["rust"])).await?;
    println!("callParent = {ack}");

    // 8. 错误传播（错误只有 message，超过 512 B 会被截断）
    match bridge.call("api.fail", json!([])).await {
        Ok(v) => println!("unexpected ok: {v}"),
        Err(e) => println!("fail → {e}"),
    }

    // 9. 超时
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
