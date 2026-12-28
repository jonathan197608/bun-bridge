// Build-time behavior end to end: directory scan, method table, duplicate names and fail-closed cases.
// bun is never invoked (generate_only), so no Bun toolchain is required.

use std::path::PathBuf;

fn tempdir(tag: &str) -> PathBuf {
    let p = std::env::temp_dir().join(format!("bb-e2e-{tag}-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&p);
    std::fs::create_dir_all(p.join("src/nested")).unwrap();
    p
}

#[test]
fn dir_collects_ts_and_js_at_any_depth() {
    let root = tempdir("dir");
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
    // Plain JS takes its signature from JSDoc
    std::fs::write(
        root.join("src/nested/c.js"),
        "/** @param {string} s @returns {string} */\nexport function shout(s) { return s + \"!\"; }\n",
    )
    .unwrap();
    // Not collected: declarations only, dependencies, and an export with no types at all
    std::fs::write(root.join("src/a.d.ts"), "export declare function typed(a: string): string;\n")
        .unwrap();
    std::fs::create_dir_all(root.join("src/node_modules")).unwrap();
    std::fs::write(
        root.join("src/node_modules/dep.js"),
        "/** @returns {number} */\nexport function dep() { return 1; }\n",
    )
    .unwrap();

    let out = root.join("out");
    let art = bun_bridge_build::Build::new(root.join("src"))
        .out_dir(&out)
        .generate_only()
        .expect("build");

    assert_eq!(art.entries.len(), 3, "{:?}", art.entries);
    let mut names: Vec<&str> = art.methods.iter().map(|m| m.name.as_str()).collect();
    names.sort();
    assert_eq!(
        names,
        vec!["a.add", "a.upper", "nested.b.rev", "nested.c.shout"],
        "{names:?}"
    );
    // A JS signature came from JSDoc, so the wire type is `s`, not the JSON fallback `j`
    let shout = art.methods.iter().find(|m| m.orig == "shout").unwrap();
    assert_eq!((shout.params.as_str(), shout.ret.as_str()), ("s", "s"));
    assert!(art.skipped);

    let entry = std::fs::read_to_string(&art.entry_ts).unwrap();
    assert!(entry.contains("import * as m0 from"), "{entry}");
    assert!(entry.contains("import * as m2 from"), "{entry}");
    assert!(entry.contains("\"a.add\""), "{entry}");
    assert!(entry.contains("=> m0.add(p[0] as number"), "{entry}");
    assert!(entry.contains("async (p: any[]"), "{entry}");

    let _ = std::fs::remove_dir_all(&root);
}

#[test]
fn overloads_and_static_template_dependencies_build_cleanly() {
    let root = tempdir("overload-template");
    std::fs::create_dir_all(root.join("shared")).unwrap();
    std::fs::write(root.join("shared/h.ts"), "CONFIG = 1;\n").unwrap();
    std::fs::write(
        root.join("src/a.ts"),
        "const loaded = import(`../shared/h.ts`);\n\
         export function render(value: string): string;\n\
         export function render(value: number): number;\n\
         export function render(value: string): string { return value; }\n",
    )
    .unwrap();

    let art = bun_bridge_build::Build::new(root.join("src"))
        .out_dir(root.join("out"))
        .generate_only()
        .expect("overloads and static template imports must build");
    assert_eq!(art.methods.len(), 1, "{:?}", art.methods);
    assert_eq!(art.methods[0].name, "a.render");

    let entry = std::fs::read_to_string(&art.entry_ts).unwrap();
    assert!(entry.contains("name: \"CONFIG\""), "template dependency write missing: {entry}");
    assert_eq!(entry.matches("ep.register(\"a.render\"").count(), 1, "{entry}");
    let _ = std::fs::remove_dir_all(&root);
}

#[test]
fn same_name_in_two_files_does_not_collide() {
    // With path prefixes, same-name exports in different files no longer clash
    let root = tempdir("noclash");
    std::fs::write(root.join("src/a.ts"), "export function same(): void {}\n").unwrap();
    std::fs::write(root.join("src/nested/b.ts"), "export function same(): void {}\n").unwrap();

    let art = bun_bridge_build::Build::new(root.join("src"))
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

    let err = bun_bridge_build::Build::new(root.join("src"))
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

    let err = bun_bridge_build::Build::new(root.join("src"))
        .flat_names()
        .out_dir(root.join("out"))
        .generate_only()
        .expect_err("should reject when names are flat");
    assert!(err.to_string().contains("duplicate method"), "{err}");

    let _ = std::fs::remove_dir_all(&root);
}

#[test]
fn imported_exports_are_internal() {
    // `helper` is exported but api.ts imports it, so it stays out of the method table
    let root = tempdir("internal");
    std::fs::write(
        root.join("src/util.ts"),
        "export function helper(a: number): number { return a; }\n",
    )
    .unwrap();
    std::fs::write(
        root.join("src/a.ts"),
        "import { helper } from \"./util\";\nexport function add(a: number): number { return helper(a); }\n",
    )
    .unwrap();

    let art = bun_bridge_build::Build::new(root.join("src"))
        .out_dir(root.join("out"))
        .generate_only()
        .expect("build");
    let names: Vec<&str> = art.methods.iter().map(|m| m.name.as_str()).collect();
    assert_eq!(names, vec!["a.add"], "{names:?}");
    assert_eq!(art.hidden, vec!["util.helper".to_string()], "{:?}", art.hidden);
    let entry = std::fs::read_to_string(&art.entry_ts).unwrap();
    assert!(!entry.contains("helper"), "{entry}");

    // Opting out bridges everything again
    let all = bun_bridge_build::Build::new(root.join("src"))
        .expose_internal(true)
        .out_dir(root.join("out2"))
        .generate_only()
        .expect("build");
    let mut names: Vec<&str> = all.methods.iter().map(|m| m.name.as_str()).collect();
    names.sort();
    assert_eq!(names, vec!["a.add", "util.helper"], "{names:?}");
    assert!(all.hidden.is_empty());

    let _ = std::fs::remove_dir_all(&root);
}

#[test]
fn missing_dir_fails_closed() {
    let root = tempdir("nodir");
    let err = bun_bridge_build::Build::new(root.join("src/does_not_exist"))
        .out_dir(root.join("out"))
        .generate_only()
        .expect_err("should reject");
    assert!(err.to_string().contains("is not a directory"), "{err}");

    let _ = std::fs::remove_dir_all(&root);
}

#[test]
fn dir_without_sources_fails_closed() {
    let root = tempdir("emptydir");
    std::fs::write(root.join("src/readme.md"), "nothing to bridge\n").unwrap();

    let err = bun_bridge_build::Build::new(root.join("src"))
        .out_dir(root.join("out"))
        .generate_only()
        .expect_err("should reject");
    assert!(err.to_string().contains("no .ts or .js file"), "{err}");

    let _ = std::fs::remove_dir_all(&root);
}

#[test]
fn js_without_jsdoc_reports_the_file_and_line() {
    let root = tempdir("nojsdoc");
    std::fs::write(root.join("src/a.js"), "export function add(a, b) { return a + b; }\n").unwrap();

    let err = bun_bridge_build::Build::new(root.join("src"))
        .out_dir(root.join("out"))
        .generate_only()
        .expect_err("should reject");
    let msg = err.to_string();
    assert!(msg.contains("a.js"), "{msg}");
    assert!(msg.contains("JSDoc"), "{msg}");

    let _ = std::fs::remove_dir_all(&root);
}

#[test]
fn host_calls_are_collected_from_bare_identifiers() {
    let root = tempdir("hostcalls");
    std::fs::write(
        root.join("src/a.ts"),
        "declare const hostLog: (m: string) => Promise<string>;\n\
         export async function ping(s: string): Promise<string> {\n\
         \x20 const t = s.trim().toUpperCase();\n\
         \x20 hostLog(t);\n\
         \x20 notifyHost(t);\n\
         \x20 return t;\n\
         }\n",
    )
    .unwrap();
    let out = root.join("out");
    let art = bun_bridge_build::Build::new(root.join("src"))
        .out_dir(&out)
        .generate_only()
        .expect("build");

    // JS/Bun built-ins and locally declared names are not host calls
    assert_eq!(art.host_calls, vec!["hostLog".to_string(), "notifyHost".to_string()]);
    let entry = std::fs::read_to_string(&art.entry_ts).unwrap();
    assert!(entry.contains("const HOST_CALLS: string[] = [\"hostLog\", \"notifyHost\"];"), "{entry}");
    assert!(entry.contains("expects: HOST_CALLS"), "{entry}");
    assert!(entry.contains("(globalThis as any)[n] = "), "{entry}");
}

#[test]
fn host_call_paths_are_rewritten_on_a_mirror() {
    let root = tempdir("rewrite");
    std::fs::write(
        root.join("src/a.ts"),
        "declare const hostGet: (k: string) => string;\n\
         export function read(k: string): string {\n\
         \x20 return hostGet(k);\n\
         }\n",
    )
    .unwrap();
    let out = root.join("out");
    let art = bun_bridge_build::Build::new(root.join("src"))
        .out_dir(&out)
        .generate_only()
        .expect("build");

    // The entry imports the mirror, and the mirror is what carries async/await
    assert!(art.entry_ts.starts_with(&out), "{:?}", art.entry_ts);
    let mirror = std::fs::read_to_string(out.join("src/a.ts")).unwrap();
    assert!(mirror.contains("export async function read"), "{mirror}");
    assert!(mirror.contains("Promise<string>"), "{mirror}");
    assert!(mirror.contains("return await hostGet(k)"), "{mirror}");
    // The original source is untouched
    let original = std::fs::read_to_string(root.join("src/a.ts")).unwrap();
    assert!(!original.contains("async"), "{original}");
}

#[test]
fn non_rewritable_host_call_fails_the_build() {
    let root = tempdir("nowrite");
    std::fs::write(
        root.join("src/a.ts"),
        "declare const hostGet: () => string;\n\
         export function f(a: string = hostGet()): string { return a; }\n",
    )
    .unwrap();
    let err = bun_bridge_build::Build::new(root.join("src"))
        .out_dir(root.join("out"))
        .generate_only()
        .unwrap_err();
    assert!(format!("{err}").contains("cannot be awaited here"), "{err}");
}

#[test]
fn namespace_import_chain_is_rewritten_on_mirror() {
    let root = tempdir("nsmirror");
    std::fs::write(
        root.join("src/util.ts"),
        "export function leaf(k: string): string { return hostGet(k); }\n",
    )
    .unwrap();
    std::fs::write(
        root.join("src/a.ts"),
        "import * as u from \"./util\";\nexport function top(k: string): string { return u.leaf(k) + \"!\"; }\n",
    )
    .unwrap();
    let out = root.join("out");
    bun_bridge_build::Build::new(root.join("src"))
        .out_dir(&out)
        .generate_only()
        .expect("build");
    let util = std::fs::read_to_string(out.join("src/util.ts")).unwrap();
    let a = std::fs::read_to_string(out.join("src/a.ts")).unwrap();
    assert!(util.contains("export async function leaf"), "{util}");
    assert!(a.contains("export async function top"), "{a}");
    assert!(a.contains("return await u.leaf(k)"), "{a}");
    let _ = std::fs::remove_dir_all(&root);
}

#[test]
fn arrow_export_wrapper_is_async() {
    let root = tempdir("arrowasync");
    std::fs::write(
        root.join("src/a.ts"),
        "declare const hostGet: (k: string) => string;\n\
         export const readHost = (k: string): string => hostGet(k);\n",
    )
    .unwrap();
    let out = root.join("out");
    let art = bun_bridge_build::Build::new(root.join("src"))
        .out_dir(&out)
        .generate_only()
        .expect("build");
    assert!(art.methods[0].is_async, "{:?}", art.methods);
    let entry = std::fs::read_to_string(&art.entry_ts).unwrap();
    assert!(entry.contains("async (p: any[]"), "{entry}");
    assert!(entry.contains("const r = await m0.readHost"), "{entry}");
    let _ = std::fs::remove_dir_all(&root);
}

#[test]
fn namespace_destructuring_chain_is_rewritten_on_mirror() {
    let root = tempdir("nsdestr");
    std::fs::write(
        root.join("src/util.ts"),
        "export function leaf(k: string): string { return hostGet(k); }\n",
    )
    .unwrap();
    std::fs::write(
        root.join("src/a.ts"),
        "import * as u from \"./util\";\n\
         const { leaf } = u;\n\
         export function top(k: string): string { return leaf(k) + \"!\"; }\n",
    )
    .unwrap();
    let out = root.join("out");
    let art = bun_bridge_build::Build::new(root.join("src"))
        .out_dir(&out)
        .generate_only()
        .expect("build");
    let methods: Vec<&str> = art.methods.iter().map(|m| m.name.as_str()).collect();
    assert_eq!(methods, vec!["a.top"], "{methods:?}");
    assert!(art.methods[0].is_async, "{:?}", art.methods);
    assert_eq!(art.hidden, vec!["util.leaf".to_string()], "{:?}", art.hidden);
    let a = std::fs::read_to_string(out.join("src/a.ts")).unwrap();
    assert!(a.contains("export async function top"), "{a}");
    assert!(a.contains("return await leaf(k)"), "{a}");
    let entry = std::fs::read_to_string(&art.entry_ts).unwrap();
    assert!(entry.contains("const r = await m0.top"), "{entry}");
    let _ = std::fs::remove_dir_all(&root);
}

#[cfg(unix)]
#[test]
fn mirror_tree_does_not_follow_symlink_loops() {
    let root = tempdir("symloop");
    std::fs::create_dir_all(root.join("src/sub")).unwrap();
    std::fs::write(root.join("src/a.ts"), "export function f(): string { return hostGet('k'); }\n").unwrap();
    std::os::unix::fs::symlink(root.join("src"), root.join("src/sub/back")).unwrap();
    let out = root.join("out");
    bun_bridge_build::Build::new(root.join("src"))
        .out_dir(&out)
        .generate_only()
        .expect("mirror must skip symlinks instead of recursing forever");
    let entry = std::fs::read_to_string(out.join("entry.ts")).unwrap();
    assert!(entry.contains("already defined; host shim skipped"), "{entry}");
    let _ = std::fs::remove_dir_all(&root);
}

#[test]
fn entry_ts_lists_free_global_writes() {
    let root = tempdir("globals");
    std::fs::write(
        root.join("src/a.ts"),
        "declare const DEMO_CONFIG: { mode: string };\n\
         export function go(x: number): string {\n\
           const DEMO_CONFIG = { mode: String(x) };\n\
           DEMO_CONFIG.mode = \"local\";\n\
           OTHER_GLOBAL = 1;\n\
           return DEMO_CONFIG.mode + String(OTHER_GLOBAL);\n\
         }\n",
    )
    .unwrap();
    let out = root.join("out");
    let art = bun_bridge_build::Build::new(root.join("src"))
        .out_dir(&out)
        .generate_only()
        .expect("build");
    let entry = std::fs::read_to_string(&art.entry_ts).unwrap();
    assert!(entry.contains("globalWrites: GLOBAL_WRITES"), "{entry}");
    assert!(entry.contains("name: \"OTHER_GLOBAL\", file: \"a.ts\", line: 5, column: 1"), "{entry}");
    assert!(!entry.contains("name: \"DEMO_CONFIG\""), "{entry}");
    let _ = std::fs::remove_dir_all(&root);
}

#[test]
fn dynamic_import_and_require_out_of_tree_are_scanned() {
    let root = tempdir("dynimport");
    std::fs::create_dir_all(root.join("shared")).unwrap();
    std::fs::write(root.join("shared/dyn.mts"), "DYN_GLOBAL = 1;\nexport const D = 1;\n").unwrap();
    std::fs::write(root.join("shared/req.mjs"), "REQ_GLOBAL = 2;\nexport const R = 2;\n").unwrap();
    std::fs::write(
        root.join("src/a.ts"),
        "export async function go(): Promise<number> {\n\
           const d = await import(\"../shared/dyn.mjs\");\n\
           const r = require(\"../shared/req.mjs\");\n\
           return d.D + r.R;\n\
         }\n",
    )
    .unwrap();
    let out = root.join("out");
    let art = bun_bridge_build::Build::new(root.join("src"))
        .out_dir(&out)
        .generate_only()
        .expect("build");
    let entry = std::fs::read_to_string(&art.entry_ts).unwrap();
    assert!(entry.contains("name: \"DYN_GLOBAL\""), "dynamic import write missed: {entry}");
    assert!(entry.contains("name: \"REQ_GLOBAL\""), "require write missed: {entry}");
    let writes = entry.lines().find(|l| l.contains("const GLOBAL_WRITES")).unwrap();
    assert!(!writes.contains(root.to_str().unwrap()), "build path leaked: {writes}");
    let _ = std::fs::remove_dir_all(&root);
}

#[test]
fn shadowed_require_does_not_pull_user_strings_into_dependency_scan() {
    let root = tempdir("shadowreq");
    std::fs::create_dir_all(root.join("shared")).unwrap();
    // Not actually a module dependency: `require` in a.ts is a local helper.
    std::fs::write(root.join("shared/user.ts"), "CONFIG = 1;\n").unwrap();
    let src = "function require(p: string): string { return p; }\n\
               export function go(): string { return require(\"../shared/user.ts\"); }\n";
    std::fs::write(root.join("src/a.ts"), src).unwrap();
    let out = root.join("out");
    let art = bun_bridge_build::Build::new(root.join("src"))
        .out_dir(&out)
        .generate_only()
        .expect("build");
    let entry = std::fs::read_to_string(&art.entry_ts).unwrap();
    assert!(!entry.contains("name: \"CONFIG\""), "shadowed require must not scan unrelated file: {entry}");
    assert!(art.entries.len() == 1, "only the entry source belongs to the scan set");
    let _ = std::fs::remove_dir_all(&root);
}
