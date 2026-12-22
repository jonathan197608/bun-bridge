// 第二个业务模块：用来验证 `src/**/*.ts` 能同时把多个文件收进同一张方法表。
// 方法名必须全局唯一（父子两侧也一样），撞名在构建期就报 duplicate method。

export function reverse(s: string): string {
  return [...s].reverse().join("");
}
