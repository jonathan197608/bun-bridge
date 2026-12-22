fn main() {
    bun_bridge_build::Build::new(["../demo/src/api.ts"])
        .run_and_emit()
        .expect("build failed");
}
