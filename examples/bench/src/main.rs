use std::time::Instant;
use bun_bridge::{handler, Bridge, Out};
use serde_json::json;

#[tokio::main]
async fn main() -> Result<(), Box<dyn std::error::Error>> {
    let b = Bridge::start_at_with_setup(bun_bridge::child!(), |peer| {
        peer.register("log", "s", "s", handler(|(m,): (String,), _| async move {
            Ok(Out::Val(json!(m)))
        })).expect("register log");
    }).await?;
    b.wait_ready().await?;
    // Single hop
    let t = Instant::now();
    for i in 0..500 { b.call("api.add", json!([i, 1])).await?; }
    println!("single hop: {:?}", t.elapsed() / 500);
    // 1 MiB echo (reuses one params value to exclude json! construction cost)
    let big = "x".repeat(1 << 20);
    let p = json!([&big]);
    let t = Instant::now();
    for _ in 0..20 { b.call("api.echoBig", p.clone()).await?; }
    println!("1 MiB echo (clone): {:?}", t.elapsed() / 20);
    for kb in [1usize, 64, 1024, 8192] {
        let s = "x".repeat(kb << 10);
        let p = json!([&s]);
        let n = if kb >= 1024 { 10 } else { 50 };
        let t = Instant::now();
        for _ in 0..n { b.call("api.echoBig", p.clone()).await?; }
        let el = t.elapsed() / n as u32;
        let mbps = (kb as f64 * 2.0 / 1024.0) / (el.as_secs_f64());
        println!("echo {:>5} KiB: {:?}  ~{:.0} MB/s (both directions)", kb, el, mbps);
    }
    // Byte path (no UTF-8 transcoding): same sizes for comparison
    for kb in [1024usize, 8192] {
        let n = 10;
        let raw = vec![7u8; kb << 10];
        let t = Instant::now();
        for _ in 0..n {
            b.call_blob("api.bytes", json!([bun_bridge::blob_ref(0)]), vec![raw.clone()]).await?;
        }
        let el = t.elapsed() / n as u32;
        let mbps = (kb as f64 * 2.0 / 1024.0) / el.as_secs_f64();
        println!("bytes {:>5} KiB: {:?}  ~{:.0} MB/s (both directions)", kb, el, mbps);
    }
    Ok(())
}
