// Second business module: proves `src/**/*.ts` folds several files into one method table.
// Method names must be globally unique (across sides too); a clash fails the build with duplicate method.

export function reverse(s: string): string {
  return [...s].reverse().join("");
}
