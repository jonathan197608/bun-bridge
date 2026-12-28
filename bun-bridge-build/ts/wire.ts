// Fixed-length binary protocol, all little-endian. No JSON, no string parsing: just pointer offsets and memcpy.
//
//  frame = len(u32) + body. enc* produce a whole frame (len included); read* take the body (len excluded).
//  Header (16 B at the start of the body):
//    0  kind   u8    1=REQ 2=RES 3=NOTI 4=ACK
//    1  nargs  u8    REQ/NOTI only
//    2  mi     u16   method index
//    4  id     u32   call id (parent odd, child even); ACK uses 0
//    8  rkind  u8    RES only: 0=none 1=s 2=j 3=b 4=err
//    9       flags HI only: bit 0 = HI_FLAG_GLOBALS (read-only globals appended below)
//    10..15 reserved (0)
//
//  REQ/NOTI body: vals[8*nargs] right after the header, types[nargs] at the end of the frame
//  RES    body: slot u32 | len u32 | mlen u16 | pad u16 | msg[mlen]
//  ACK    body: n u32 | slot u32 * n
//  HI     body: count u16 | count * (nlen u16|name|plen u16|params|rlen u16|ret)
//               [if HI_FLAG_GLOBALS] gcount u16 | gcount * (nlen u16|name|ro u8|vlen u32|json)
//  Globals are strictly parent -> child (one-way), and `ro` must be 1.
export const KIND = { REQ: 1, RES: 2, NOTI: 3, ACK: 4, HI: 5 } as const;
export const RT = { NONE: 0, S: 1, J: 2, B: 3, ERR: 4 } as const;
export const AT = { S: 0, Y: 1, N: 2, B: 3, Z: 4 } as const;
export const HEAD = 16;
export const HI_FLAG_GLOBALS = 0x01;
export const GLOBAL_RO = 1;
/** Sentinel in `globalWrites` for an unresolvable dynamic `globalThis[key]` write */
export const GLOBAL_WRITE_ANY = "*";
export const MAX_GLOBALS = 1024;
export const MAX_GLOBAL_NAME = 256;
export const MAX_GLOBAL_VALUE = 1 << 20;
export const MAX_GLOBALS_TOTAL = 4 << 20;
/** Max frame body (excluding the 4-byte length prefix); matches Rust's MAX_FRAME_BODY */
export const MAX_FRAME_BODY = 64 << 20;
/** Error message cap (UTF-8 bytes); longer text is truncated on a char boundary so a stray payload cannot bloat it */
export const ERR_MSG_MAX = 512;

/** Truncate to <= ERR_MSG_MAX bytes, appending "..."; backs off along UTF-8 boundaries so no bad bytes appear */
export function cutMsg(s: string): Uint8Array {
  const b = new TextEncoder().encode(s);
  if (b.length <= ERR_MSG_MAX) return b;
  let cut = ERR_MSG_MAX - 3;
  while (cut > 0 && (b[cut] & 0xc0) === 0x80) cut--;
  const out = new Uint8Array(cut + 3);
  out.set(b.subarray(0, cut), 0);
  out.set([0xe2, 0x80, 0xa6], cut); // "…"
  return out;
}

export interface Hdr {
  len: number;
  kind: number;
  nargs: number;
  mi: number;
  id: number;
  rkind: number;
}

/** Parse the fixed header of a body (4-byte length prefix already stripped) */
export function readHdr(b: Uint8Array): Hdr {
  const dv = new DataView(b.buffer, b.byteOffset, b.byteLength);
  return {
    len: b.byteLength,
    kind: b[0],
    nargs: b[1],
    mi: dv.getUint16(2, true),
    id: dv.getUint32(4, true),
    rkind: b[8],
  };
}

