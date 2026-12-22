// 示例业务模块：只有 export 的函数会被桥接到子端。
// 契约：参数与返回值必须是 5 种标量之一（string / number / boolean / null / Uint8Array），
// 其余先 JSON.stringify 成字符串。

export function add(a: number, b: number): number {
  return a + b;
}

export async function upper(s: string): Promise<string> {
  return s.toUpperCase();
}

export function echoBig(s: string): string {
  return s;
}

// 全类型参数：s y n b z 各一个
export function mix(s: string, blob: Uint8Array, n: number, b: boolean, z: null): unknown {
  return { s, ylen: blob.length, n, b, znull: z === null };
}

// 字节回程（RT_B）：不经 JSON，大小只受 shm 槽位约束
export function bytes(b: Uint8Array): Uint8Array {
  return b;
}

export async function slow(ms: number): Promise<void> {
  await Bun.sleep(ms);
}

export function fail(): void {
  throw new Error("intentional failure");
}

// 回调父端：子端拿到的端点在 globalThis.__bunBridge
export async function callParent(who: string): Promise<string> {
  const ep = (globalThis as any).__bunBridge;
  const r = await ep.call("log", [`hello from child, ${who}`]);
  return typeof r === "string" ? r : JSON.stringify(r);
}
