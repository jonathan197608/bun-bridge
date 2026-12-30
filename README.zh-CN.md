# bun-bridge

[English](README.md)

Rust 主进程 ⇄ Bun 子进程（`bun compile --aot` 原生二进制）的**双向函数调用桥**。

- 通道：stdin/stdout 上的**定长二进制帧**（`len:u32` + 16 B 头 + 定长值区），线上没有 JSON 信封。
- 大块：字符串 / 字节一律走 `/dev/shm`，参数方向**零拷贝**（Bun 侧 `encodeInto` 直写映射区）。
- 方法表：两侧各自声明，启动时一帧 `HI` 交换，取并集按名字字典序编号，线上只传 `u16` 下标。
- 只读全局：`HI` 同时允许主端**单向推送**只读全局变量；子端静态校验源码无重赋值并装成不可写全局，违者 fail-close。
- 铁律：**一个方法名只能有一侧实现**（父端 / 子端不允许同名），同名启动即 `duplicate method` 断链。

```rust
// build.rs —— 递归扫描目录下的所有 TS / JS 导出函数，生成子端入口并编译成原生二进制
bun_bridge_build::Build::new("src").run_and_emit()?;

// main.rs —— 起步：子端路径由 build.rs 注入（bun_bridge::child!()）
let bridge = bun_bridge::Bridge::start_at_with_setup(bun_bridge::child!(), |peer| {
    peer.register("log", "s", "s", bun_bridge::handler(|(m,): (String,), _| async move {
        Ok(bun_bridge::Out::Val(serde_json::json!(m)))
    })).expect("register log");
}).await?;
let n = bridge.call("api.add", serde_json::json!([1, 2])).await?.into_val();
```

```ts
// src/api.ts —— 只有 export 的函数会被桥接（同步 / async 均可）
export function add(a: number, b: number): number { return a + b; }
export async function upper(s: string): Promise<string> { return s.toUpperCase(); }
```

```js
// src/plain/text.js —— 纯 JS 同样可用，签名取自 JSDoc
/** @param {string} s  @returns {string} */
export function shout(s) { return s.toUpperCase() + "!"; }
```

## 两个 crate

| crate | 何时用 | 干什么 |
|---|---|---|
| `bun-bridge` | 运行时依赖 | `Bridge`：spawn 子端、建 arena、双向 `call` / `register` |
| `bun-bridge-build` | `[build-dependencies]` | 扫描 TS/JS、生成入口、`bun compile`（AOT 自适应） |

## 返回值形态：`Out`

`call` 返回 `Out`（`Val(serde_json::Value)` 或 `Bytes(Vec<u8>)`）：

| 方法 | 用途 |
|---|---|
| `.into_val()` | 当 JSON 用（`Bytes` 会展开成数字数组，只适合小字节） |
| `.into_bytes()` | 当裸字节用（大块走这条） |
| `.as_str()` | 字符串直取 |
| `.is_bytes()` | 判断是不是字节回程 |

子端返回 `Uint8Array` / `Buffer` 时走`RT_B`，**不经过 JSON**，100 MB 级也不膨胀。

## 入口写法：一个目录

```rust
Build::new("src")            // 相对 CARGO_MANIFEST_DIR
Build::new("src/bridge")     // 子目录一样有效
```

- **递归**遍历目录，里面所有 `.ts` 和 `.js` 都会被扫描。
- `.d.ts`（只有声明、没有运行体）、`node_modules`、点开头目录自动跳过。
- 相对路径以 `CARGO_MANIFEST_DIR` 为基准，`build.rs` 不用关心 cwd。
- 文件**按路径排序**，生成顺序与方法编号稳定。
- 目录不存在 → `is not a directory`；目录里没有 `.ts`/`.js` → `no .ts or .js file found`。两种情况都 fail-close，不会静默生成空子端。
- `cargo:rerun-if-changed` 监听目录本身（增删文件能触发）与每个扫到的文件（内容修改能触发）。

## 方法命名（带路径，跨目录天然不撞名）

线上方法名 = **`<相对入口目录的点分路径>.<函数名>`**：

| 入口目录 | 文件 | 函数 | 线上名 |
|---|---|---|---|
| `src` | `src/api.ts` | `add` | `api.add` |
| `src` | `src/user/db/api.ts` | `get` | `user.db.api.get` |
| `src` | `src/plain/text.js` | `shout` | `plain.text.shout` |
| `../shared/src` | `../shared/src/api.ts` | `add` | `api.add` |