/** REQ / NOTI: the caller fills vals per types (numbers via setFloat64, descriptors via setUint32) */
export function encCall(
  kind: number,
  mi: number,
  id: number,
  types: Uint8Array,
  vals: Uint8Array,
): Uint8Array {
  const n = types.length;
  if (n > 255) throw new Error(`too many arguments (${n}, max 255)`);
  if (vals.length !== 8 * n) throw new Error(`vals length ${vals.length} != 8 * nargs ${n}`);
  const out = new Uint8Array(4 + HEAD + vals.length + n);
  const dv = new DataView(out.buffer);
  dv.setUint32(0, out.length - 4, true);
  out[4] = kind;
  out[5] = n;
  dv.setUint16(6, mi, true);
  dv.setUint32(8, id, true);
  out.set(vals, 4 + HEAD);
  out.set(types, 4 + HEAD + vals.length);
  return out;
}

/** RES: one value (slot index) or one error (inline message only) */
export function encRes(
  id: number,
  rkind: number,
  slot = 0,
  len = 0,
  msg = "",
): Uint8Array {
  const mb = msg ? cutMsg(msg) : new Uint8Array(0);
  const mlen = Math.min(mb.length, 0xffff);
  const out = new Uint8Array(4 + HEAD + 12 + mlen);
  const dv = new DataView(out.buffer);
  dv.setUint32(0, out.length - 4, true);
  out[4] = KIND.RES;
  dv.setUint32(8, id, true);
  out[12] = rkind;
  const base = 4 + HEAD;
  dv.setUint32(base, slot, true);
  dv.setUint32(base + 4, len, true);
  dv.setUint16(base + 8, mlen, true);
  if (mlen) out.set(mb.subarray(0, mlen), base + 12);
  return out;
}

/** ACK: return slots; the receiver reserves nothing */
export function encAck(slots: number[]): Uint8Array {
  const out = new Uint8Array(4 + HEAD + 4 + 4 * slots.length);
  const dv = new DataView(out.buffer);
  dv.setUint32(0, out.length - 4, true);
  out[4] = KIND.ACK;
  dv.setUint32(4 + HEAD, slots.length, true);
  for (let i = 0; i < slots.length; i++) {
    dv.setUint32(4 + HEAD + 4 + 4 * i, slots[i], true);
  }
  return out;
}

/** Parse a RES body; returns null on a truncated or trailing-byte frame (matching Rust's parse_res). */
export function readRes(b: Uint8Array) {
  const base = HEAD;
  if (b.byteLength < base + 12) return null;
  const dv = new DataView(b.buffer, b.byteOffset, b.byteLength);
  const mlen = dv.getUint16(base + 8, true);
  // Like REQ/NOTI/HI, a RES frame must be exact: trailing bytes signal a malformed or forged frame.
  if (b.byteLength !== base + 12 + mlen) return null;
  return {
    rkind: b[8], // rkind from the header
    slot: dv.getUint32(base, true),
    len: dv.getUint32(base + 4, true),
    msg: mlen ? new TextDecoder().decode(new Uint8Array(b.buffer, b.byteOffset + base + 12, mlen)) : "",
  };
}

/** Parse an ACK body; returns null on a truncated or trailing-byte frame (matching Rust's parse_ack). */
export function readAck(b: Uint8Array): Uint32Array | null {
  if (b.byteLength < HEAD + 4) return null;
  const dv = new DataView(b.buffer, b.byteOffset, b.byteLength);
  const n = dv.getUint32(HEAD, true);
  if (b.byteLength !== HEAD + 4 + n * 4) return null;
  const arr = new Uint32Array(n);
  for (let i = 0; i < n; i++) arr[i] = dv.getUint32(HEAD + 4 + 4 * i, true);
  return arr;
}

/** One entry of the local method table: name + param sig + return sig (signatures only serve startup checks) */
export interface SigEntry {
  name: string;
  /** One char per argument: s string / y bytes / n number / b bool / z null; empty = no args */
  params: string;
  /** s string / j JSON value / b raw bytes / v void (null) */
  ret: string;
}

