fn main() {
    // glob: every .ts at any depth under src is scanned. Relative paths resolve against CARGO_MANIFEST_DIR.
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
