// 双向 RPC 端点：同一侧既能「发请求」也能「被请求」。协议层不认识任何具体方法名。
// v6 约定：
//   · 启动时双方各发一帧 HI（名字 + 参数签名 + 返回签名），取并集按名字字典序编号 → mi。
//   · 之后线上只传 mi；业务只写方法名，查表在端点内部完成。
//   · 注册用 register(name, params, ret, fn)，调用用 call(name, p)。
//   · 参数恒为「位置化数组」，元素只有标量；字符串 / 字节一律外置到共享内存，
//     数组里对应位置放的是描述符下标，类型由掩码 t 标出（s=字符串 y=字节 n=数字 b=布尔 z=null）。
//   · 参数含结构值（对象/数组）时整条内联、不带掩码，p 回到真值数组。
//   · 响应恒为 1 个 blob：{"i":k,"rs":0} / {"i":k,"rj":0} / {"i":k,"rb":0}，返回值不进信封。
//   · 槽位归还用裸 ack 帧 {"f":[..]} 立刻发；空闲时也可捎带在下一条出向帧的 f 里。
import {
  AT,
  HEAD,
  KIND,
  RT,
  encAck,
  encCall,
  encHi,
  encRes,
  makeDecoder,
  readAck,
  readHdr,
  readHi,
  readRes,
  type SigEntry,
} from "./wire";
import type { ShmArena } from "./shm";
import { buildIndex } from "./methods";

/** 显式标记「这段是要走零拷贝的裸字节」 */
export class RawBytes {
  constructor(public bytes: Uint8Array) {}
}
export const raw = (b: Uint8Array) => new RawBytes(b);

/** 帧长上限（只作防御；正常帧 < 200 B）。原来放在 protocol.ts，v6 起只剩这一个用途 */
export const MAX_FRAME = 64 << 20;

const enc2 = new TextEncoder();
const dec2 = new TextDecoder();

export type Handler = (params: any, ctx: RpcEndpoint) => unknown | Promise<unknown>;
export type Handlers = Record<string, Handler>;

export interface Sink {
  /** Bun 的 FileSink.write 可能返回 Promise：await 它才有背压 */
  write(b: Uint8Array): number | Promise<number> | void;
  /** 只有带用户态缓冲的 sink 需要（如 proc.stdin）；Bun.stdout 没有 flush */
  flush?(): number | Promise<number>;
}

/** 错误只有 message：线上 ERR 帧也只带文本，没有错误码 */
export class RpcError extends Error {
  constructor(message: string) {
    super(message);
    this.name = "RpcError";
  }
}

const isThenable = (x: any): x is Promise<any> => x && typeof x.then === "function";

export interface RpcOptions {
  name?: string;
  defaultTimeoutMs?: number;
  shm?: ShmArena | null;
  /** id 起点：父端 1（奇数）、子端 2（偶数），之后各自 +2 —— 看 id 就知道谁发起的 */
  idStart?: number;
  /** 槽位满时发送方最多等多久（毫秒），超时才报错 */
  slotWaitMs?: number;
  /** 请求侧给响应预留的槽位数（默认 2） */
  slotReserve?: number;
}

export class RpcEndpoint {
  private pending = new Map<
    number,
    { res: (v: any) => void; rej: (e: any) => void; timer: any; method: string }
  >();
  private nextId: number;
  private queue: Uint8Array[] = [];
  private draining = false;
  private closed = false;
  private inflight = 0;
  /** 已发出、尚未拿到响应的请求数：每个在途请求预留 1 个响应槽位 */
  private outInflight = 0;
  private local = new Map<string, Handler>();
  private sigs = new Map<string, SigEntry>();
  /** 并集方法表：下标即 mi（HI 交换后才有内容） */
  private table: string[] = [];
  private idx = new Map<string, number>();
  private ready = false;
  private readyWaiters: Array<(ok: boolean) => void> = [];
  private shm: ShmArena | null;
  /** 待归还的槽位：捎带在下一条出向帧的 f 字段 */
  private frees: number[] = [];
  /** 归还帧踢一脚的去重标记 */
  private freeKick = false;
  /** 正在处理的帧里「handler 期间必须保持有效」的槽位，handler 结束后归还 */
  private frameSlots: number[] = [];
  /** 等槽位的发送方（按先来后到唤醒） */
  private slotWaiters: Array<(ok: boolean) => void> = [];
  /** 因槽位不足而等待的次数（诊断用） */
  public slotWaits = 0;

