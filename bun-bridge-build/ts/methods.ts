// 本端方法表：**只声明本端实现了什么**，两侧允许不同。
// 启动时用 HI 帧交换（名字 + 参数签名 + 返回签名），双方各自取并集按名字字典序编号，
// 之后线上只传下标 mi。协议层不认识任何具体方法名。
//
// 签名只用于启动期一致性校验与文档：
//   params 每个字符一个参数类型：s 字符串 / y 字节 / n 数字 / b 布尔 / z null（空串 = 无参）
//   ret    s 字符串 / j JSON 值 / b 裸字节 / v 空（null）
export interface SigEntry {
  name: string;
  params: string;
  ret: string;
}

/** 并集编号：两侧拿到同一组表就算出同一份 mi（名字限定 ASCII，JS 与 Rust 排序一致） */
export function buildIndex(
  a: SigEntry[],
  b: SigEntry[],
): { table: string[]; idx: Map<string, number> } {
  const names = new Set<string>();
  for (const e of a) names.add(e.name);
  for (const e of b) names.add(e.name);
  const table = [...names].sort();
  const idx = new Map<string, number>();
  table.forEach((n, i) => idx.set(n, i));
  return { table, idx };
}
