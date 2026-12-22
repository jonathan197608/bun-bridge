// 并发验证：N 个 10 MB 字符串 echo 同时飞，看 Bun 单线程编解码是否成为串行瓶颈
use std::time::Instant;
use bun_bridge::{handler, Bridge, Out};
use serde_json::json;

#[tokio::main(flavor = "multi_thread", worker_threads = 4)]
async fn main() -> Result<(), Box<dyn std::error::Error>> {
    let b = Bridge::start_at_with_setup(bun_bridge::child!(), |peer| {
        peer.register("log", "s", "s", handler(|(m,): (String,), _| async move { Ok(Out::Val(json!(m))) }));
    })
    .await?;
    b.wait_ready().await?;
    let mb = 10usize;
    let n = 10usize;
    let s = "x".repeat(mb << 20);
    // 串行基线
    let p = json!([&s]);
    let t = Instant::now();
    for _ in 0..n {
        b.call("api.echoBig", p.clone()).await?;
    }
    let seq = t.elapsed();
    println!("串行 {n} × {mb} MB: {seq:?}  ({:.0} MB/s 双向)", (n * mb * 2) as f64 / seq.as_secs_f64());
    // 并发
    let t = Instant::now();
    let mut hs = Vec::new();
    for _ in 0..n {
        let peer = b.peer().clone();
        let p = p.clone();
        hs.push(tokio::spawn(async move { peer.call("api.echoBig", p).await }));
    }
    for h in hs {
        let _ = h.await?;
    }
    let par = t.elapsed();
    println!("并发 {n} × {mb} MB: {par:?}  ({:.0} MB/s 双向)  相对串行 {:.2}×",
        (n * mb * 2) as f64 / par.as_secs_f64(), seq.as_secs_f64() / par.as_secs_f64());
    Ok(())
}