  constructor(
    private sink: Sink,
    private opts: RpcOptions = {},
  ) {
    this.shm = opts.shm ?? null;
    this.nextId = opts.idStart ?? 1;
  }

  // ---------------- 方法表：注册 + 启动协商 ----------------
  /** 注册一个方法。params/ret 只用于启动期与对端校验签名，运行期编码是自描述的 */
  register(name: string, params: string, ret: string, fn: Handler) {
    this.local.set(name, fn);
    this.sigs.set(name, { name, params, ret });
  }

  /** 本端声明的方法表（HI 帧的内容） */
  get localTable(): SigEntry[] {
    return [...this.sigs.values()].sort((a, b) => (a.name < b.name ? -1 : 1));
  }

  /** 协商完成后的并集方法表（下标即 mi） */
  get methodTable(): string[] {
    return this.table;
  }

  /** 发 HI。父端 spawn 后、子端起读循环前各调一次 */
  start() {
    this.queue.push(encHi(this.localTable));
    void this.drain();
  }

  /** 等协商完成（父端启动后可显式等一次，确认表已就位） */
  async waitReady(timeoutMs?: number): Promise<void> {
    return this.awaitReady(timeoutMs ?? this.opts.defaultTimeoutMs ?? 20_000);
  }

  /** 等协商完成（业务调用前必须过这一关） */
  private awaitReady(timeoutMs: number): Promise<void> {
    if (this.ready) return Promise.resolve();
    if (this.closed) return Promise.reject(new RpcError("channel closed"));
    return new Promise((res, rej) => {
      const timer = setTimeout(() => rej(new RpcError(`handshake timeout after ${timeoutMs}ms`)), timeoutMs);
      this.readyWaiters.push((ok) => {
        clearTimeout(timer);
        ok ? res() : rej(new RpcError("channel closed"));
      });
    });
  }

  /** 收到对端方法表：并集编号 + 签名校验 */
  private onHi(peer: SigEntry[]) {
    const mine = this.localTable;
    // 铁律：一个方法名只能有一侧实现。同名 = 所有权不明确，直接断链，不做任何"取一侧"的兜底。
    const dup = mine.find((m) => peer.some((e) => e.name === m.name));
    if (dup) {
      this.close(new RpcError(`duplicate method: ${dup.name} implemented on both sides`));
      return;
    }
    const { table, idx } = buildIndex(mine, peer);
    console.error(`[rpc] method table negotiated: ${table.length} → ${JSON.stringify(table)}`);
    this.table = table;
    this.idx = idx;
    this.ready = true;
    for (const w of this.readyWaiters) w(true);
    this.readyWaiters = [];
  }

  /** 读循环。必须独立跑，且永远不 await 业务 handler */
  async run(stream: ReadableStream<Uint8Array>) {
    const decode = makeDecoder((body) => this.onFrame(body));
    const reader = stream.getReader();
    try {
      for (;;) {
        const { value, done } = await reader.read();
        if (done) break;
        if (value?.length) decode(value);
      }
    } catch (e) {
      this.close(new RpcError(`protocol error: ${(e as Error).message}`));
      return;
    }
    this.close(new RpcError("channel closed (peer EOF)"));
  }