- 基准是**入口目录**本身；扩展名去掉，路径分隔符变 `.`，`-` 变 `_`。
- 所以不同目录下同名 `get` 不会撞；只有**同一文件里两次同名导出**才会报 `duplicate method`（报错带两侧文件名与行号）。
- 想回到裸函数名：`Build::new("src").flat_names()`，此时跨文件同名会立刻 `duplicate method`。

**中文/UTF-8 名：支持。** `src/示例目录/演示模块.ts` 里的 `求和` → `示例目录.演示模块.求和`。方法名全程是 UTF-8 字节串，不做标识符化；长度上限 4096 字节（`HI` 帧长度字段 `u16`，中文 3 字节/字），超了构建期报错。

## 内部导出不进桥

`import` / 再导出语句从 **oxc AST** 读取，注释、字符串、`import type` 都无需特殊处理。一个 export **被扫描集合里的其他文件 import** 时，它属于内部实现，不注册成方法：

```ts
// src/util.ts —— 被 api.ts import，所以是内部函数
export function helper(a: number): number { return a + 1 }

// src/api.ts —— 会暴露给 Rust
import { helper } from "./util";
export function add(a: number, b: number): number { return helper(a + b) }
```

| 源码写法 | 解析目标 | 效果 |
|---|---|---|
| `import { helper } from "./util"` | `util.ts` / `util.js` / `util/index.*` | 隐藏 `util.helper` |
| `import { helper } from "./util.js"`（NodeNext 风格，实际文件是 `util.ts`） | `util.ts` | 隐藏 |
| `import * as u from "./util"` 且用了 `u.helper()` | 按成员访问判定 | 只隐藏 `helper` |
| `export * from "./util"` | 再导出 | `util` 的全部导出都隐藏 |
| `import type { T } from "./util"` | 纯类型，运行时抹掉 | 不隐藏 |
| `import { read } from "node:fs"` / 路径别名 | 不在扫描集合内 | 不隐藏 |

- `Build::expose_internal(true)` 可以把它们全部重新暴露。
- 构建期不打印任何提示：藏起来就是既定行为，不是异常。需要核对的 build script 可以读 `Artifact::hidden` 拿到被剔除的名单。
- 另一种做法是改名：真要给 Rust 调用，就别让同目录其他文件 import 它，或者把它挪出入口目录。

## 宿主调用：子端裸调用回 Rust

判定基于 **oxc AST + 语义作用域**（不做文本扫描），因此变量遮蔽、提升、块级作用域都是精确的。满足全部条件时，扫描到的调用被判定为**必须由 Rust 端实现**：

- 被调方是裸标识符后紧跟 `(`（不是 `x.f(...)` / `x?.f(...)`）；
- 不在 JS/Bun 内建白名单（`JSON`、`Object`、`String`、`Math`、`console`、`Bun`、`process`、`Buffer`、`Array`、`Promise` 等）；
- 不是本文件声明的名字——但 `declare const f` / `declare function f` 例外，它只是类型声明，真实值来自宿主。

```ts
// src/api.ts
declare const hostLog: (m: string) => Promise<string>;   // 只有类型，值由 Rust 提供
export async function ping(s: string): Promise<string> {
  const t = s.trim().toUpperCase();                       // 内建方法，不算宿主调用
  return await hostLog(t);                                // 宿主调用
}
```

构建期把这些名字写进生成的 entry，装一个 `globalThis` 垫片把调用转成 `ep.call(name, args)`，并把名单作为 `expects` 传给端点：

```ts
const HOST_CALLS: string[] = ["hostLog"];
const ep = new RpcEndpoint(..., { ..., expects: HOST_CALLS });
for (const n of HOST_CALLS) {
  (globalThis as any)[n] = (...a: any[]) => ep.call(n, a);
}
```

启动协商时，子端逐个核对宿主声明的方法表；缺了只告警，不致命：

```
[rpc] WARNING: host does not implement 1 required method(s): hostLog; calls to them will fail
```

Rust 端按普通方法实现即可（`peer.register("hostLog", "s", "s", ...)`）。约束：

- 垫片在模块求值之后才安装，**宿主函数必须在函数体内调用**，不能写在模块顶层；
- 宿主调用天然异步，返回 `Promise`，需要 `await`（或在 `async` 函数里直接 return）；
- 裸调用按名字直接匹配，不带任何前缀，所以 Rust 的方法名要与源码里的标识符完全一致；
- `Artifact::host_calls` 暴露收集到的名单（已排序去重），供 build script 断言。

