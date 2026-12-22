// 共享内存 arena（Bun 侧）。布局与 rust/src/shm.rs 逐字节一致。
// 每一侧只从自己的 region 分配、只写自己的 region，所以不需要跨进程锁。
import fs, { statfsSync } from "node:fs";
import { dirname } from "node:path";

const HEADER_LEN = 64;
const TRACE_SLOT = !!process.env.RPC_TRACE_SLOT;
const roundUp = (n: number, to: number) => Math.ceil(n / to) * to;
const mb = (n: number) => `${(n / 1024 / 1024).toFixed(0)} MiB`;

export class ShmArena {
  private free: number[];
  private freeSet: Set<number>;

  private constructor(
    private map: Uint8Array,
    public slotSize: number,
    public count: number,
    private ownOff: number,
    private peerOff: number,
  ) {
    this.free = Array.from({ length: count }, (_, i) => i);
    this.freeSet = new Set(this.free);
  }

  /** /dev/shm 可用字节（拿不到就返回 0，跳过检查） */
  static availBytes(path: string): number {
    try {
      const st: any = statfsSync(dirname(path));
      if (!st) return 0;
      return Number(st.bavail) * Number(st.bsize);
    } catch {
      return 0;
    }
  }

  /** 创建方：region A 归自己 */
  static create(path: string, slotSize: number, count: number): ShmArena {
    // tmpfs 写超容量会 SIGBUS，建区前先按可用空间与 u32 偏移上限收敛槽数
    const LIMIT = 0xffff_0000; // 头部偏移字段是 u32，留一点余量
    let n = count;
    const total = (c: number) => roundUp(HEADER_LEN + 2 * slotSize * c, 4096);
    if (total(n) > LIMIT) n = Math.max(1, Math.floor((LIMIT - HEADER_LEN) / (2 * slotSize)));
    const avail = ShmArena.availBytes(path);
    if (avail > 0 && total(n) > avail) {
      const fit = Math.floor(((avail * 0.9) - HEADER_LEN) / (2 * slotSize));
      if (fit < 1) {
        throw new Error(
          `${dirname(path)} 空间不足：1 槽需 ${mb(total(1))}，可用 ${mb(avail)}（去调大 /dev/shm 或调小 RPC_SHM_SLOT）`,
        );
      }
      console.error(`[shm] 可用 ${mb(avail)}：槽数 ${n} → ${fit}`);
      n = fit;
    }
    count = n;
    const size = roundUp(HEADER_LEN + 2 * slotSize * count, 4096);
    const buf = Buffer.alloc(size);
    buf.write("RSHM", 0, "ascii");
    buf.writeUInt32LE(1, 4);
    buf.writeUInt32LE(slotSize, 8);
    buf.writeUInt32LE(count, 12);
    const aOff = HEADER_LEN;
    const aLen = slotSize * count;
    const bOff = aOff + aLen;
    buf.writeUInt32LE(aOff, 16);
    buf.writeUInt32LE(aLen, 20);
    buf.writeUInt32LE(bOff, 24);
    buf.writeUInt32LE(aLen, 28);
    fs.writeFileSync(path, buf);
    const map = (Bun as any).mmap(path, { shared: true }) as Uint8Array;
    return new ShmArena(map, slotSize, count, aOff, bOff);
  }

  /** 加入方：region B 归自己 */
  static open(path: string): ShmArena {
    const hdr = Buffer.alloc(HEADER_LEN);
    const fd = fs.openSync(path, "r+");
    fs.readSync(fd, hdr, 0, HEADER_LEN, 0);
    fs.closeSync(fd);
    if (hdr.toString("ascii", 0, 4) !== "RSHM") throw new Error("bad shm magic");
    const slotSize = hdr.readUInt32LE(8);
    const count = hdr.readUInt32LE(12);
    const aOff = hdr.readUInt32LE(16);
    const bOff = hdr.readUInt32LE(24);
    const map = (Bun as any).mmap(path, { shared: true }) as Uint8Array;
    return new ShmArena(map, slotSize, count, bOff, aOff);
  }

  /** 只占槽不写（等槽时可能重试，避免重复 memcpy）；没空槽/太大 → null */
  /** 本端持有的槽位及其类别：请求(p) / 响应(r)。
   *  两类分开计额：请求打满时仍能发响应，嵌套调用才不会互等。 */
  private held = new Map<number, "req" | "resp">();

  heldCount(cls?: "req" | "resp") {
    if (!cls) return this.held.size;
    let n = 0;
    for (const v of this.held.values()) if (v === cls) n++;
    return n;
  }

  alloc(len: number, cls: "req" | "resp" = "req"): number | null {
    if (len > this.slotSize || this.free.length === 0) return null;
    const slot = this.free.pop()!;
    this.freeSet.delete(slot);
    this.held.set(slot, cls);
    if (TRACE_SLOT) {
      this.trace.set(slot, (this.trace.get(slot) ?? 0) + 1);
      console.error(`[slot] alloc ${slot} len=${len} free=${this.free.length} held=${this.held.size}`);
    }
    return slot;
  }

  /** 调试：谁还没还 */
  outstandingSlots(): any {
    return { trace: [...this.trace.entries()], free: [...this.free], count: this.count };
  }
  private trace = new Map<number, number>();

  /** 把字节写进已占的槽 */
  put(slot: number, bytes: Uint8Array) {
    this.map.set(bytes, this.ownOff + slot * this.slotSize);
  }

  /** 已占槽的写区视图（供 encodeInto 直接写进共享内存，省一次大块拷贝） */
  ownView(slot: number, len: number): Uint8Array {
    const off = this.ownOff + slot * this.slotSize;
    return this.map.subarray(off, off + len);
  }

  allocWrite(bytes: Uint8Array, cls: "req" | "resp" = "req"): [number, number] | null {
    const slot = this.alloc(bytes.length, cls);
    if (slot === null) return null;
    this.put(slot, bytes);
    return [slot, bytes.length];
  }

  view(slot: number, len: number): Uint8Array | null {
    if (slot >= this.count || len > this.slotSize) return null;
    const off = this.peerOff + slot * this.slotSize;
    return this.map.subarray(off, off + len);
  }

  release(slot: number) {
    if (slot >= this.count) return;
    const wasHeld = this.held.delete(slot);
    if (TRACE_SLOT && !wasHeld) {
      console.error(`[slot] RELEASE-NOT-HELD ${slot} free=${this.free.length}`);
    }
    if (this.freeSet.has(slot)) {
      // 幂等：重复归还不入账（否则同一槽位会被发给两个帧）
      if (TRACE_SLOT) console.error(`[slot] DUP-RELEASE ${slot} ignored free=${this.free.length}`);
      return;
    }
    this.freeSet.add(slot);
    if (TRACE_SLOT && this.free.includes(slot)) {
      console.error(`[slot] DOUBLE RELEASE ${slot} free=${this.free.length}`);
    }
    this.free.push(slot);
    if (TRACE_SLOT) {
      this.trace.set(slot, (this.trace.get(slot) ?? 0) - 1);
      console.error(`[slot] release ${slot} free=${this.free.length} held=${this.held.size}`);
    }
  }

  get freeCount() {
    return this.free.length;
  }
}
