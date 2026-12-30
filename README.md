# bun-bridge

[中文说明](README.zh-CN.md)

Duplex function-call bridge between a **Rust host process** and a **Bun child process** running a native binary built with `bun compile --aot`.

- Channel: fixed-length binary frames over stdin/stdout (`len:u32` + 16-byte header + fixed value area). No JSON envelope on the wire.
- Bulk data: strings and bytes always travel through `/dev/shm`; arguments are zero-copy (`encodeInto` writes straight into the mapping on the Bun side).
- Method table: each side declares what it implements, one `HI` frame is exchanged at startup, both take the union and number it lexicographically, and the wire only carries a `u16` index.
- Hard rule: **a method name belongs to exactly one side**. A name implemented on both sides fails startup with `duplicate method`.

```rust
// build.rs -- scan every exported TS/JS function under src/, emit the child entry, compile it
bun_bridge_build::Build::new("src").run_and_emit()?;

// main.rs -- start; the child path was injected by build.rs (bun_bridge::child!())
let bridge = bun_bridge::Bridge::start_at_with_setup(bun_bridge::child!(), |peer| {
    peer.register("log", "s", "s", bun_bridge::handler(|(m,): (String,), _| async move {
        Ok(bun_bridge::Out::Val(serde_json::json!(m)))
    })).expect("register log");
}).await?;
let n = bridge.call("api.add", serde_json::json!([1, 2])).await?.into_val();
```

```ts
// src/api.ts -- only exported functions are bridged (sync or async)
export function add(a: number, b: number): number { return a + b; }
export async function upper(s: string): Promise<string> { return s.toUpperCase(); }
```

```js
// src/plain/text.js -- plain JS works too; the signature comes from JSDoc
/** @param {string} s  @returns {string} */
export function shout(s) { return s.toUpperCase() + "!"; }
```

## The two crates

| crate | when | what |
|---|---|---|
| `bun-bridge` | runtime dependency | `Bridge`: spawn the child, create the arena, bidirectional `call` / `register` |
| `bun-bridge-build` | `[build-dependencies]` | scan TS, emit the entry, run `bun compile` (AOT when possible) |

## Return values: `Out`

`call` returns `Out`, either `Val(serde_json::Value)` or `Bytes(Vec<u8>)`:

| method | purpose |
|---|---|
| `.into_val()` | use it as JSON (`Bytes` expands into an array of numbers; only for small payloads) |
| `.into_bytes()` | use it as raw bytes (the path for large payloads) |
| `.as_str()` | take a string directly |
| `.is_bytes()` | tell whether raw bytes came back |

When the child returns a `Uint8Array` / `Buffer` the reply uses `RT_B`, **never JSON**, so 100 MB payloads do not inflate.

## Entry: one directory

```rust
Build::new("src")            // relative to CARGO_MANIFEST_DIR
Build::new("src/bridge")     // any subdirectory works the same way
```

- The directory is walked **recursively**; every `.ts` and `.js` inside is scanned.
- `.d.ts` (declarations only, no runtime body), `node_modules`, and dot-directories are skipped.
- Relative paths resolve against `CARGO_MANIFEST_DIR`; `build.rs` never worries about cwd.
- Files are **sorted**, so the generated entry and the method order are deterministic.
- A missing directory fails with `is not a directory`; a directory with no `.ts`/`.js` fails with `no .ts or .js file found`. Neither silently emits an empty child.
- `cargo:rerun-if-changed` watches the directory (new or deleted files retrigger) and every scanned file (edits retrigger).

## Method naming
| entry dir | file | function | wire name |
|---|---|---|---|
| `src` | `src/api.ts` | `add` | `api.add` |
| `src` | `src/user/db/api.ts` | `get` | `user.db.api.get` |
| `src` | `src/plain/text.js` | `shout` | `plain.text.shout` |
| `../shared/src` | `../shared/src/api.ts` | `add` | `api.add` |

- Names are relative to the **entry directory**, the extension is dropped, separators become `.`, and `-` becomes `_`.
- Different directories can therefore reuse `get`; only **two same-name exports in one file** report `duplicate method` (with both file names and line numbers).
- `Build::new("src").flat_names()` returns to bare function names; cross-file clashes then fail at once.

**CJK / UTF-8 names work.** `src/示例目录/演示模块.ts` exporting `求和` becomes `示例目录.演示模块.求和`. Names are UTF-8 byte strings and never turned into identifiers; the limit is 4096 bytes (the `HI` length field is `u16`, and CJK costs 3 bytes per char), and anything longer fails the build.

## Internal exports stay out of the bridge

Import and re-export statements are read from the **oxc AST**, so comments, strings and `import type` need no special handling. An export that **another file in the scan set imports** is an implementation detail, so it is not registered as a method:

