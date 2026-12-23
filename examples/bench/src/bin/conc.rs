// Concurrency check: N x 10 MB string echoes in flight, to see whether Bun's single-threaded codec serializes
use std::time::Instant;
use bun_bridge::{handler, Bridge, Out};
use serde_json::json;

#[tokio::main(flavor = "multi_thread", worker_threads = 4)]
async fn main() -> Result<(), Box<dyn std::error::Error>> {
    let b = Bridge::start_at_with_setup(bun_bridge::child!(), |peer| {
        peer.register("log", "s", "s", handler(|(m,): (String,), _| async move { Ok(Out::Val(json!(m))) })).expect("register log");
    })
    .await?;
    b.wait_ready().await?;
    let mb = 10usize;
    let n = 10usize;
    let s = "x".repeat(mb << 20);
    // Serial baseline
    let p = json!([&s]);
    let t = Instant::now();
    for _ in 0..n {
        b.call("api.echoBig", p.clone()).await?;
    }
    let seq = t.elapsed();
    println!("serial {n} x {mb} MB: {seq:?}  ({:.0} MB/s both ways)", (n * mb * 2) as f64 / seq.as_secs_f64());
    // Concurrent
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
    println!("concurrent {n} x {mb} MB: {par:?}  ({:.0} MB/s both ways)  vs serial {:.2}x",
        (n * mb * 2) as f64 / par.as_secs_f64(), seq.as_secs_f64() / par.as_secs_f64());
    Ok(())
}
