import { trim } from "./util/format";

// Example business module: only exported functions are bridged to the child.
// Contract: arguments and return values are one of the five scalars (string / number / boolean / null / Uint8Array);
// stringify anything else first.

export function add(a: number, b: number): number {
  return a + b;
}

export async function upper(s: string): Promise<string> {
  return trim(s).toUpperCase();
}

export function echoBig(s: string): string {
  return s;
}

// One argument per scalar kind: s y n b z
export function mix(s: string, blob: Uint8Array, n: number, b: boolean, z: null): unknown {
  return { s, ylen: blob.length, n, b, znull: z === null };
}

// Bytes on the way back (RT_B): no JSON involved; size is bounded by the shm slot only
export function bytes(b: Uint8Array): Uint8Array {
  return b;
}

export async function slow(ms: number): Promise<void> {
  await Bun.sleep(ms);
}

export function fail(): void {
  throw new Error("intentional failure");
}

// Call back into the parent: the child's endpoint lives at globalThis.__bunBridge
export async function callParent(who: string): Promise<string> {
  const ep = (globalThis as any).__bunBridge;
  const r = await ep.call("log", [`hello from child, ${who}`]);
  return typeof r === "string" ? r : JSON.stringify(r);
}

// A bare call that is neither a JS/Bun built-in nor declared in this repo: the scanner classifies
// it as host-implemented, and the generated entry routes it over the bridge via a globalThis shim.
// Call it inside a function (the shim is installed after module evaluation).
declare const hostLog: (msg: string) => Promise<string>;

export async function askHost(msg: string): Promise<string> {
  return await hostLog(msg);
}

// Written as if the host call were synchronous: the build inserts async/await for the boundary
export function askHostSync(msg: string): string {
  const r = hostLog(msg);
  return String(r);
}

// Read-only global pushed one-way by the parent during HI and installed as a non-writable
// property on globalThis in the child. `declare` is a type-only declaration (no runtime binding).
declare const DEMO_CONFIG: { mode: string; retries: number };

export function readConfig(): string {
  return `${DEMO_CONFIG.mode}:${DEMO_CONFIG.retries}`;
}
