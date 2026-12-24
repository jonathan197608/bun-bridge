// Shared-memory arena (Bun side). The layout matches rust/src/shm.rs byte for byte.
// Each side allocates from and writes only its own region, so no cross-process lock is needed.
import fs, { statfsSync } from "node:fs";
import { dirname } from "node:path";

const HEADER_LEN = 64;
const TRACE_SLOT = !!process.env.RPC_TRACE_SLOT;
const C = fs.constants as any;
const NOFOLLOW = C.O_NOFOLLOW ?? 0;
const uid = () => (typeof process.getuid === "function" ? process.getuid() : null);

/** Whether the process that created an existing arena is still alive (EPERM = exists, no permission). */
function pidAlive(pid: number): boolean {
  if (process.platform === "win32") return false;
  try {
    process.kill(pid, 0);
    return true;
  } catch (e: any) {
    return e?.code === "EPERM";
  }
}

/** Close a freshly-created fd and remove its path only if it still names that exact inode. */
function closeAndUnlinkFresh(fd: number, path: string): void {
  let identity: { dev: number; ino: number } | undefined;
  try {
    const st = fs.fstatSync(fd);
    identity = { dev: st.dev, ino: st.ino };
  } catch {}
  try {
    fs.closeSync(fd);
  } finally {
    if (identity) {
      try {
        const st = fs.lstatSync(path);
        if (st.dev === identity.dev && st.ino === identity.ino) fs.unlinkSync(path);
      } catch {}
    }
  }
}

/** Open the arena without following symlinks; reuse only a regular file owned by this uid, with mode 0600. */
function openArena(path: string, size?: number): { fd: number; fresh: boolean } {
  let fd: number;
  try {
    fd = fs.openSync(path, C.O_RDWR | C.O_CREAT | C.O_EXCL | NOFOLLOW, 0o600);
  } catch (e: any) {
    if (e?.code !== "EEXIST" || size === undefined) throw e;
    const st = fs.lstatSync(path);
    const me = uid();
    if (!st.isFile() || (me !== null && st.uid !== me)) {
      throw new Error(`refusing to reuse shm file not owned by this user: ${path}`);
    }
    fd = fs.openSync(path, C.O_RDWR | NOFOLLOW);
    try {
      const fst = fs.fstatSync(fd);
      if (!fst.isFile() || (me !== null && fst.uid !== me)) {
        throw new Error(`refusing to reuse shm file not owned by this user: ${path}`);
      }
      // Offset 32..36 stores the creator pid, written last during initialization. A fixed RPC_SHM
      // path may be reused after a crash, but never while its creator is still alive.
      const hdr = Buffer.alloc(36);
      let got = 0;
      while (got < hdr.length) {
        const n = fs.readSync(fd, hdr, got, hdr.length - got, got);
        if (n === 0) break;
        got += n;
      }
      if (got === hdr.length && hdr.toString("ascii", 0, 4) === "RSHM" && hdr.readUInt32LE(4) === 1) {
        const owner = hdr.readUInt32LE(32);
        if (owner > 0 && pidAlive(owner)) {
          throw new Error(`shm arena at ${path} is in use by pid ${owner}`);
        }
      }
      fs.fchmodSync(fd, 0o600);
      fs.ftruncateSync(fd, size);
      return { fd, fresh: false };
    } catch (e) {
      try { fs.closeSync(fd); } catch {}
      throw e;
    }
  }
  try {
    if (size !== undefined) fs.ftruncateSync(fd, size);
    return { fd, fresh: true };
  } catch (e) {
    try { closeAndUnlinkFresh(fd, path); } catch {}
    throw e;
  }
}
const roundUp = (n: number, to: number) => Math.ceil(n / to) * to;
const mb = (n: number) => `${(n / 1024 / 1024).toFixed(0)} MiB`;
const MAX_SLOT_SIZE = 0xffff_ffff;
const MAX_SLOTS = 1 << 20;

