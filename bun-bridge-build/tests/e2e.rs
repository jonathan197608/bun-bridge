// Build-time behavior end to end: glob expansion, method table, duplicate names and no-match fail-close.
// bun is never invoked (generate_only), so no Bun toolchain is required.

use std::path::PathBuf;

fn tempdir(tag: &str) -> PathBuf {
    let p = std::env::temp_dir().join(format!("bb-e2e-{tag}-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&p);
    std::fs::create_dir_all(p.join("src/nested")).unwrap();
    p
}

#[test]
fn glob_collects_every_file_and_method() {
    let root = tempdir("glob");
    std::fs::write(
        root.join("src/a.ts"),
        "export function add(a: number, b: number): number { return a + b; }\n\
         export async function upper(s: string): Promise<string> { return s; }\n",
    )
    .unwrap();
    std::fs::write(
        root.join("src/nested/b.ts"),
        "export const rev = (s: string): string => s;\n",
    )
    .unwrap();
    std::fs::write(root.join("src/skip.js"), "export function nope() {}\n").unwrap();

    let out = root.join("out");
    let art = bun_bridge_build::Build::new([root.join("src/**/*.ts").to_string_lossy().to_string()])
        .out_dir(&out)
        .generate_only()
        .expect("build");

    assert_eq!(art.entries.len(), 2, "{:?}", art.entries);
    // Names carry the relative path prefix (base = the glob's static prefix, src)
    let mut names: Vec<&str> = art.methods.iter().map(|m| m.name.as_str()).collect();
    names.sort();
    assert_eq!(names, vec!["a.add", "a.upper", "nested.b.rev"], "{names:?}");
    let mut origs: Vec<&str> = art.methods.iter().map(|m| m.orig.as_str()).collect();
    origs.sort();
    assert_eq!(origs, vec!["add", "rev", "upper"], "{origs:?}");
    assert!(art.skipped);

    let entry = std::fs::read_to_string(&art.entry_ts).unwrap();
    assert!(entry.contains("import * as m0 from"), "{entry}");
    assert!(entry.contains("import * as m1 from"), "{entry}");
    // Sync functions get a sync wrapper; only async ones await
    // The wire name is prefixed while the call still targets the original export
    assert!(entry.contains("\"a.add\""), "{entry}");
    assert!(entry.contains("=> m0.add(p[0] as number"), "{entry}");
    assert!(entry.contains("async (p: any[]"), "{entry}");

    let _ = std::fs::remove_dir_all(&root);
}

#[test]
fn same_name_in_two_files_does_not_collide() {
    // With path prefixes, same-name exports in different files no longer clash
    let root = tempdir("noclash");
    std::fs::write(root.join("src/a.ts"), "export function same(): void {}\n").unwrap();
    std::fs::write(root.join("src/nested/b.ts"), "export function same(): void {}\n").unwrap();

    let art = bun_bridge_build::Build::new([root.join("src/**/*.ts").to_string_lossy().to_string()])
        .out_dir(root.join("out"))
        .generate_only()
        .expect("build");
    let mut names: Vec<&str> = art.methods.iter().map(|m| m.name.as_str()).collect();
    names.sort();
    assert_eq!(names, vec!["a.same", "nested.b.same"], "{names:?}");

    let _ = std::fs::remove_dir_all(&root);
}

#[test]
fn duplicate_in_same_file_is_rejected() {
    let root = tempdir("dup");
    std::fs::write(
        root.join("src/a.ts"),
        "export function same(): void {}\nexport function same(): void {}\n",
    )
    .unwrap();

    let err = bun_bridge_build::Build::new([root.join("src/**/*.ts").to_string_lossy().to_string()])
        .out_dir(root.join("out"))
        .generate_only()
        .expect_err("should reject");
    let msg = err.to_string();
    assert!(msg.contains("duplicate method"), "{msg}");
    assert!(msg.contains("a.same"), "{msg}");

    let _ = std::fs::remove_dir_all(&root);
}

#[test]
fn flat_names_keeps_original_names_and_can_collide() {
    let root = tempdir("flat");
    std::fs::write(root.join("src/a.ts"), "export function same(): void {}\n").unwrap();
    std::fs::write(root.join("src/nested/b.ts"), "export function same(): void {}\n").unwrap();

    let err = bun_bridge_build::Build::new([root.join("src/**/*.ts").to_string_lossy().to_string()])
        .flat_names()
        .out_dir(root.join("out"))
        .generate_only()
        .expect_err("should reject when names are flat");
    assert!(err.to_string().contains("duplicate method"), "{err}");

    let _ = std::fs::remove_dir_all(&root);
}

#[test]
fn glob_without_match_fails_closed() {
    let root = tempdir("nomatch");
    std::fs::write(root.join("src/a.ts"), "export function f(): void {}\n").unwrap();

    let err = bun_bridge_build::Build::new([
        root.join("src/**/*.tsx").to_string_lossy().to_string(),
    ])
    .out_dir(root.join("out"))
    .generate_only()
    .expect_err("should reject");
    assert!(err.to_string().contains("matched no files"), "{err}");

    let _ = std::fs::remove_dir_all(&root);
}