  // ---------------- 收 ----------------
  /**
   * 一帧到达。定长头 + 定长值区，全部指针偏移，没有 JSON 解析。
   * 请求/通知：vals 在前（8×nargs），types 在后（nargs）
   */
  private onFrame(body: Uint8Array) {
    const h = readHdr(body);
    if (h.kind === KIND.HI) {
      this.onHi(readHi(body));
      return;
    }
    if (h.kind === KIND.ACK) {
      for (const slot of readAck(body)) {
        this.shm?.release(slot);
        this.wakeOne();
      }
      return;
    }
    if (h.kind === KIND.RES) {
      const r = readRes(body);
      this.onResponse(h.id, r);
      return;
    }
    // REQ / NOTI
    const n = h.nargs;
    const valsOff = HEAD;
    const typesOff = valsOff + 8 * n;
    if (body.byteLength < typesOff + n) {
      this.close(new RpcError("short frame"));
      return;
    }
    const types = body.subarray(typesOff, typesOff + n);
    const dv = new DataView(body.buffer, body.byteOffset);
    const p: any[] = new Array(n);
    const deferred: number[] = []; // 字节参数：handler 返回后归还
    const immediate: number[] = []; // 字符串参数：解码完即可归还
    for (let i = 0; i < n; i++) {
      const off = valsOff + 8 * i;
      switch (types[i]) {
        case AT.S: {
          const slot = dv.getUint32(off, true);
          const len = dv.getUint32(off + 4, true);
          const view = this.shm?.view(slot, len);
          if (!view) {
            this.close(new RpcError("bad string slot"));
            return;
          }
          p[i] = dec2.decode(view);
          immediate.push(slot);
          break;
        }
        case AT.Y: {
          const slot = dv.getUint32(off, true);
          const len = dv.getUint32(off + 4, true);
          const view = this.shm?.view(slot, len);
          if (!view) {
            this.close(new RpcError("bad bytes slot"));
            return;
          }
          p[i] = view; // 零拷贝视图，handler 期间有效
          deferred.push(slot);
          break;
        }
        case AT.N:
          p[i] = dv.getFloat64(off, true);
          break;
        case AT.B:
          p[i] = dv.getUint32(off, true) !== 0;
          break;
        case AT.Z:
          p[i] = null;
          break;
        default:
          this.close(new RpcError(`bad arg type ${types[i]}`));
          return;
      }
    }
    if (immediate.length) {
      this.frees.push(...immediate);
      this.kickFrees();
    }
    if (h.kind === KIND.REQ) {
      void this.onRequest({ i: h.id, mi: h.mi, p }, deferred); // 不 await，否则嵌套调用死锁
      return;
    }
    this.onNotify({ mi: h.mi, p }, deferred);
  }

  private onResponse(id: number, r: ReturnType<typeof readRes>) {
    const p = this.pending.get(id);
    if (!p) {
      // 超时后迟到的响应：槽位是对端 region 的，必须发 ACK 还给它
      if (r.slot) {
        this.frees.push(r.slot);
        this.kickFrees();
      }
      return;
    }
    this.pending.delete(id);
    clearTimeout(p.timer);
    this.outInflight--;
    if (r.rkind === RT.ERR) {
      p.rej(new RpcError(r.msg || "error"));
      return;
    }
    if (r.rkind === RT.NONE) {
      p.res(null);
      return;
    }
    const view = this.shm?.view(r.slot, r.len);
    if (!view) {
      p.rej(new RpcError("bad response slot"));
      return;
    }
    let v: any;
    if (r.rkind === RT.S) {
      v = dec2.decode(view);
    } else if (r.rkind === RT.J) {
      const text = dec2.decode(view);
      try {
        v = JSON.parse(text);
      } catch {
        v = text;
      }
    } else {
      v = Buffer.from(view.buffer, view.byteOffset, view.byteLength);
    }
    this.frees.push(r.slot); // 对端 region 的槽：ACK 归还
    this.kickFrees();
    p.res(v);
  }

  private async onRequest(msg: any, deferred: number[] = []) {
    const name = this.table[msg.mi];
    const h = name === undefined ? undefined : this.local.get(name);
    if (!h) {
      this.emitErr(msg.i, `method not found: mi=${msg.mi}`);
      return;
    }
    this.inflight++;
    try {
      let r: any = h(msg.p ?? [], this);
      // 同步 handler 直接拿到值：不额外插一次 microtask
      if (r && typeof r.then === "function") r = await r;
      await this.emit({ i: msg.i, r: r === undefined ? null : r });
    } catch (e: any) {
      this.emitErr(msg.i, String(e?.message ?? e));
    } finally {
      this.inflight--;
      if (deferred.length) {
        this.frees.push(...deferred); // handler 已返回，视图不再被引用
        this.kickFrees(); // 响应帧已经发出，本端可能再无出向帧：必须自己踢一帧 ACK
      }
    }
  }

