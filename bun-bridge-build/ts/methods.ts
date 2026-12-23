// Local method table: **it only declares what this side implements**; the two sides may differ.
// At startup both sides exchange it in one HI frame (name + param sig + return sig), then each takes the union
// and numbers it lexicographically by name; the wire only carries the mi index.
//
// Signatures are used only for startup consistency checks and documentation:
//   params: one char per argument - s string / y bytes / n number / b bool / z null (empty = no args)
//   ret:    s string / j JSON value / b raw bytes / v void (null)
export interface SigEntry {
  name: string;
  params: string;
  ret: string;
}

/** Union numbering: identical tables yield identical mi values (JS UTF-16 sort matches Rust's cmp_js_str) */
export function buildIndex(
  a: SigEntry[],
  b: SigEntry[],
): { table: string[]; idx: Map<string, number> } {
  const names = new Set<string>();
  for (const e of a) names.add(e.name);
  for (const e of b) names.add(e.name);
  // `mi` is u16; match Rust build_index by truncating instead of wrapping into index 0.
  const table = [...names].sort().slice(0, 0xffff);
  const idx = new Map<string, number>();
  table.forEach((n, i) => idx.set(n, i));
  return { table, idx };
}
