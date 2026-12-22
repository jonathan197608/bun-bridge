// Helper module: `trim` is imported by api.ts, so it is an internal export and never bridged.
// It still has to declare its types, or the build fails on an untyped export.

/** @param {string} s @returns {string} */
export function trim(s) {
  return s.trim();
}