const sigEnc = new TextEncoder();
const sigDec = new TextDecoder("utf-8", { fatal: true });
/** Validate a method-table entry both before sending HI and after receiving it. */
export function validSigEntry(e: SigEntry): boolean {
  let bytes: Uint8Array;
  try {
    bytes = sigEnc.encode(e.name);
    // Rust strings cannot contain lone surrogates; reject them instead of sending U+FFFD
    // and negotiating a different method name on the two sides.
    if (sigDec.decode(bytes) !== e.name) return false;
  } catch {
    return false;
  }
  const n = bytes.length;
  return (
    n > 0 && n <= 4096 &&
    e.params.length <= 4096 && /^[synbz]*$/.test(e.params) &&
    e.ret.length === 1 && /^[sjbv]$/.test(e.ret)
  );
}

/** One read-only global variable pushed by the parent during HI negotiation. */
export interface ReadonlyGlobal {
  name: string;
  /** Must be GLOBAL_RO; carried explicitly so the child can verify it on the wire. */
  ro: number;
  value: any;
}

export interface HiPayload {
  entries: SigEntry[];
  globals: ReadonlyGlobal[];
}

const GLOBAL_NAME_RE = /^[A-Za-z_$][A-Za-z0-9_$]*$/;
export function validGlobalName(name: string): boolean {
  return (
    name.length > 0 &&
    name.length <= MAX_GLOBAL_NAME &&
    name !== "__proto__" &&
    name !== "prototype" &&
    name !== "constructor" &&
    name !== "globalThis" &&
    GLOBAL_NAME_RE.test(name)
  );
}

function assertFiniteJson(v: any): void {
  // Iterative: a peer can send a deeply nested (but size-bounded) JSON value, and recursive
  // traversal would overflow the JS stack instead of failing the handshake cleanly.
  const stack = [v];
  while (stack.length) {
    const value = stack.pop();
    if (typeof value === "number") {
      if (!Number.isFinite(value)) throw new Error("non-finite number in readonly global");
    } else if (Array.isArray(value)) {
      for (const x of value) stack.push(x);
    } else if (value && typeof value === "object") {
      for (const k of Object.keys(value)) stack.push(value[k]);
    }
  }
}