```ts
// src/util.ts -- imported by api.ts, so it is internal
export function helper(a: number): number { return a + 1 }

// src/api.ts -- bridged
import { helper } from "./util";
export function add(a: number, b: number): number { return helper(a + b) }
```

| what the source does | resolved target | effect |
|---|---|---|
| `import { helper } from "./util"` | `util.ts` / `util.js` / `util/index.*` | `util.helper` hidden |
| `import { helper } from "./util.js"` (NodeNext, file is `util.ts`) | `util.ts` | hidden |
| `import * as u from "./util"` then `u.helper()` | member access | only `helper` hidden |
| `export * from "./util"` | re-export | every export of `util` hidden |
| `import type { T } from "./util"` | types only, erased | nothing hidden |
| `import { read } from "node:fs"` / path aliases | outside the scan set | nothing hidden |

- `Build::expose_internal(true)` bridges everything again.
- Nothing is logged: staying hidden is the documented behaviour. `Artifact::hidden` lists what was dropped, for build scripts that want to assert on it.
- Renaming is the only other way out: if a helper must be callable from Rust, name it so no sibling imports it, or move it out of the entry directory.

## Host calls: bare calls the child makes into Rust

Detection runs on the **oxc AST with real semantic scopes** (no text scanning), so shadowing, hoisting and block scopes are exact. A call in the scanned sources is classified as **host-implemented** when all of these hold:

- the callee is a bare identifier followed by `(` (not `x.f(...)` / `x?.f(...)`);
- it is not a JS/Bun built-in (`JSON`, `Object`, `String`, `Math`, `console`, `Bun`, `process`, `Buffer`, `Array`, `Promise`, ...);
- it is not declared in that file -- except `declare const f` / `declare function f`, which are types only and therefore stay host calls.

```ts
// src/api.ts
declare const hostLog: (m: string) => Promise<string>;   // types only, value comes from Rust
export async function ping(s: string): Promise<string> {
  const t = s.trim().toUpperCase();                       // built-in: not a host call
  return await hostLog(t);                                // host call
}
```

The build writes those names into the generated entry, installs a `globalThis` shim that routes each one over the bridge (`ep.call(name, args)`), and passes the list to the endpoint as `expects`:

```ts
const HOST_CALLS: string[] = ["hostLog"];
const ep = new RpcEndpoint(..., { ..., expects: HOST_CALLS });
for (const n of HOST_CALLS) {
  (globalThis as any)[n] = (...a: any[]) => ep.call(n, a);
}
```

At startup negotiation the child checks every expected name against the methods the host declared. A missing one is reported, not fatal:

```
[rpc] WARNING: host does not implement 1 required method(s): hostLog; calls to them will fail
```

The Rust side implements it like any other method (`peer.register("hostLog", "s", "s", ...)`). Rules:

- the shim is installed after module evaluation, so **call host functions inside a function body**, not at module top level;
- a host call is asynchronous by nature: it returns a `Promise`, so `await` it (or return it from an `async` function);
- a bare call is resolved by name with no prefix, so the Rust method name must equal the identifier used in the source;
- `Artifact::host_calls` exposes the collected list, sorted and deduplicated, for build scripts that want to assert on it.

### Read-only globals pushed by the parent

During HI negotiation the parent can push JSON values one-way as read-only globals in the child:

```rust
let cfg = bun_bridge::BridgeConfig::default()
    .readonly_global("DEMO_CONFIG", serde_json::json!({ "mode": "prod" }));
let bridge = bun_bridge::Bridge::start_with_setup(cfg, |peer| { /* register ... */ }).await?;
// or peer.set_readonly_global(name, value) before HI
```

The build scans the child's JS/TS sources with oxc semantic scopes and emits every free-global write (`GLOBAL_WRITES`, with source locations; local shadowing is ignored). At HI the child checks the `ro=1` flag, rejects any overlap with `GLOBAL_WRITES` (including dynamic `globalThis[key]` writes), installs each value as a non-writable, non-configurable `globalThis` property, and verifies the descriptor plus a write probe. Any violation logs `[rpc] fatal` and exits so the parent fails fast.

### Host calls look synchronous

A host call is a cross-process round trip, so at runtime it is a `Promise`. The build removes that difference instead of pushing it onto business code: the scanned tree is mirrored into `OUT_DIR/src`, and on the mirror

- every function that reaches a host call (directly, or through the local call graph, in this file or an imported one) becomes `async`;
- its return annotation `: T` becomes `: Promise<T>`;
- every call on that path — the host call itself and every call to a function that became async — gets `await`;
- exports whose function became async are awaited by the generated wrapper, so the Rust side still sees the declared `T`.

The source therefore works exactly as written:

```ts
declare const hostGet: (k: string) => string;

export function read(k: string): string {
  return hostGet(k);        // no `await`, no `async`: the build inserts both
}
```

