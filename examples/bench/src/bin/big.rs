// The 100 MB scenario (requires /dev/shm >= 2 x slot)
use std::time::Instant;
use bun_bridge::{handler, Bridge, Out};
use serde_json::json;

#[tokio::main]
async fn main() -> Result<(), Box<dyn std::error::Error>> {
    let b = Bridge::start_at_with_setup(bun_bridge::child!(), |peer| {
        peer.register("log", "s", "s", handler(|(m,): (String,), _| async move { Ok(Out::Val(json!(m))) })).expect("register log");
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
        println!("string {} MB #{i}: {:?}  got {got} B  ~{:.0} MB/s (both directions)", mb, el, (mb as f64 * 2.0) / el.as_secs_f64());
    }
    let raw = vec![7u8; mb << 20];
    for i in 0..3 {
        let t = Instant::now();
        let r = b.call_blob("api.bytes", json!([bun_bridge::blob_ref(0)]), vec![raw.clone()]).await?;
        let el = t.elapsed();
        println!("bytes  {} MB #{i}: {:?}  got {} B  ~{:.0} MB/s (both directions)", mb, el, r.into_bytes().len(), (mb as f64 * 2.0) / el.as_secs_f64());
    }
    Ok(())
}
