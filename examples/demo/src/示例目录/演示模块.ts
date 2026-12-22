// Verification only: CJK directory name, file name and exported function names
export function 求和(a: number, b: number): number {
  return a + b;
}

export function 打招呼(名字: string): string {
  return `你好，${名字}`;
}

export async function 延迟回显(s: string, ms: number): Promise<string> {
  await new Promise((r) => setTimeout(r, ms));
  return s;
}

export function 原样字节(b: Uint8Array): Uint8Array {
  return b;
}
