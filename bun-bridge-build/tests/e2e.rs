// 构建期行为端到端：glob 展开、方法表、重名与无匹配的 fail-close。
// 不调用 bun（generate_only），所以不需要 Bun 环境。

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
    // 方法名带相对路径前缀（基准 = glob 的静态前缀 src）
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
    // 同步函数生成同步 wrapper，async 才 await
    // 线上名带前缀，调用的仍是源码原名
    assert!(entry.contains("\"a.add\""), "{entry}");
    assert!(entry.contains("=> m0.add(p[0] as number"), "{entry}");
    assert!(entry.contains("async (p: any[]"), "{entry}");

    let _ = std::fs::remove_dir_all(&root);
}

#[test]
fn same_name_in_two_files_does_not_collide() {
    // 带路径前缀后，跨文件同名天然不撞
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
    assert!(err.to_string().contains("没有匹配到"), "{err}");

    let _ = std::fs::remove_dir_all(&root);
}