/** HI: ship the whole local method table plus optional parent -> child read-only globals. */
export function encHi(entries: SigEntry[], globals: ReadonlyGlobal[] = []): Uint8Array {
  if (entries.length > 65535) throw new Error(`too many methods for HI (${entries.length}, max 65535)`);
  if (globals.length > MAX_GLOBALS) throw new Error(`too many readonly globals for HI (max ${MAX_GLOBALS})`);
  const enc = new TextEncoder();
  const parts: Uint8Array[] = [];
  const gparts: Uint8Array[] = [];
  const entryNames = new Set<string>();
  let total = 4 + HEAD + 2;
  for (const e of entries) {
    if (!validSigEntry(e)) throw new Error(`invalid HI method entry: ${e.name}`);
    if (entryNames.has(e.name)) throw new Error(`duplicate method in HI: ${e.name}`);
    entryNames.add(e.name);
    const n = enc.encode(e.name);
    const p = enc.encode(e.params);
    const r = enc.encode(e.ret);
    if (n.length > 65535 || p.length > 65535 || r.length > 65535) {
      throw new Error(`HI field too long (max 65535 bytes): ${e.name}`);
    }
    // Length field is u16: CJK path names cost 3 bytes per char in UTF-8, which a u8 would silently truncate
    const item = new Uint8Array(6 + n.length + p.length + r.length);
    // Bound the frame as it grows, matching Rust's build_hi_with_globals (no ~800 MiB allocation before failing).
    if (total + item.length > MAX_FRAME_BODY) {
      throw new Error(`HI frame too large (max ${MAX_FRAME_BODY} bytes)`);
    }
    const iv = new DataView(item.buffer);
    iv.setUint16(0, n.length, true);
    item.set(n, 2);
    iv.setUint16(2 + n.length, p.length, true);
    item.set(p, 4 + n.length);
    iv.setUint16(4 + n.length + p.length, r.length, true);
    item.set(r, 6 + n.length + p.length);
    parts.push(item);
    total += item.length;
  }
  let gtotal = 0;
  const globalNames = new Set<string>();
  for (const g of globals) {
    if (globalNames.has(g.name)) throw new Error(`duplicate readonly global: \`${g.name}\``);
    globalNames.add(g.name);
    if (g.ro !== GLOBAL_RO) throw new Error(`readonly global \`${g.name}\` must set ro=1`);
    if (!validGlobalName(g.name)) throw new Error(`invalid readonly global name: \`${g.name}\``);
    const n = enc.encode(g.name);
    const nlen = n.length;
    assertFiniteJson(g.value);
    const json = JSON.stringify(g.value);
    if (json === undefined) throw new Error(`non-serializable readonly global: \`${g.name}\``);
    const v = enc.encode(json);
    if (v.length > MAX_GLOBAL_VALUE) {
      throw new Error(`readonly global \`${g.name}\` value too large (${v.length} > ${MAX_GLOBAL_VALUE} bytes)`);
    }
    gtotal += v.length;
    if (gtotal > MAX_GLOBALS_TOTAL) throw new Error(`readonly globals total exceeds ${MAX_GLOBALS_TOTAL} bytes`);
    const item = new Uint8Array(2 + nlen + 1 + 4 + v.length);
    const iv = new DataView(item.buffer);
    iv.setUint16(0, nlen, true);
    item.set(n, 2);
    item[2 + nlen] = g.ro;
    iv.setUint32(3 + nlen, v.length, true);
    item.set(v, 7 + nlen);
    gparts.push(item);
    total += item.length;
  }
  if (globals.length) total += 2;
  if (total - 4 > MAX_FRAME_BODY) throw new Error(`HI frame too large (max ${MAX_FRAME_BODY} bytes)`);
  const out = new Uint8Array(total);
  const dv = new DataView(out.buffer);
  dv.setUint32(0, total - 4, true);
  out[4] = KIND.HI;
  if (globals.length) out[4 + 9] = HI_FLAG_GLOBALS;
  dv.setUint16(4 + HEAD, entries.length, true);
  let o = 4 + HEAD + 2;
  for (const part of parts) {
    out.set(part, o);
    o += part.length;
  }
  if (globals.length) {
    dv.setUint16(o, globals.length, true);
    o += 2;
    for (const part of gparts) {
      out.set(part, o);
      o += part.length;
    }
  }
  return out;
}

/** Parse a HI body; throws on unknown flags, truncation, invalid UTF-8/JSON or non-readonly globals.
 *  `allowGlobals=false` enforces the one-way parent -> child rule on the parent side (matching Rust's parse_hi). */
