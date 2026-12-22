# bun-bridge

[English](README.md)

Rust 主进程 ⇄ Bun 子进程（`bun compile --aot` 原生二进制）的**双向函数调用桥**。

- 通道：stdin/stdout 上的**定长二进制帧**（`len:u32` + 16 B 头 + 定长值区），线上没有 JSON 信封。
- 大块：字符串 / 字节一律走 `/dev/shm`，参数方向**零拷贝**（Bun 侧 `encodeInto` 直写映射区）。
- 方法表：两侧各自声明，启动时一帧 `HI` 交换，取并集按名字字典序编号，线上只传 `u16` 下标。
- 铁律：**一个方法名只能有一侧实现**（父端 / 子端不允许同名），同名启动即 `duplicate method` 断链。

```rust
// build.rs —— 扫描 TS 导出函数（支持 glob），生成子端入口并编译成原生二进制
bun_bridge_build::Build::new(["src/**/*.ts"]).run_and_emit()?;

// main.rs —— 起步：子端路径由 build.rs 注入（bun_bridge::child!()）
let bridge = bun_bridge::Bridge::start_at_with_setup(bun_bridge::child!(), |peer| {
    peer.register("log", "s", "s", bun_bridge::handler(|(m,): (String,), _| async move {
        Ok(bun_bridge::Out::Val(serde_json::json!(m)))
    }));
}).await?;
let n = bridge.call("api.add", serde_json::json!([1, 2])).await?.into_val();
```

```ts
// src/api.ts —— 只有 export 的函数会被桥接（同步 / async 均可）
export function add(a: number, b: number): number { return a + b; }
export async function upper(s: string): Promise<string> { return s.toUpperCase(); }
```

## 两个 crate

| crate | 何时用 | 干什么 |
|---|---|---|
| `bun-bridge` | 运行时依赖 | `Bridge`：spawn 子端、建 arena、双向 `call` / `register` |
| `bun-bridge-build` | `[build-dependencies]` | 扫描 TS、生成入口、`bun compile`（AOT 自适应） |

## 返回值形态：`Out`

`call` 返回 `Out`（`Val(serde_json::Value)` 或 `Bytes(Vec<u8>)`）：

| 方法 | 用途 |
|---|---|
| `.into_val()` | 当 JSON 用（`Bytes` 会展开成数字数组，只适合小字节） |
| `.into_bytes()` | 当裸字节用（大块走这条） |
| `.as_str()` | 字符串直取 |
| `.is_bytes()` | 判断是不是字节回程 |

子端返回 `Uint8Array` / `Buffer` 时走`RT_B`，**不经过 JSON**，100 MB 级也不膨胀。

## 入口写法：glob

```rust
Build::new(["src/**/*.ts"])                 // 通配：跨任意层目录（含 0 层）
Build::new(["src/*.ts", "lib/extra.ts"])    // 混写：glob 与字面路径任意组合
```

| 语法 | 含义 |
|---|---|
| `*` | 段内任意字符（不跨 `/`） |
| `?` | 段内单个字符 |
| `**` | 跨任意层目录，含 0 层（`src/**/*.ts` 能匹配 `src/a.ts`） |

- 相对路径以 `CARGO_MANIFEST_DIR` 为基准，`build.rs` 不用关心 cwd。
- 展开结果**按路径排序、去重**，生成顺序稳定。
- 一条 glob **一条都没匹配到 → 构建期报错**（`没有匹配到任何文件`），不会静默生成空子端。
- 不支持 `[...]` 字符类与 `{a,b}` 展开，需要时多写几条。
- 跨文件**方法名必须全局唯一**，撞名报 `duplicate method`。
- `cargo:rerun-if-changed` 同时监听 glob 的静态前缀目录（新增文件能触发）与每个命中的文件（内容修改能触发）。

## 方法命名（带路径，跨目录天然不撞名）

线上方法名 = **`<相对路径点分>.<函数名>`**，路径基准按入口写法决定：

| 入口写法 | 文件 | 函数 | 线上名 |
|---|---|---|---|
| `src/**/*.ts` | `src/api.ts` | `add` | `api.add` |
| `src/**/*.ts` | `src/user/db/api.ts` | `get` | `user.db.api.get` |
| `src/api.ts`（字面） | `src/api.ts` | `add` | `src.api.add` |
| `../other/api.ts`（项目外） | — | `add` | `api.add` |

- glob 的基准是它的**静态前缀**（`src/**/*.ts` → `src`）；字面路径的基准是**项目根**（没声明起点，全路径最安全）；解析不到就退化成文件名。
- 文件名里的 `-` 会转成 `_`；扩展名去掉。
- 所以不同目录下同名 `get` 不会撞；只有**同一文件里两次同名导出**才会报 `duplicate method`（报错带两侧文件名与行号）。
- 想回到裸函数名（单文件场景）：`Build::new([...]).flat_names()`，此时跨文件同名会立刻 `duplicate method`。

**中文/UTF-8 名：支持。** `src/示例目录/演示模块.ts` 里的 `求和` → `示例目录.演示模块.求和`。方法名全程是 UTF-8 字节串，不做标识符化；长度上限 4096 字节（`HI` 帧长度字段 `u16`，中文 3 字节/字），超了构建期报错。

## 类型映射（子端扫描规则）

| TS 参数类型 | 线上 | JS 收到 |
|---|---|---|
| `string` / `String` | `s` | `string` |
| `Uint8Array` / `Buffer` / `ArrayBuffer` / `ArrayBufferLike` / `ArrayBufferView` | `y` | 映射上的零拷贝 `Uint8Array` |
| `number` | `n` | `number` |
| `boolean` | `b` | `boolean` |
| `null` / `undefined` | `z` | `null` |