### 主端推送只读全局变量

`HI` 协商阶段主端可单向推送 JSON 值作为子端的只读全局变量；子端在 `onHi` 中完成三层校验后才继续协商：

```rust
let cfg = bun_bridge::BridgeConfig::default()
    .readonly_global("DEMO_CONFIG", serde_json::json!({ "mode": "prod" }));
let bridge = bun_bridge::Bridge::start_with_setup(cfg, |peer| { /* register ... */ }).await?;
// 也可以用 peer.set_readonly_global(name, value)（仅限 HI 前）
```

```ts
declare const DEMO_CONFIG: { mode: string }; // 类型声明，无运行时赋值
export function readConfig(): string { return DEMO_CONFIG.mode; }
```

- 协议层：HI 帧追加全局段，每条带 `ro=1` 只读标志；父端拒绝子端反向推送（单向），并限制名称（ASCII 标识符、禁 `__proto__` / `prototype` / `constructor` / `globalThis`）与体积（单值 ≤ 1 MiB、总量 ≤ 4 MiB、数量 ≤ 1024）。
- 构建期：`bun-bridge-build` 用 oxc 语义作用域扫描子端源码中所有对自由全局的赋值 / 更新 / `delete` / 循环写与 `globalThis.X`、`globalThis[key]` 写入，写入 `entry.ts` 的 `GLOBAL_WRITES`（含文件行号，局部变量遮蔽不算）。
- 子端启动期：HI 到达时逐条核对 `ro` 标志、全局名与 `GLOBAL_WRITES`（含动态 `globalThis` 写通配）及是否已存在同名全局，再把值装成 `writable:false, configurable:false` 并做描述符与写入试探自检；任一不通过即打印 `[rpc] fatal` 并退出，父端快速断链而非空等超时。

### 宿主调用写起来仍是同步的

宿主调用是跨进程往返，运行时必然是 `Promise`。构建期把这个差异抹平，而不是推给业务代码：扫描目录整树镜像到 `OUT_DIR/src`，在镜像上

- 凡是能到达宿主调用的函数（直接调用，或经本文件 / 被 import 文件的本地调用链）一律变 `async`；
- 其返回注解 `: T` 同步改成 `: Promise<T>`；
- 这条链上的每个调用点——宿主调用本身，以及调用「已变 async 的函数」的地方——都补 `await`；
- 变成 async 的导出方法，由生成的 wrapper 负责 await，Rust 端拿到的仍是声明里的 `T`。

所以源码照同步写法写就行：

```ts
declare const hostGet: (k: string) => string;

export function read(k: string): string {
  return hostGet(k);        // 不写 await、不写 async，构建期自动补
}
```

只改 `OUT_DIR` 下的镜像，原文件一个字节都不动。

无法改写时构建期直接失败（fail-close，绝不产出静默错值）：

| 源码形态 | 原因 |
|---|---|
| `function f(a = hostGet())` | 参数默认值里不允许 `await` |
| 类字段初始值 / 装饰器里调宿主 | 同上 |
| 对象方法、类方法、getter/setter、constructor、generator | 插一个关键字变不成 `async function` |
| 把已变 async 的函数当值传递（`arr.map(f)`、`setTimeout(f, 0)`） | 被调用方会拿到 `Promise`；请在该调用点手工 await |

两点配套约束：桥接源码要放在入口目录下（指向目录外的相对 import 不会被镜像）；变 async 的函数在类型层面变成 `Promise<T>`，运行期无影响（bun 只剥类型）。


## 类型映射（子端扫描规则）

类型来源：`.ts` 取内联注解，`.js` 取紧邻导出上方的 JSDoc。

| TS / JSDoc 类型 | 线上 | JS 收到 |
|---|---|---|
| `string` / `String` / `{string}` | `s` | `string` |
| `Uint8Array` / `Buffer` / `ArrayBuffer` / `ArrayBufferLike` / `ArrayBufferView`（也含 `{}` 形式） | `y` | 映射上的零拷贝 `Uint8Array` |
| `number` / `Number` / `{number}` | `n` | `number` |
| `boolean` / `Boolean` / `{boolean}` | `b` | `boolean` |
| `null` / `undefined` / `{null}` / `{undefined}` | `z` | `null` |