export function readHi(body: Uint8Array, allowGlobals = true): HiPayload {
  if (body.byteLength < HEAD + 2) throw new Error("truncated hi frame");
  const dv = new DataView(body.buffer, body.byteOffset, body.byteLength);
  const flags = body[9];
  if (flags & ~HI_FLAG_GLOBALS) throw new Error("unknown hi flags");
  const hasGlobals = (flags & HI_FLAG_GLOBALS) !== 0;
  if (hasGlobals && !allowGlobals) throw new Error("peer HI must not push globals to parent");
  const n = dv.getUint16(HEAD, true);
  const dec = new TextDecoder("utf-8", { fatal: true });
  const entries: SigEntry[] = [];
  const globals: ReadonlyGlobal[] = [];
  const entryNames = new Set<string>();
  let o = HEAD + 2;
  const take = (): string => {
    if (o + 2 > body.byteLength) throw new Error("truncated hi frame");
    const len = dv.getUint16(o, true);
    o += 2;
    if (o + len > body.byteLength) throw new Error("truncated hi frame");
    const s = dec.decode(body.subarray(o, o + len));
    o += len;
    return s;
  };
  for (let i = 0; i < n; i++) {
    const entry = { name: take(), params: take(), ret: take() };
    if (!validSigEntry(entry)) throw new Error(`invalid method entry: ${entry.name}`);
    if (entryNames.has(entry.name)) throw new Error(`duplicate method in HI: ${entry.name}`);
    entryNames.add(entry.name);
    entries.push(entry);
  }
  if (hasGlobals) {
    if (o + 2 > body.byteLength) throw new Error("truncated hi frame");
    const gn = dv.getUint16(o, true);
    o += 2;
    if (gn > MAX_GLOBALS) throw new Error("too many readonly globals for HI");
    let gtotal = 0;
    const globalNames = new Set<string>();
    for (let i = 0; i < gn; i++) {
      const name = take();
      if (!validGlobalName(name)) throw new Error(`invalid readonly global name: \`${name}\``);
      if (globalNames.has(name)) throw new Error(`duplicate readonly global: \`${name}\``);
      globalNames.add(name);
      if (o + 1 + 4 > body.byteLength) throw new Error("truncated hi frame");
      const ro = body[o++];
      if (ro !== GLOBAL_RO) throw new Error(`readonly global \`${name}\` is not marked read-only`);
      const vlen = dv.getUint32(o, true);
      o += 4;
      if (vlen > MAX_GLOBAL_VALUE) throw new Error(`readonly global \`${name}\` value too large`);
      if (o + vlen > body.byteLength) throw new Error("truncated hi frame");
      gtotal += vlen;
      if (gtotal > MAX_GLOBALS_TOTAL) throw new Error("readonly globals total too large");
      let value: any;
      try {
        value = JSON.parse(dec.decode(body.subarray(o, o + vlen)));
      } catch {
        throw new Error(`invalid JSON in readonly global \`${name}\``);
      }
      assertFiniteJson(value);
      o += vlen;
      globals.push({ name, ro, value });
    }
  }
  if (o !== body.byteLength) throw new Error("trailing bytes in hi frame");
  return { entries, globals };
}

/** Streaming frame decoder: feed chunks, get whole-frame bodies (4-byte length prefix stripped).
 *  Uses a growable ring-like buffer (amortized linear, never O(n^2) on fragmented frames) and
 *  hands each completed frame an independent copy so zero-copy `AT.Y` views survive later frames. */
export function makeDecoder(onFrame: (body: Uint8Array) => void) {
  let buf = new Uint8Array(0);
  let start = 0;
  let end = 0;
  return (chunk: Uint8Array) => {
    const needed = end - start + chunk.length;
    if (needed > buf.length - start) {
      // Compact pending bytes first; only reallocate when compaction is not enough.
      if (start > 0) {
        buf.copyWithin(0, start, end);
        end -= start;
        start = 0;
      }
      if (needed > buf.length) {
        const cap = Math.max(4096, buf.length * 2, needed);
        const next = new Uint8Array(cap);
        next.set(buf.subarray(0, end), 0);
        buf = next;
      }
    }
    buf.set(chunk, end); // copy, never retain a pooled upstream buffer
    end += chunk.length;
    for (;;) {
      // Validate the 4-byte length as soon as it exists, instead of buffering until 4+HEAD bytes
      // arrive: a truncated/invalid length prefix must fail closed immediately (matching Rust).
      if (end - start < 4) break;
      const dv = new DataView(buf.buffer, buf.byteOffset + start, 4);
      const n = dv.getUint32(0, true);
      if (n < HEAD || n > MAX_FRAME_BODY) throw new Error(`bad frame length: ${n}`);
      if (end - start - 4 < n) break;
      // Independent copy: the handler may keep views into `body` (e.g. zero-copy byte args)
      // across later chunks, while the decoder reuses `buf` for subsequent frames.
      const body = buf.slice(start + 4, start + 4 + n);
      start += 4 + n;
      onFrame(body);
    }
    if (start === end) {
      start = 0;
      end = 0;
    } else if (start > 0) {
      buf.copyWithin(0, start, end);
      end -= start;
      start = 0;
    }
  };
}
