// Plain JavaScript module: bridged exactly like the TS ones, with the signature taken from JSDoc.
// Inline annotations are impossible in .js (bun rejects them with TS8010), so JSDoc is the only source.

/**
 * Uppercase a string and add a bang.
 * @param {string} s
 * @returns {string}
 */
export function shout(s) {
  return s.toUpperCase() + "!";
}

/**
 * Sum a list. Numbers only, so the JSDoc types map straight onto the wire kinds.
 * @param {number} a
 * @param {number} b
 * @returns {number}
 */
export function sum(a, b) {
  return a + b;
}