  private onNotify(msg: any, deferred: number[] = []) {
    const name = this.table[msg.mi];
    const h = name === undefined ? undefined : this.local.get(name);
    if (!h) return;
    Promise.resolve()
      .then(() => h(msg.p ?? [], this))
      .catch(() => {})
      .finally(() => {
        if (deferred.length) {
          this.frees.push(...deferred);
          this.kickFrees();
        }
      });
  }

  // ---------------- 发 ----------------
  async call<T = any>(method: string, params: any[] = [], timeoutMs?: number): Promise<T> {
    await this.awaitReady(this.opts.defaultTimeoutMs ?? 20_000);
    // 协商表里没有的名字根本没法上线：本地直接拒，语义与对端返回一致
    const mi = this.idx.get(method);
    if (mi === undefined) throw new RpcError(`method not in table: ${method}`);
    return this.callMi<T>(mi, params, timeoutMs, method);
  }

  /** 按方法序号直呼（测试「对端表里没有这个 mi」用；业务代码别直接调） */
  callMi<T = any>(mi: number, params: any[] = [], timeoutMs?: number, label?: string): Promise<T> {
    const tag = label ?? `mi=${mi}`;
    if (this.closed) return Promise.reject(new RpcError("channel closed"));
    // 单个外置块超过槽容量：不试内联（会撑爆 64 MiB 帧），直接报错
    const cap = this.shm ? this.shm.slotSize : MAX_FRAME;
    for (const v of Array.isArray(params) ? params : []) {
      const n = typeof v === "string" ? v.length : v instanceof RawBytes ? v.bytes.length : 0;
      if (n > cap) {
        return Promise.reject(
          new RpcError(`payload ${n} > slot ${cap}: raise RPC_SHM_SLOT`),
        );
      }
    }
    const id = this.nextId;
    this.nextId += 2;
    return new Promise<T>((res, rej) => {
      const ms = timeoutMs ?? this.opts.defaultTimeoutMs ?? 30_000;
      this.outInflight++;
      const timer = setTimeout(() => {
        this.pending.delete(id);
        this.outInflight--;
        rej(new RpcError(`timeout after ${ms}ms: ${tag}`));
      }, ms);
      (timer as any).unref?.();
      this.pending.set(id, { res: res as any, rej, timer, method: tag });
      void this.emit({ i: id, mi, p: params }).catch((e) => {
        this.pending.delete(id);
        clearTimeout(timer);
        this.outInflight--;
        rej(e);
      });
    });
  }

  notify(method: string, params: any[] = []) {
    if (this.closed) return;
    if (!this.ready) {
      // 协商没完成就发通知：等一拍再发，不丢
      void this.awaitReady(this.opts.defaultTimeoutMs ?? 20_000).then(() => this.notify(method, params));
      return;
    }
    const mi = this.idx.get(method);
    if (mi === undefined) return;
    void this.emit({ mi, p: params }).catch(() => {});
  }

  // ---------------- 槽位调度 ----------------

  /** 单侧单类配额：请求 / 响应各自 ≤ count/2-1 → 本端总占用 ≤ count-2，对端永远还剩 2 个空槽 */
  private quota(): number {
    return Math.max(1, (this.shm!.count >> 1) - 1);
  }

  private canAlloc(cls: "req" | "resp", need: number): boolean {
    const shm = this.shm!;
    return shm.freeCount >= need && this.quota() - shm.heldCount(cls) >= need;
  }

  /** 还槽：立刻单发一帧 ACK。不能只等下一条出向帧——双方都在等槽时根本没有下一条 */
  private flushFrees() {
    if (!this.frees.length || this.closed) return;
    const f = this.frees.splice(0, this.frees.length);
    this.queue.push(encAck(f));
    void this.drain();
  }

