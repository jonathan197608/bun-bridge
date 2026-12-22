fn main() {
    // Benchmarks reuse the demo's business functions; the scan only needs the directory
    bun_bridge_build::Build::new("../demo/src")
        .run_and_emit()
        .expect("build failed");
}