Only the mirror under `OUT_DIR` is rewritten; the original files are never modified.

Not rewritable, so the build fails closed instead of producing a silent wrong value:

| source shape | why |
|---|---|
| `function f(a = hostGet())` | `await` is not allowed in a parameter default |
| class field initializer / decorator using a host call | same |
| object or class method, getter/setter, constructor, generator | cannot become `async function` by inserting one keyword |
| passing an async-ified function as a value (`arr.map(f)`, `setTimeout(f, 0)`) | the callee would receive a `Promise`; await the call site by hand instead |

Two consequences: keep the bridged sources under the entry directory (relative imports pointing outside it are not mirrored), and a function that became async now types as `Promise<T>` (irrelevant at runtime, bun strips types).


## Type mapping (child-side scanning)

Types come from an inline annotation in `.ts`, or from the JSDoc block above the export in `.js`.

| TS / JSDoc type | wire | what JS receives |
|---|---|---|
| `string` / `String` / `{string}` | `s` | `string` |
| `Uint8Array` / `Buffer` / `ArrayBuffer` / `ArrayBufferLike` / `ArrayBufferView` (also inside `{}`) | `y` | zero-copy `Uint8Array` over the mapping |
| `number` / `Number` / `{number}` | `n` | `number` |
| `boolean` / `Boolean` / `{boolean}` | `b` | `boolean` |
| `null` / `undefined` / `{null}` / `{undefined}` | `z` | `null` |

`void` is additionally allowed as a return type (`v`). `Promise<T>` (or `{Promise<T>}`) is unwrapped and makes the wrapper async. A union that only adds `null` / `undefined` (`string | undefined`, `?string`) is simplified first. **Any other type (object, array, real union, generic) fails at build time** - `JSON.stringify` it into a string first.

## Plain JavaScript via JSDoc

`.js` files cannot carry inline annotations (bun rejects them: `TS8010: Type annotations can only be used in TypeScript files`), so the scanner falls back to the JSDoc block that sits immediately above the export:

```js
/**
 * @param {string} s
 * @param {Uint8Array} blob
 * @returns {Promise<string>}
 */
export async function handle(s, blob) { ... }
```

- Inline annotations always win over JSDoc, so mixed `.ts` / `.js` trees behave predictably.
- Supported tags: `@param {Type} name`, `@param {Type} [name]`, `@param {Type} [name=default]`, `@returns {Type}` / `@return {Type}`. Several tags on one line are fine.
- A block only applies to the export right below it; an export with no annotation and no JSDoc fails the build with the file and line, naming the parameter.
- `@param {?string}` (Closure nullable) and `@returns {void}` are understood; `{object}` / `{Array}` are not.

## Performance (measured, single machine, /dev/shm)

| payload | one round trip | one-way throughput | notes |
|---|---|---|---|
| scalar call | 0.26 ms | ~3.8k/s serial | no payload, pure frame round trip |
| string 1 MiB | 10.9 ms | ~184 MB/s both ways | bound by UTF-8 <-> UTF-16 transcoding |
| string 100 MB | 1.2-1.3 s | ~310 MB/s one way | same |
| bytes 100 MB | 0.61 s | ~660 MB/s one way | no transcoding, twice as fast |
| 10 x 10 MB strings concurrent | 747 ms | 268 MB/s both ways | 1.49x over serial (Bun transcodes single-threaded) |

**Send large payloads as bytes (`Uint8Array`), not as base64 strings**: it avoids a 33% blow-up plus a transcode, and measured 2-5x faster (bytes at 1 MiB ~1000 MB/s, 8 MiB ~2000 MB/s both ways).

## Child build flags (run by the library)

AOT is chosen automatically when the target matches the host; both paths go through `bun compile`:

```bash
# native arch (target == host)
bun compile --aot --no-compile-function-source   --trim --trim-locales=en --disallow-code-generation-from-strings=strict   --minify --target bun-linux-x64 --outfile <OUT_DIR>/rpc-child entry.ts

# cross build (target != host): bun cannot AOT across architectures, and the docs require an explicit --no-aot
bun compile --no-aot   --trim --trim-locales=en --disallow-code-generation-from-strings=strict   --minify --target bun-linux-arm64 --outfile <OUT_DIR>/rpc-child entry.ts
```

| flag | effect |
|---|---|
| `--aot` | true native code. **39.9 MB** binary (vs 78 MB with `--no-aot`), no JIT at startup |
| `--no-aot` | used automatically for cross builds (bun cannot AOT across architectures) |
| `--trim --trim-locales=en` | drop unused Bun/Node APIs and extra locales |
| `--disallow-code-generation-from-strings=strict` | forbid `eval` / `new Function` at runtime (unneeded for static TS) |
| `--no-compile-function-source` | do not embed function sources; `fn.toString()` returns `[native code]` |
| `--minify` | minify user and protocol code |