返回位额外支持 `void`（`v`）。`Promise<T>`（或 `{Promise<T>}`）会被解包，并让 wrapper 走 async。只多出 `null` / `undefined` 的联合（`string | undefined`、`?string`）会先简化。**其它类型（对象、数组、真正的联合、泛型）一律构建期报错**——先 `JSON.stringify` 成字符串再传。

## 纯 JS：靠 JSDoc 给类型

`.js` 里不能写内联注解（bun 直接报 `TS8010: Type annotations can only be used in TypeScript files`），所以扫描器回退到紧贴导出上方的 JSDoc 块：

```js
/**
 * @param {string} s
 * @param {Uint8Array} blob
 * @returns {Promise<string>}
 */
export async function handle(s, blob) { ... }
```

- 内联注解优先于 JSDoc，`.ts` / `.js` 混排时行为可预期。
- 支持 `@param {Type} name`、`@param {Type} [name]`、`@param {Type} [name=default]`、`@returns {Type}` / `@return {Type}`；一行写多个 tag 也行。
- 一个 JSDoc 块只作用于紧邻其下的那个导出；既无注解又无 JSDoc 的导出 → 构建期报错，指出文件、行号和参数名。
- 认识 `@param {?string}`（Closure 可空）与 `@returns {void}`；`{object}` / `{Array}` 不支持。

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

## Linux 生产部署前置（P0）

生产目标仅 Linux（`PR_SET_PDEATHSIG` 防孤儿子进程仅 Linux 生效，`bun-bridge/src/bridge.rs:271-289`）。上线前必须完成以下三项：

1. **按 arena 规划 `/dev/shm` 容量**。默认 arena = `2 × RPC_SHM_SLOT × RPC_SHM_COUNT` = `2 × 128 MiB × 12` ≈ 3 GiB（`bun-bridge/src/bridge.rs:42-43`）；空间不足启动即报 `/dev/shm too small`，槽位耗尽会等待至调用超时（无管道回退、无分片）。每台目标机执行 `mount -o remount,size=4G /dev/shm`，或按「最大 payload × 并发数」设 `RPC_SHM_SLOT` / `RPC_SHM_COUNT`（硬规则 `RPC_SHM_COUNT >= 2 × 并发 + 2`），启动前核验 `/dev/shm` 可用空间。
2. **锁定 Bun 1.5+，在目标架构本机编 AOT**。`target == host` 才启用 `--aot --no-compile-function-source`（39.9 MB、带类型检查）；跨架构自动降级 `--no-aot`（78 MB、启动走 JIT，`bun-bridge-build/src/bun.rs:126-149`）。在构建镜像固定 `BUN_BRIDGE_BUN` / `BUN_BRIDGE_TARGET`，并在目标 Linux 主机上产出子端二进制（CI 使用 Bun 1.5.0）。
3. **接入 stderr 日志告警与子端重启**。库内无内建 metrics/tracing，`RpcErr` 仅含 `message: String`（`bun-bridge/src/rpc.rs:108`）；子端日志必须用 `console.error`（fd2），`console.log` 写协议管道 fd1 会破坏帧（`bun-bridge/src/io_blocking.rs:7-9`）。将 stderr 接入宿主日志与告警，通过 `Bridge::is_alive()`（`bun-bridge/src/bridge.rs:379`）监控并在子端退出后重建 `Bridge`（库不自动重启）。容量与稳定性决策由线上埋点驱动：观测等槽次数、超时率、子端存活率与 `/dev/shm` 使用率。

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
Build::new("src")            // 相对你项目的路径
```

传进去即可。发布前的自查：

```bash
cargo package --list -p bun-bridge        # 只应出现 src/、ts/、Cargo.toml、README
cargo package --list -p bun-bridge-build  # 同上 + ts/ 运行时模板
```

具体黑名单由仓库 Variable `GUARD_PATTERN` 管理，**不写进仓库文件**；CI 会在每次 push 时按它扫一遍。

## 状态

v0.5.2：构建期递归扫描 `.ts` + `.js` 导出（纯 JS 支持 JSDoc 类型），通过 `awaitify` 改写令宿主调用呈同步写法；协议 v6.3（定长帧 + 共享内存 + 方法表协商 + 单向只读全局变量 + 统一超时预算）；Linux 子端在目标机用 Bun 1.5 AOT 编译。端到端示例见 `examples/demo`，性能基线见 `examples/bench`。