返回位额外支持 `void`（`v`）。**其它类型（对象、数组、联合、泛型）一律编译期报错**——先 `JSON.stringify` 成字符串再传。

## 性能（实测，单机 `/dev/shm`）

| payload | 一次往返 | 单向吞吐 | 说明 |
|---|---|---|---|
| 标量调用 | 0.26 ms | ~3.8k 次/s 串行 | 无 payload，纯帧往返 |
| 字符串 1 MiB | 10.9 ms | ~184 MB/s 双向 | 瓶颈是 UTF-8 ⇄ UTF-16 转换 |
| 字符串 100 MB | 1.2–1.3 s | ~310 MB/s 单向 | 同上 |
| 字节 100 MB | 0.61 s | ~660 MB/s 单向 | 无转换，快 2 倍 |
| 10 × 10 MB 字符串并发 | 747 ms | 268 MB/s 双向 | 相对串行 1.49×（Bun 单线程编解码） |

**大 payload 用字节位（`Uint8Array` / `blob_ref`），不要用 base64 字符串**：少一次 33% 膨胀和一次编解码，实测快 2–5 倍（字节 1 MiB ≈ 1000 MB/s，8 MiB ≈ 2000 MB/s 双向）。

## 子端编译参数（库自动执行）

库按「目标 == 宿主」**自适应**选择 AOT，统一走 `bun compile`：

```bash
# 本机架构（target == host）
bun compile --aot --no-compile-function-source \
  --trim --trim-locales=en --disallow-code-generation-from-strings=strict \
  --minify --target bun-linux-x64 --outfile <OUT_DIR>/rpc-child entry.ts

# 交叉构建（target != host）：bun 不允许跨架构 AOT，官网要求显式 --no-aot
bun compile --no-aot \
  --trim --trim-locales=en --disallow-code-generation-from-strings=strict \
  --minify --target bun-linux-arm64 --outfile <OUT_DIR>/rpc-child entry.ts
```

| 参数 | 作用 |
|---|---|
| `--aot` | 真正编译成原生代码。**体积 39.9 MB**（`--no-aot` 是 78 MB），启动无 JIT |
| `--no-aot` | 交叉构建时自动使用（bun 的 `--aot` 不能跨架构） |
| `--trim --trim-locales=en` | 裁掉未用的 Bun/Node API 与多余 locale |
| `--disallow-code-generation-from-strings=strict` | 运行时禁 `eval` / `new Function`（纯静态 TS 不需要） |
| `--no-compile-function-source` | 不内嵌函数源码，`fn.toString()` 返回 `[native code]` |
| `--minify` | 压缩业务与协议代码 |

`--aot` 会做完整类型检查：业务 `api.ts` 有类型错误会**在构建期失败**（fail-close，不会带着错类型跑起来）。

**自适应规则**：`target == host` → `--aot`；不等 → `--no-aot` 并打一条 `cargo:warning`（78 MB、启动走 JIT）。`--no-compile-function-source` 只在 `--aot` 下传，因为 bun 会以 `requires --aot` 拒绝。要 AOT 就在目标架构机器上构建。

## `/dev/shm` 容量

arena 大小 = `2 × slot × count`（两侧各一份 region）。按「最大 payload × 并发数」配：

```bash
# 100 MB × 10 并发
export RPC_SHM_SLOT=$((105 << 20)) RPC_SHM_COUNT=10   # ≈ 2.1 GiB
mount -o remount,size=4G /dev/shm                     # 生产环境
```

槽位不足时**发送方等待**（不回落管道、不分片），等不到超时即报 `shm slots exhausted`。

## 环境变量

| 变量 | 默认 | 作用 |
|---|---|---|
| `BUN_BRIDGE_CHILD` | build 时注入 | 子端二进制路径（运行期覆盖用） |
| `BUN_BRIDGE_TARGET` | cargo 的 `TARGET`（`cargo build --target` 的实际目标） | bun target 名或 cargo triple 均可；优先级 `BUN_BRIDGE_TARGET` > `Build::target()` 之外的最后兜底 |
| `BUN_BRIDGE_BUN` | `bun` | bun 可执行文件 |
| `BUN_BRIDGE_SKIP` | — | `1` = 只生成入口不编译（离线 / CI 无 bun） |
| `RPC_SHM` | 自动 `<tmp>/bun-bridge-<pid>-<nanos>.shm` | arena 路径 |
| `RPC_SHM_SLOT` | 128 MiB | 单槽大小 |
| `RPC_SHM_COUNT` | 12 | 槽数（硬规则 `≥ 2 × 并发 + 2`） |
| `BUN_BRIDGE_TIMEOUT_MS` | 20000 | 默认调用超时 |

## 隐私边界

库本身**不认识任何业务**：不含语料路径、不含语料内容、不含内网地址。使用时把业务 TS 放在你自己的仓库里，通过

```rust
Build::new(["src/api.ts"])   // 相对你项目的路径
```

传进去即可。发布前的自查：

```bash
cargo package --list -p bun-bridge        # 只应出现 src/、ts/、Cargo.toml、README
cargo package --list -p bun-bridge-build  # 同上 + ts/ 运行时模板
```

具体黑名单由仓库 Variable `GUARD_PATTERN` 管理，**不写进仓库文件**；CI 会在每次 push 时按它扫一遍。

## 状态

v0.1：协议 v6.3（定长帧 + 共享内存 + 方法表协商 + 方法名唯一所有权）。端到端示例见 `examples/demo`，性能基线见 `examples/bench`。