`--aot` also type-checks: a type error in your `api.ts` **fails the build** instead of shipping bad types.

**Rule**: `target == host` -> `--aot`; otherwise `--no-aot` plus a `cargo:warning` (78 MB, JIT startup). `--no-compile-function-source` is only passed with `--aot`, since bun rejects it with `requires --aot`.

## /dev/shm capacity

Arena size = `2 x slot x count` (one region per side). Size it as "max payload x concurrency":

```bash
# 100 MB x 10 concurrent
export RPC_SHM_SLOT=$((105 << 20)) RPC_SHM_COUNT=10   # about 2.1 GiB
mount -o remount,size=4G /dev/shm                     # production
```

When slots run out the **sender waits** (no fallback to the pipe, no fragmentation) and fails with `shm slots exhausted` after the timeout.

## Linux production deployment (P0 prerequisites)

Linux is the supported production target (`PR_SET_PDEATHSIG` orphan protection is Linux-only, `bun-bridge/src/bridge.rs:271-289`). Complete all three items before rollout:

1. **Size `/dev/shm` for the arena.** Default arena is `2 × RPC_SHM_SLOT × RPC_SHM_COUNT` = `2 × 128 MiB × 12` ≈ 3 GiB (`bun-bridge/src/bridge.rs:42-43`). Too little space fails startup with `/dev/shm too small`; slot exhaustion waits until the call timeout (no pipe fallback, no fragmentation). On every target host: `mount -o remount,size=4G /dev/shm`, or set `RPC_SHM_SLOT` / `RPC_SHM_COUNT` to `max payload × concurrency` with `RPC_SHM_COUNT >= 2 × concurrency + 2`, and verify free `/dev/shm` before starting.
2. **Pin Bun 1.5+ and build AOT on the target architecture.** `target == host` selects `--aot --no-compile-function-source` (39.9 MB, type-checked); a cross build falls back to `--no-aot` (78 MB, JIT startup, `bun-bridge-build/src/bun.rs:126-149`). Fix `BUN_BRIDGE_BUN` / `BUN_BRIDGE_TARGET` in the build image and compile the child on the target Linux host (CI uses Bun 1.5.0).
3. **Wire up stderr logging, alerting and child restart.** The crate has no built-in metrics/tracing; `RpcErr` carries only `message: String` (`bun-bridge/src/rpc.rs:108`). Child logs must use `console.error` (fd2), since `console.log` writes to the protocol pipe (fd1) and corrupts frames (`bun-bridge/src/io_blocking.rs:7-9`). Forward stderr to the host logging/alerting pipeline, supervise with `Bridge::is_alive()` (`bun-bridge/src/bridge.rs:379`) and rebuild `Bridge` on child exit — the library does not auto-restart. Track slot-wait count, timeout rate, child liveness and `/dev/shm` usage via production telemetry.

## Environment variables

| variable | default | purpose |
|---|---|---|
| `BUN_BRIDGE_CHILD` | injected at build time | child binary path (can override at runtime) |
| `BUN_BRIDGE_TARGET` | cargo `TARGET` | bun target or cargo triple; highest priority |
| `BUN_BRIDGE_BUN` | `bun` | bun executable |
| `BUN_BRIDGE_SKIP` | - | `1` = emit the entry only, skip the child build (offline / no bun) |
| `RPC_SHM` | `<tmp>/bun-bridge-<pid>-<nanos>.shm` | arena path |
| `RPC_SHM_SLOT` | 128 MiB | bytes per slot |
| `RPC_SHM_COUNT` | 12 | slot count (hard rule `>= 2 x concurrency + 2`) |
| `BUN_BRIDGE_TIMEOUT_MS` | 20000 | default call timeout |

## Privacy

The library knows **nothing about your business**: no corpus paths, no corpus content, no internal hosts. Your business TS lives in your own repository and is passed in:

```rust
Build::new("src")            // relative to your project
```

Before publishing:

```bash
cargo package --list -p bun-bridge        # should only show src/, ts/, Cargo.toml, README
cargo package --list -p bun-bridge-build  # the same plus the ts/ runtime templates
```

The concrete deny-list lives in the repository variable `GUARD_PATTERN` and is **never written into repository files**; CI scans against it on every push.

## Status

v0.5.2: build-time recursive `.ts` + `.js` export scan (JSDoc types for plain JS) with `awaitify` rewriting so host calls look synchronous; protocol v6.3 (fixed-length frames + shared memory + method-table negotiation + one-way read-only globals + unified timeout budget); Linux child compiled with Bun 1.5 AOT on the target host. End-to-end example in `examples/demo`, performance baseline in `examples/bench`.
