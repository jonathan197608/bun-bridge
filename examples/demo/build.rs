fn main() {
    // Every .ts and .js under src (any depth) is scanned. Relative paths resolve against CARGO_MANIFEST_DIR.
    let art = bun_bridge_build::Build::new("src")
        .run_and_emit()
        .expect("bun-bridge build failed");
    eprintln!(
        "[demo] target={} entries={} methods={} hidden={}",
        art.target,
        art.entries.len(),
        art.methods.len(),
        art.hidden.len()
    );
    for m in &art.methods {
        eprintln!("  {} ({}) -> {}", m.name, m.params, m.ret);
    }
}