  /** 归还了槽位但本端再无出向帧时的兜底：踢一帧 ACK 出去（setTimeout 0 + 去重） */
  private kickFrees() {
    if (this.freeKick || !this.frees.length || this.closed) return;
    this.freeKick = true;
    setTimeout(() => {
      this.freeKick = false;
      if (this.closed || !this.frees.length) return;
      this.flushFrees();
      if (this.frees.length) this.kickFrees();
    }, 0);
  }

  /** 先登记等待者、再复查条件：否则"检查空闲"与"登记"之间的一次释放会丢掉唤醒 */
  private waitSlot(ms: number, check: () => boolean): Promise<boolean> {
    return new Promise((resolve) => {
      let done = false;
      const finish = (ok: boolean) => {
        if (done) return;
        done = true;
        clearTimeout(timer);
        const i = this.slotWaiters.indexOf(finish);
        if (i >= 0) this.slotWaiters.splice(i, 1);
        resolve(ok);
      };
      const timer = setTimeout(() => finish(false), Math.max(0, ms));
      this.slotWaiters.push(finish);
      if (check()) finish(true);
    });
  }

  private wakeOne() {
    const w = this.slotWaiters.shift();
    if (w) w(true);
  }

  /** 全有或全无地占够槽位再写；等到超时返回 null（绝不回落内联） */
  /** 每个待外置项占的字节数：字符串按 UTF-8 计（不先 encode，省一次大块分配） */
  private static byteLen(b: Uint8Array | string): number {
    return typeof b === "string" ? Buffer.byteLength(b, "utf8") : b.length;
  }

  private async allocSlots(
    blobs: Array<Uint8Array | string>,
    cls: "req" | "resp",
  ): Promise<Array<[number, number]> | null> {
    const shm = this.shm!;
    if (!blobs.length) return [];
    for (const b of blobs) {
      const n = RpcEndpoint.byteLen(b);
      if (n > shm.slotSize) {
        throw new RpcError(`blob ${n} > slot ${shm.slotSize}: raise RPC_SHM_SLOT`);
      }
    }
    const need = blobs.length;
    const deadline = Date.now() + (this.opts.slotWaitMs ?? 30_000);
    for (;;) {
      this.flushFrees(); // 先把欠对端的槽还回去，否则双方互等
      if (this.canAlloc(cls, need)) {
        const descs: Array<[number, number]> = [];
        for (const b of blobs) {
          if (typeof b === "string") {
            // 字符串：占槽后 encodeInto 直写共享内存（零中间大块）
            const n = RpcEndpoint.byteLen(b);
            const slot = shm.alloc(n, cls);
            if (slot === null) break;
            enc2.encodeInto(b, shm.ownView(slot, n));
            descs.push([slot, n]);
          } else {
            const d = shm.allocWrite(b, cls);
            if (!d) break;
            descs.push(d);
          }
        }
        if (descs.length === need) return descs;
        for (const [slot] of descs) shm.release(slot); // 拿不全就全部退回再等
        this.wakeOne();
        continue;
      }
      const left = deadline - Date.now();
      if (left <= 0) return null;
      this.slotWaits++;
      const ok = await this.waitSlot(left, () => this.canAlloc(cls, need));
      if (!ok && !this.canAlloc(cls, need)) return null;
    }
  }

  /** 参数 → (types, 8B 值区, 待外置字节)。值区里 s/y 位先留空，占槽后回填 slot+len。 */
  private encParams(p: any[]): {
    types: Uint8Array;
    vals: Uint8Array;
    blobs: Array<Uint8Array | string>;
  } {
    const n = p.length;
    const types = new Uint8Array(n);
    const vals = new Uint8Array(8 * n);
    const dv = new DataView(vals.buffer);
    const blobs: Array<Uint8Array | string> = [];
    for (let i = 0; i < n; i++) {
      const v = p[i];
      if (typeof v === "string") {
        types[i] = AT.S;
        blobs.push(v); // 字符串原样交给分配器，encodeInto 直写 shm
      } else if (v instanceof RawBytes) {
        types[i] = AT.Y;
        blobs.push(v.bytes);
      } else if (typeof v === "number") {
        types[i] = AT.N;
        dv.setFloat64(8 * i, v, true);
      } else if (typeof v === "boolean") {
        types[i] = AT.B;
        dv.setUint32(8 * i, v ? 1 : 0, true);
      } else if (v === null || v === undefined) {
        types[i] = AT.Z;
      } else {
        throw new RpcError(`bad params: arg ${i}: 结构值不支持，先 JSON.stringify 再按字符串传`);
      }
    }
    return { types, vals, blobs };
  }

