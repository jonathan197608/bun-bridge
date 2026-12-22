// 定长二进制协议：全部小端。没有 JSON、没有字符串解析，收发都是指针偏移 + memcpy。
//
//  帧 = len(u32) + body。enc* 产出整帧（含 len）；read* 吃 body（不含 len）。
//  头（16 B，body 起点）：
//    0  kind   u8    1=REQ 2=RES 3=NOTI 4=ACK
//    1  nargs  u8    仅 REQ/NOTI
//    2  mi     u16   方法下标
//    4  id     u32   调用号（父奇子偶），ACK=0
//    8  rkind  u8    仅 RES：0=none 1=s 2=j 3=b 4=err
//    9..12 保留（0）
//
//  REQ/NOTI 体：vals[8×nargs] 紧接头部，types[nargs] 在帧尾
//  RES    体：slot u32 | len u32 | mlen u16 | pad u16 | msg[mlen]
//  ACK    体：n u32 | slot u32 × n
//  HI     体：count u16 | count × (nlen u8|name|plen u8|params|rlen u8|ret)   ← 启动时交换本端方法表
export const KIND = { REQ: 1, RES: 2, NOTI: 3, ACK: 4, HI: 5 } as const;
export const RT = { NONE: 0, S: 1, J: 2, B: 3, ERR: 4 } as const;
export const AT = { S: 0, Y: 1, N: 2, B: 3, Z: 4 } as const;
export const HEAD = 16;
/** 错误消息上限（UTF-8 字节）：超了自动截断并按字符边界收尾，防止业务把大字符串塞进 message */
export const ERR_MSG_MAX = 512;

/** 截断到 ≤ ERR_MSG_MAX 字节，末尾补 "…"；沿 UTF-8 字符边界回退，不会切出坏字节 */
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

/** 解析 body（已去掉 4 B 长度前缀）的定长头 */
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

/** REQ / NOTI：vals 由调用方按 types 写好（数字 setFloat64，描述符 setUint32） */
export function encCall(
  kind: number,
  mi: number,
  id: number,
  types: Uint8Array,
  vals: Uint8Array,
): Uint8Array {
  const n = types.length;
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

/** RES：一个值（槽下标）或一个错误（只有内联消息） */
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

/** ACK：归还槽位，不需要接收方占槽 */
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

export function readRes(b: Uint8Array) {
  const dv = new DataView(b.buffer, b.byteOffset, b.byteLength);
  const base = HEAD;
  const mlen = dv.getUint16(base + 8, true);
  return {
    rkind: b[8], // 头里的 rkind
    slot: dv.getUint32(base, true),
    len: dv.getUint32(base + 4, true),
    msg: mlen ? new TextDecoder().decode(new Uint8Array(b.buffer, b.byteOffset + base + 12, mlen)) : "",
  };
}

export function readAck(b: Uint8Array): Uint32Array {
  const dv = new DataView(b.buffer, b.byteOffset, b.byteLength);
  const n = dv.getUint32(HEAD, true);
  const arr = new Uint32Array(n);
  for (let i = 0; i < n; i++) arr[i] = dv.getUint32(HEAD + 4 + 4 * i, true);
  return arr;
}

/** 本端方法表的一项：名字 + 参数签名 + 返回签名（签名只用于启动期一致性校验） */
export interface SigEntry {
  name: string;
  /** 每个字符一个参数类型：s 字符串 / y 字节 / n 数字 / b 布尔 / z null；空串 = 无参 */
  params: string;
  /** s 字符串 / j JSON 值 / b 裸字节 / v 空（null） */
  ret: string;
}

/** HI：把本端方法表整个发过去（名字都很短，直接内联，不走 arena） */
export function encHi(entries: SigEntry[]): Uint8Array {
  const enc = new TextEncoder();
  const parts: Uint8Array[] = [];
  let total = 4 + HEAD + 2;
  for (const e of entries) {
    const n = enc.encode(e.name);
    const p = enc.encode(e.params);
    const r = enc.encode(e.ret);
    // 长度字段 u16：方法名可能带中文目录名，UTF-8 下 3 字节/字，u8 会静默截断
    const item = new Uint8Array(6 + n.length + p.length + r.length);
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
  const out = new Uint8Array(total);
  const dv = new DataView(out.buffer);
  dv.setUint32(0, total - 4, true);
  out[4] = KIND.HI;
  dv.setUint16(4 + HEAD, entries.length, true);
  let o = 4 + HEAD + 2;
  for (const part of parts) {
    out.set(part, o);
    o += part.length;
  }
  return out;
}

export function readHi(body: Uint8Array): SigEntry[] {
  const dv = new DataView(body.buffer, body.byteOffset, body.byteLength);
  const n = dv.getUint16(HEAD, true);
  const dec = new TextDecoder();
  const out: SigEntry[] = [];
  let o = HEAD + 2;
  for (let i = 0; i < n; i++) {
    const nl = dv.getUint16(o, true);
    o += 2;
    const name = dec.decode(body.subarray(o, o + nl));
    o += nl;
    const pl = dv.getUint16(o, true);
    o += 2;
    const params = dec.decode(body.subarray(o, o + pl));
    o += pl;
    const rl = dv.getUint16(o, true);
    o += 2;
    const ret = dec.decode(body.subarray(o, o + rl));
    o += rl;
    out.push({ name, params, ret });
  }
  return out;
}

/** 流式解帧：喂 chunk，回调一整帧 body（已去掉 4 字节长度前缀） */
export function makeDecoder(onFrame: (body: Uint8Array) => void) {
  let buf = new Uint8Array(0);
  return (chunk: Uint8Array) => {
    if (buf.length === 0) {
      buf = chunk.slice(); // 拷一份，别持有上游池化 buffer
    } else {
      const next = new Uint8Array(buf.length + chunk.length);
      next.set(buf, 0);
      next.set(chunk, buf.length);
      buf = next;
    }
    let off = 0;
    for (;;) {
      if (buf.length - off < 4 + HEAD) break;
      const dv = new DataView(buf.buffer, buf.byteOffset + off);
      const n = dv.getUint32(0, true);
      if (n > 64 * 1024 * 1024) throw new Error(`frame too large: ${n}`);
      if (buf.length - off - 4 < n) break;
      onFrame(buf.subarray(off + 4, off + 4 + n));
      off += 4 + n;
    }
    if (off > 0) buf = buf.slice(off);
  };
}
