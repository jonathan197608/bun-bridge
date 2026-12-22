// 100 MB 场景实测（需要 /dev/shm ≥ 2 × slot）
use std::time::Instant;
use bun_bridge::{handler, Bridge, Out};
use serde_json::json;

#[tokio::main]
async fn main() -> Result<(), Box<dyn std::error::Error>> {
    let b = Bridge::start_at_with_setup(bun_bridge::child!(), |peer| {
        peer.register("log", "s", "s", handler(|(m,): (String,), _| async move { Ok(Out::Val(json!(m))) }));
    })
    .await?;
    b.wait_ready().await?;
    let mb = 100usize;
    let s = "x".repeat(mb << 20);
    let p = json!([&s]);
    for i in 0..3 {
        let t = Instant::now();
        let r = b.call("api.echoBig", p.clone()).await?;
        let el = t.elapsed();
        let got = r.as_str().map(|x| x.len()).unwrap_or(0);
        println!("字符串 {} MB #{i}: {:?}  返回 {got} B  ≈{:.0} MB/s（双向合计）", mb, el, (mb as f64 * 2.0) / el.as_secs_f64());
    }
    let raw = vec![7u8; mb << 20];
    for i in 0..3 {
        let t = Instant::now();
        let r = b.call_blob("api.bytes", json!([bun_bridge::blob_ref(0)]), vec![raw.clone()]).await?;
        let el = t.elapsed();
        println!("字节   {} MB #{i}: {:?}  返回 {} B  ≈{:.0} MB/s（双向合计）", mb, el, r.into_bytes().len(), (mb as f64 * 2.0) / el.as_secs_f64());
    }
    Ok(())
}