  private emitErr(id: number, msg: string) {
    this.queue.push(encRes(id, RT.ERR, 0, 0, msg));
    void this.drain();
  }

  /** 统一出口：请求/通知/响应都从这里出去，保证槽位与帧一一对应 */
  private async emit(msg: any) {
    if (this.closed) return;

    // ---- 请求 / 通知 ----
    if (msg.p !== undefined) {
      const { types, vals, blobs } = this.encParams(msg.p);
      if (blobs.length) {
        if (!this.shm) throw new RpcError("字符串/字节需要共享内存：设置 RPC_SHM");
        const descs = await this.allocSlots(blobs, "req");
        if (!descs) throw new RpcError("shm slots exhausted: sender waited too long");
        const dv = new DataView(vals.buffer);
        let k = 0;
        for (let i = 0; i < types.length; i++) {
          if (types[i] === AT.S || types[i] === AT.Y) {
            const [slot, len] = descs[k++];
            dv.setUint32(8 * i, slot, true);
            dv.setUint32(8 * i + 4, len, true);
          }
        }
      }
      const kind = msg.i === undefined ? KIND.NOTI : KIND.REQ;
      this.queue.push(encCall(kind, msg.mi, msg.i ?? 0, types, vals));
      void this.drain();
      return;
    }

    // ---- 响应 ----
    const rv = msg.r;
    let rkind: number = RT.NONE;
    let blob: Uint8Array | string | null = null;
    if (typeof rv === "string") {
      rkind = RT.S;
      blob = rv;
    } else if (rv instanceof RawBytes) {
      rkind = RT.B;
      blob = rv.bytes;
    } else if (rv !== null && rv !== undefined) {
      rkind = RT.J;
      blob = JSON.stringify(rv);
    }
    let slot = 0;
    let len = 0;
    if (blob) {
      if (!this.shm) throw new RpcError("字符串/字节需要共享内存：设置 RPC_SHM");
      const descs = await this.allocSlots([blob], "resp");
      if (!descs) throw new RpcError("shm slots exhausted: sender waited too long");
      [slot, len] = descs[0];
    }
    this.queue.push(encRes(msg.i, rkind, slot, len));
    void this.drain();
  }

  /** 单写者 + 合批：把队列里堆积的帧拼成一次 write，减少 syscall */
  private async drain() {
    if (this.draining) return;
    this.draining = true;
    try {
      while (this.queue.length && !this.closed) {
        const batch = this.queue;
        this.queue = [];
        let total = 0;
        for (const b of batch) total += b.length;
        const out = new Uint8Array(total);
        let o = 0;
        for (const b of batch) {
          out.set(b, o);
          o += b.length;
        }
        const w = this.sink.write(out);
        if (isThenable(w)) await w; // Bun FileSink 返回 Promise
        const f = this.sink.flush?.();
        if (isThenable(f)) await f;
      }
    } catch (e) {
      this.close(new RpcError(`write failed: ${(e as Error).message}`));
    } finally {
      this.draining = false;
    }
  }

  private close(err: Error) {
    if (this.closed) return;
    this.closed = true;
    for (const [, p] of this.pending) {
      clearTimeout(p.timer);
      p.rej(err);
    }
    this.pending.clear();
  }

  get stats() {
    return {
      pending: this.pending.size,
      inflight: this.inflight,
      closed: this.closed,
      shmFree: this.shm?.freeCount ?? -1,
    };
  }
}

