# bun-bridge

[中文说明](README.zh-CN.md)

Duplex function-call bridge between a **Rust host process** and a **Bun child process** running a native binary built with `bun compile --aot`.

- Channel: fixed-length binary frames over stdin/stdout (`len:u32` + 16-byte header + fixed value area). No JSON envelope on the wire.
- Bulk data: strings and bytes always travel through `/dev/shm`; arguments are zero-copy (`encodeInto` writes straight into the mapping on the Bun side).
- Method table: each side declares what it implements, one `HI` frame is exchanged at startup, both take the union and number it lexicographically, and the wire only carries a `u16` index.
- Hard rule: **a method name belongs to exactly one side**. A name implemented on both sides fails startup with `duplicate method`.

```rust
// build.rs -- scan exported TS functions (glob supported), emit the child entry, compile it
bun_bridge_build::Build::new(["src/**/*.ts"]).run_and_emit()?;

// main.rs -- start; the child path was injected by build.rs (bun_bridge::child!())
let bridge = bun_bridge::Bridge::start_at_with_setup(bun_bridge::child!(), |peer| {
    peer.register("log", "s", "s", bun_bridge::handler(|(m,): (String,), _| async move {
        Ok(bun_bridge::Out::Val(serde_json::json!(m)))
    }));
}).await?;
let n = bridge.call("api.add", serde_json::json!([1, 2])).await?.into_val();
```

```ts
// src/api.ts -- only exported functions are bridged (sync or async)
export function add(a: number, b: number): number { return a + b; }
export async function upper(s: string): Promise<string> { return s.toUpperCase(); }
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

## Entry patterns: glob

```rust
Build::new(["src/**/*.ts"])                 // any depth, including zero levels
Build::new(["src/*.ts", "lib/extra.ts"])    // mix globs and literal paths freely
```

| syntax | meaning |
|---|---|
| `*` | any run of characters inside one segment (never `/`) |
| `?` | one character inside a segment |
| `**` | any number of directory levels, including zero (`src/**/*.ts` matches `src/a.ts`) |

- Relative paths resolve against `CARGO_MANIFEST_DIR`; `build.rs` never worries about cwd.
- Expansions are **sorted and deduplicated**, so codegen order is stable.
- A pattern that matches **nothing fails the build** (`matched no files`) instead of emitting an empty child.
- `[...]` character classes and `{a,b}` brace expansion are unsupported; write more patterns instead.
- Method names must be **globally unique** across files; a clash reports `duplicate method`.
- `cargo:rerun-if-changed` watches both the static prefix directory (new files retrigger) and every matched file (edits retrigger).

## Method naming
| entry pattern | file | function | wire name |
|---|---|---|---|
| `src/**/*.ts` | `src/api.ts` | `add` | `api.add` |
| `src/**/*.ts` | `src/user/db/api.ts` | `get` | `user.db.api.get` |
| `src/api.ts` (literal) | `src/api.ts` | `add` | `src.api.add` |
| `../other/api.ts` (outside) | - | `add` | `api.add` |

- A glob is based on its **static prefix** (`src/**/*.ts` -> `src`); a literal path is based on the **project root**; when neither resolves, the file name is used.
- The extension is dropped, path separators become `.`, and `-` becomes `_`.
- Different directories can therefore reuse `get`; only **two same-name exports in one file** report `duplicate method` (with both file names and line numbers).
- `Build::new([...]).flat_names()` returns to bare function names for single-file projects; cross-file clashes then fail at once.

**CJK / UTF-8 names work.** `src/示例目录/演示模块.ts` exporting `求和` becomes `示例目录.演示模块.求和`. Names are UTF-8 byte strings and never turned into identifiers; the limit is 4096 bytes (the `HI` length field is `u16`, and CJK costs 3 bytes per char), and anything longer fails the build.

## Type mapping (child-side scanning)

| TS argument type | wire | what JS receives |
|---|---|---|
| `string` / `String` | `s` | `string` |
| `Uint8Array` / `Buffer` / `ArrayBuffer` / `ArrayBufferLike` / `ArrayBufferView` | `y` | zero-copy `Uint8Array` over the mapping |
| `number` | `n` | `number` |
| `boolean` | `b` | `boolean` |
| `null` / `undefined` | `z` | `null` |

`void` is additionally allowed as a return type (`v`). **Any other type (object, array, union, generic) fails at compile time** - `JSON.stringify` it into a string first.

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
Build::new(["src/api.ts"])   // relative to your project
```

Before publishing:

```bash
cargo package --list -p bun-bridge        # should only show src/, ts/, Cargo.toml, README
cargo package --list -p bun-bridge-build  # the same plus the ts/ runtime templates
```

The concrete deny-list lives in the repository variable `GUARD_PATTERN` and is **never written into repository files**; CI scans against it on every push.

## Status

v0.1: protocol v6.3 (fixed-length frames + shared memory + method-table negotiation + single ownership of names). End-to-end example in `examples/demo`, performance baseline in `examples/bench`.