/** Map through the kernel alias of the fd already validated, never by re-opening `path` (TOCTOU). */
function fdAlias(fd: number): string {
  return process.platform === "darwin" || process.platform === "freebsd"
    ? `/dev/fd/${fd}`
    : `/proc/self/fd/${fd}`;
}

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

  /** Free bytes on /dev/shm (0 when unavailable, which skips the check) */
  static availBytes(path: string): number {
    try {
      const st: any = statfsSync(dirname(path) || ".");
      if (!st) return 0;
      return Number(st.bavail) * Number(st.bsize);
    } catch {
      return 0;
    }
  }

  /** Creator side: region A belongs to self */
  static create(path: string, slotSize: number, count: number): ShmArena {
    if (
      !Number.isInteger(slotSize) || slotSize <= 0 || slotSize > MAX_SLOT_SIZE ||
      !Number.isInteger(count) || count <= 0 || count > MAX_SLOTS
    ) {
      throw new Error("slotSize and count must be positive integers within supported range");
    }
    // Writing past tmpfs capacity raises SIGBUS, so clamp the slot count by free space and the u32 offset cap first
    const LIMIT = 0xffff_0000; // header offsets are u32; keep some headroom
    let n = count;
    const total = (c: number) => roundUp(HEADER_LEN + 2 * slotSize * c, 4096);
    if (total(n) > LIMIT) n = Math.max(1, Math.floor((LIMIT - HEADER_LEN) / (2 * slotSize)));
    const avail = ShmArena.availBytes(path);
    if (avail > 0 && total(n) > avail) {
      const fit = Math.floor(((avail * 0.9) - HEADER_LEN) / (2 * slotSize));
      if (fit < 1) {
        throw new Error(
          `${dirname(path)} has too little space: one slot needs ${mb(total(1))}, ${mb(avail)} available (grow /dev/shm or shrink RPC_SHM_SLOT)`,
        );
      }
      console.error(`[shm] ${mb(avail)} available: slot count ${n} -> ${fit}`);
      // Re-apply the u32 offset cap after the avail clamp; otherwise a large avail with a
      // large slotSize can push bOff past 2^32 and truncate hdr.writeUInt32LE / SIGBUS.
      n = Math.min(fit, MAX_SLOTS, Math.max(1, Math.floor((LIMIT - HEADER_LEN) / (2 * slotSize))));
    }
    count = n;
    const size = roundUp(HEADER_LEN + 2 * slotSize * count, 4096);
    if (size > LIMIT) {
      throw new Error(`shm size ${mb(size)} exceeds the u32 offset limit: shrink RPC_SHM_SLOT`);
    }
    // Only the 64-byte header needs writing: openArena already ftruncate'd the file to `size`
    // (sparse, matching Rust). Allocating/writing the full `size` here would double peak memory
    // and fill tmpfs eagerly (3 GiB with the default 128 MiB x 12 settings).
    const hdr = Buffer.alloc(HEADER_LEN);
    hdr.write("RSHM", 0, "ascii");
    hdr.writeUInt32LE(1, 4);
    hdr.writeUInt32LE(slotSize, 8);
    hdr.writeUInt32LE(count, 12);
    const aOff = HEADER_LEN;
    const aLen = slotSize * count;
    const bOff = aOff + aLen;
    hdr.writeUInt32LE(aOff, 16);
    hdr.writeUInt32LE(aLen, 20);
    hdr.writeUInt32LE(bOff, 24);
    hdr.writeUInt32LE(aLen, 28);
    // Written last: an existing arena with a live creator pid must never be reinitialized.
    hdr.writeUInt32LE(process.pid >>> 0, 32);
    const { fd, fresh } = openArena(path, size);
    let map: Uint8Array;
    let initialized = false;
    try {
      fs.writeSync(fd, hdr, 0, hdr.length, 0);
      map = (Bun as any).mmap(fdAlias(fd), { shared: true }) as Uint8Array;
      if (map.byteLength < size) throw new Error("bad shm region layout");
      initialized = true;
    } finally {
      // A failed first initialization must not leave a path that looks like a reusable arena.
      // Never unlink a pre-existing or replaced file: it may belong to another process or contain user data.
      if (!initialized && fresh) closeAndUnlinkFresh(fd, path);
      else fs.closeSync(fd);
    }
    return new ShmArena(map, slotSize, count, aOff, bOff);
  }

  /** Joiner side: region B belongs to self */
  static open(path: string): ShmArena {
    const fd = fs.openSync(path, C.O_RDWR | NOFOLLOW);
    const hdr = Buffer.alloc(HEADER_LEN);
    let got = 0;
    let fileSize = 0;
    try {
      // Joining must apply the same file-identity rules as reuse: a regular file owned by this uid.
      const st = fs.fstatSync(fd);
      const me = uid();
      if (!st.isFile()) throw new Error(`shm path is not a regular file: ${path}`);
      if (me !== null && st.uid !== me) {
        throw new Error(`refusing to open shm file not owned by this user: ${path}`);
      }
      while (got < HEADER_LEN) {
        const n = fs.readSync(fd, hdr, got, HEADER_LEN - got, got);
        if (n === 0) break;
        got += n;
      }
      fileSize = fs.fstatSync(fd).size;
      if (got < HEADER_LEN || hdr.toString("ascii", 0, 4) !== "RSHM") {
        throw new Error("bad shm magic");
      }
      if (hdr.readUInt32LE(4) !== 1) throw new Error("bad shm version");
      const slotSize = hdr.readUInt32LE(8);
      const count = hdr.readUInt32LE(12);
      const aOff = hdr.readUInt32LE(16);
      const aLen = hdr.readUInt32LE(20);
      const bOff = hdr.readUInt32LE(24);
      const bLen = hdr.readUInt32LE(28);
      const expected = slotSize * count;
      if (
        !slotSize || !count || count > MAX_SLOTS ||
        aLen !== expected || bLen !== expected ||
        aOff < HEADER_LEN || aOff + aLen !== bOff ||
        bOff + bLen > fileSize
      ) {
        throw new Error("bad shm region layout");
      }
      const map = (Bun as any).mmap(fdAlias(fd), { shared: true }) as Uint8Array;
      if (map.byteLength < bOff + bLen) throw new Error("bad shm region layout");
      return new ShmArena(map, slotSize, count, bOff, aOff);
    } finally {
      fs.closeSync(fd);
    }
  }

  /** Reserve without writing (retries avoid duplicate memcpy); returns null when no slot is free or the payload is too large */
  /** Slots held locally and their class: request (p) / response (r).
   *  Quotas are separate so a full request quota still allows responses and nested calls cannot deadlock. */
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

  /** Debug: what has not been returned yet */
  outstandingSlots(): any {
    return { trace: [...this.trace.entries()], free: [...this.free], count: this.count };
  }
  private trace = new Map<number, number>();

  /** Copy bytes into an already reserved slot */
  put(slot: number, bytes: Uint8Array) {
    if (!Number.isInteger(slot) || slot < 0 || slot >= this.count || bytes.length > this.slotSize) {
      throw new RangeError("shm put out of bounds");
    }
    this.map.set(bytes, this.ownOff + slot * this.slotSize);
  }

  /** Writable view of a reserved slot (lets encodeInto write straight into shared memory, saving a large copy) */
  ownView(slot: number, len: number): Uint8Array {
    if (
      !Number.isInteger(slot) || slot < 0 || slot >= this.count ||
      !Number.isInteger(len) || len < 0 || len > this.slotSize
    ) {
      throw new RangeError("shm ownView out of bounds");
    }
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
    if (
      !Number.isInteger(slot) || slot < 0 || slot >= this.count ||
      !Number.isInteger(len) || len < 0 || len > this.slotSize
    ) return null;
    const off = this.peerOff + slot * this.slotSize;
    return this.map.subarray(off, off + len);
  }

  release(slot: number) {
    if (!Number.isInteger(slot) || slot < 0 || slot >= this.count) return;
    const wasHeld = this.held.delete(slot);
    if (TRACE_SLOT && !wasHeld) {
      console.error(`[slot] RELEASE-NOT-HELD ${slot} free=${this.free.length}`);
    }
    if (this.freeSet.has(slot)) {
      // Idempotent: double frees do not count (otherwise one slot would be handed to two frames)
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
