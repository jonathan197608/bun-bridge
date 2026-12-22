fn main() {
    // glob：src 下任意层级的 .ts 都会被扫。相对路径以 CARGO_MANIFEST_DIR 为基准。
    let art = bun_bridge_build::Build::new(["src/**/*.ts"])
        .run_and_emit()
        .expect("bun-bridge build failed");
    eprintln!(
        "[demo] target={} entries={} methods={}",
        art.target,
        art.entries.len(),
        art.methods.len()
    );
    for m in &art.methods {
        eprintln!("  {} ({}) -> {}", m.name, m.params, m.ret);
    }
}
