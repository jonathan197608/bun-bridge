// Bidirectional RPC endpoint: one side both issues and serves requests. The protocol layer knows no method names.
// v6 conventions:
//   - At startup both sides send one HI frame (name + param sig + return sig); the union is numbered by name -> mi.
//   - The wire then carries only mi; user code writes names and the endpoint resolves the table.
//   - Register with register(name, params, ret, fn); call with call(name, p).
//   - Arguments are always a positional array of scalars; strings and bytes always live in shared memory,
//     so the array holds descriptor indices and the mask t marks types (s=string y=bytes n=number b=bool z=null).
//   - If any argument is structured (object/array) the frame is fully inline with no mask, and p holds real values.
//   - A response is always one blob: {"i":k,"rs":0} / {"i":k,"rj":0} / {"i":k,"rb":0}; the value never enters an envelope.
//   - Slot frees go out at once as a bare ack frame {"f":[..]}; when idle they can also ride on the next outgoing frame.
import {
  AT,
  GLOBAL_RO,
  GLOBAL_WRITE_ANY,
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
  validGlobalName,
  validSigEntry,
  type HiPayload,
  type ReadonlyGlobal,
  type SigEntry,
} from "./wire";
import type { ShmArena } from "./shm";
import { buildIndex } from "./methods";

/** Marks bytes that must travel as zero-copy raw bytes */
export class RawBytes {
  constructor(public bytes: Uint8Array) {}
}
export const raw = (b: Uint8Array) => new RawBytes(b);

/** Frame length cap (defensive only; normal frames are < 200 B). Moved out of protocol.ts in v6 */
export const MAX_FRAME = 64 << 20;

const enc2 = new TextEncoder();
/** Strict UTF-8 decoder: Rust rejects invalid bytes instead of replacing them with U+FFFD */
const decUtf8Strict = new TextDecoder("utf-8", { fatal: true });
/** setTimeout overflows past 2^31-1 ms in Bun/Node and fires immediately */
const MAX_TIMEOUT_MS = 2_147_483_647;
const clampTimeout = (ms: number): number =>
  Number.isFinite(ms) ? Math.max(0, Math.min(ms, MAX_TIMEOUT_MS)) : MAX_TIMEOUT_MS;

export type Handler = (params: any, ctx: RpcEndpoint) => unknown | Promise<unknown>;
export type Handlers = Record<string, Handler>;

export interface Sink {
  /** Bun's FileSink.write may return a Promise; awaiting it is what provides backpressure */
  write(b: Uint8Array): number | Promise<number> | void;
  /** Only sinks with user-side buffering need this (e.g. proc.stdin); Bun.stdout has no flush */
  flush?(): number | Promise<number>;
}

/** Errors carry a message only: the ERR frame on the wire has text and no code */
export class RpcError extends Error {
  constructor(message: string) {
    super(message);
    this.name = "RpcError";
  }
}

const isThenable = (x: any): x is Promise<any> => x && typeof x.then === "function";

/** A free-global write found in the child's JS/TS sources by the build-time scanner */
export interface GlobalWriteSite {
  name: string;
  file: string;
  line: number;
  column: number;
}

export interface RpcOptions {
  name?: string;
  defaultTimeoutMs?: number;
  shm?: ShmArena | null;
  /** ID origin: parent 1 (odd), child 2 (even), each +2 afterwards, so an id reveals its origin */
  idStart?: number;
  /** How long a sender may wait (ms) when slots are exhausted before failing */
  slotWaitMs?: number;
  /** Slots reserved on the request side for responses (default 2) */
  slotReserve?: number;
  /**
   * Host-side methods this program is known to require (bare calls that are not JS/Bun
   * built-ins and not declared locally). Checked once against the peer table after HI.
   */
  expects?: string[];
  /** Free-global writes collected from child sources at build time; checked against parent-pushed readonly globals */
  globalWrites?: GlobalWriteSite[];
}

export class RpcEndpoint {
  private pending = new Map<
    number,
    {
      res: (v: any) => void;
      rej: (e: any) => void;
      timer: any;
      method: string;
      settle: (fn: () => void) => void;
    }
  >();
  private nextId: number;
  private queue: Uint8Array[] = [];
  private draining = false;
  /** Resolves when the current drain finishes, so shutdown can flush frames before process exit. */
  private drainTask: Promise<void> | null = null;
  private closed = false;
  private inflight = 0;
  /** Requests sent but not yet answered: each in-flight request reserves one response slot */
  private outInflight = 0;
  private local = new Map<string, Handler>();
  private sigs = new Map<string, SigEntry>();
  /** Union method table: index equals mi (populated after the HI exchange) */
  private table: string[] = [];
  private idx = new Map<string, number>();
  private ready = false;
  private started = false;
  private readyWaiters: Array<(ok: boolean) => void> = [];
  private shm: ShmArena | null;
  /** Slots awaiting return: piggybacked in the f field of the next outgoing frame */
  private frees: number[] = [];
  /** Dedup flag for kicking an ack frame out */
  private freeKick = false;
  /** Slots of the frame being handled that must stay valid during the handler; freed once it returns */
  private frameSlots: number[] = [];
  /** Senders waiting for slots (woken in arrival order) */
  private slotWaiters: Array<(ok: boolean) => void> = [];
  /** Count of waits caused by slot exhaustion (diagnostics) */
  public slotWaits = 0;
  /** True when the channel was closed by a protocol / verification failure (vs. normal peer EOF) */
  public fatal = false;
  /** Cancels the read loop when the endpoint closes early, so fail-close terminates the child */
  private abortRead: (() => void) | null = null;

  constructor(
    private sink: Sink,
    private opts: RpcOptions = {},
  ) {
    this.opts = {
      ...opts,
      defaultTimeoutMs: opts.defaultTimeoutMs === undefined ? undefined : clampTimeout(opts.defaultTimeoutMs),
    };
    this.shm = opts.shm ?? null;
    this.nextId = (opts.idStart ?? 1) >>> 0;
  }

  // ---------------- method table: registration + startup negotiation ----------------
  /** Register a method. params/ret serve only startup signature checks; runtime encoding is self-describing */
  register(name: string, params: string, ret: string, fn: Handler) {
    if (this.started) {
      throw new RpcError(`cannot register \`${name}\` after HI; declare all methods before start()`);
    }
    const sig = { name, params, ret };
    if (!validSigEntry(sig)) throw new RpcError(`invalid method signature: ${name} ${params} ${ret}`);
    if (this.sigs.has(name)) throw new RpcError(`duplicate local method: ${name}`);
    this.local.set(name, fn);
    this.sigs.set(name, sig);
  }

  /** Locally declared method table (the HI frame payload) */
  get localTable(): SigEntry[] {
    return [...this.sigs.values()].sort((a, b) => (a.name < b.name ? -1 : 1));
  }

  /** Union method table after negotiation (index equals mi) */
  get methodTable(): string[] {
    return this.table;
  }

  /** Send HI: once by the parent after spawn, once by the child before its read loop */
  start() {
    if (this.started) throw new RpcError("HI already sent");
    this.started = true;
    this.queue.push(encHi(this.localTable));
    void this.drain();
  }

  /** Wait for negotiation (the parent may await once after startup to confirm the table) */
  async waitReady(timeoutMs?: number): Promise<void> {
    return this.awaitReady(timeoutMs ?? this.opts.defaultTimeoutMs ?? 20_000);
  }

  /** Wait for negotiation (every business call passes through here) */
  private awaitReady(timeoutMs: number): Promise<void> {
    if (this.ready) return Promise.resolve();
    if (this.closed) return Promise.reject(new RpcError("channel closed"));
    const ms = clampTimeout(timeoutMs);
    return new Promise((res, rej) => {
      let settled = false;
      let timedOut = false;
      let timer: any;
      const waiter = (ok: boolean) => {
        if (settled) return;
        settled = true;
        clearTimeout(timer);
        const i = this.readyWaiters.indexOf(waiter);
        if (i >= 0) this.readyWaiters.splice(i, 1);
        ok ? res() : rej(new RpcError(timedOut ? `handshake timeout after ${ms}ms` : "channel closed"));
      };
      timer = setTimeout(() => {
        timedOut = true;
        waiter(false); // timed-out waiters must not accumulate until the peer eventually sends HI
      }, ms);
      (timer as any).unref?.(); // a pending waitReady() must not keep the child alive on EOF
      this.readyWaiters.push(waiter);
    });
  }

  /** Install parent-pushed read-only globals, failing closed on any static reassignment in child sources. */
  private installReadonlyGlobals(globals: ReadonlyGlobal[]) {
    const writes = this.opts.globalWrites ?? [];
    const writeNames = new Set(writes.map((w) => w.name));
    const seen = new Set<string>();
    const installed: string[] = [];
    try {
      for (const g of globals) {
        if (!validGlobalName(g.name)) throw new Error(`invalid readonly global name: \`${g.name}\``);
        if (g.ro !== GLOBAL_RO) throw new Error(`readonly global \`${g.name}\` is not marked read-only`);
        if (seen.has(g.name)) throw new Error(`duplicate readonly global: \`${g.name}\``);
        seen.add(g.name);
        if (writeNames.has(g.name) || writeNames.has(GLOBAL_WRITE_ANY)) {
          const hit = writes.find((w) => w.name === g.name || w.name === GLOBAL_WRITE_ANY);
          const where = hit?.name === GLOBAL_WRITE_ANY
            ? "dynamic globalThis write"
            : `${hit?.file}:${hit?.line}:${hit?.column}`;
          throw new Error(`readonly global \`${g.name}\` is reassigned in child source at ${where}`);
        }
        if (Object.prototype.hasOwnProperty.call(globalThis, g.name)) {
          throw new Error(`readonly global \`${g.name}\` already defined in child`);
        }
      }
      for (const g of globals) {
        Object.defineProperty(globalThis, g.name, {
          value: g.value,
          writable: false,
          configurable: false,
          enumerable: true,
        });
        installed.push(g.name);
        const desc = Object.getOwnPropertyDescriptor(globalThis, g.name);
        if (
          !desc ||
          desc.writable !== false ||
          desc.configurable !== false ||
          desc.enumerable !== true ||
          !Object.is(desc.value, g.value)
        ) {
          throw new Error(`readonly global \`${g.name}\` failed descriptor verification`);
        }
        // Strict-mode write probe: an actually writable/replaceable global would change the value.
        try {
          (globalThis as any)[g.name] = Symbol("readonly-probe");
        } catch {}
        if (!Object.is((globalThis as any)[g.name], g.value)) {
          throw new Error(`readonly global \`${g.name}\` failed read-only verification`);
        }
      }
      if (globals.length) {
        console.error(`[rpc] installed ${globals.length} readonly global(s): ${globals.map((g) => g.name).join(", ")}`);
      }
    } catch (e) {
      // Defined globals are non-configurable, so `delete` throws in strict mode and would mask
      // the original error; Reflect.deleteProperty returns false instead of throwing.
      for (const name of installed) {
        try { Reflect.deleteProperty(globalThis, name); } catch {}
      }
      throw e;
    }
  }

  /** Peer method table received: build the union, install read-only globals and verify signatures */
  private onHi(peer: SigEntry[], globals: ReadonlyGlobal[]) {
    const mine = this.localTable;
    // Validate and index the peer table once: nested scans over 32k x 32k entries stall the read loop.
    const peerNames = new Set<string>();
    for (const e of peer) {
      if (!validSigEntry(e) || peerNames.has(e.name)) {
        this.close(new RpcError("invalid or duplicate method in peer HI"));
        return;
      }
      peerNames.add(e.name);
    }
    // Hard rule: a name belongs to exactly one side. A duplicate means ambiguous ownership, so fail instead of picking one.
    const dup = mine.find((m) => peerNames.has(m.name));
    if (dup) {
      this.close(new RpcError(`duplicate method: ${dup.name} implemented on both sides`));
      return;
    }
    // Cross-side duplicates are rejected above; never silently truncate a larger union.
    if (mine.length + peer.length > 0xffff) {
      this.close(new RpcError("too many methods for u16 mi"));
      return;
    }
    try {
      this.installReadonlyGlobals(globals);
    } catch (e: any) {
      this.close(new RpcError(`readonly global check failed: ${e?.message ?? e}`));
      return;
    }
    const { table, idx } = buildIndex(mine, peer);
    console.error(`[rpc] method table negotiated: ${table.length} → ${JSON.stringify(table)}`);
    // Completeness check: every bare call the scanner classified as host-implemented must be
    // declared by the peer. Missing ones are reported, not fatal - the call fails when it happens.
    const missing = (this.opts.expects ?? []).filter((n) => !peerNames.has(n));
    if (missing.length) {
      console.error(
        `[rpc] WARNING: host does not implement ${missing.length} required method(s): ${missing.join(", ")}; calls to them will fail`,
      );
    }
    this.table = table;
    this.idx = idx;
    this.ready = true;
    for (const w of this.readyWaiters.splice(0)) w(true);
  }

  /** Read loop. It must run on its own and never await a business handler */
  async run(stream: ReadableStream<Uint8Array>) {
    const decode = makeDecoder((body) => {
      // A chunk may hold several frames; stop at the first one that closes the channel so
      // later frames cannot emit responses/ACKs onto a dead sink.
      if (!this.closed) this.onFrame(body);
    });
    const reader = stream.getReader();
    this.abortRead = () => {
      void reader.cancel().catch(() => {});
    };
    try {
      for (;;) {
        const { value, done } = await reader.read();
        if (done || this.closed) break;
        if (value?.length) decode(value);
      }
    } catch (e) {
      this.close(new RpcError(`protocol error: ${(e as Error).message}`));
      return;
    } finally {
      this.abortRead = null;
    }
    this.close(new RpcError("channel closed (peer EOF)"), false);
  }

  // ---------------- receive ----------------
  /**
   * A frame arrived. Fixed header + fixed value area, all pointer offsets, no JSON parsing.
   * Request/notification: vals first (8*nargs), then types (nargs)
   */
  private onFrame(body: Uint8Array) {
    if (body.byteLength < HEAD) {
      this.close(new RpcError("short frame"));
      return;
    }
    const h = readHdr(body);
    if (h.kind === KIND.HI) {
      if (this.ready || this.closed) {
        this.close(new RpcError("duplicate HI frame after negotiation"));
        return;
      }
      let hi: HiPayload;
      try {
        // Globals are strictly parent -> child: idStart is odd on the parent (default 1),
        // even on the child (2). A parent must reject any globals pushed by the peer.
        hi = readHi(body, (this.opts.idStart ?? 1) % 2 === 0);
      } catch (e: any) {
        this.close(new RpcError(`bad hi frame: ${e?.message ?? e}`));
        return;
      }
      this.onHi(hi.entries, hi.globals);
      return;
    }
    if (h.kind === KIND.ACK) {
      const slots = readAck(body);
      if (!slots) {
        this.close(new RpcError("bad ack frame"));
        return;
      }
      for (const slot of slots) {
        this.shm?.release(slot);
      }
      this.wakeWaiters();
      return;
    }
    if (h.kind === KIND.RES) {
      const r = readRes(body);
      if (!r) {
        this.close(new RpcError("short res frame"));
        return;
      }
      // Fail closed on a response whose slot cannot be read before it is ACKed,
      // matching the strict AT.S/AT.Y argument validation above.
      if (
        (r.rkind === RT.S || r.rkind === RT.J || r.rkind === RT.B) &&
        (!this.shm || !this.shm.view(r.slot, r.len))
      ) {
        this.close(new RpcError("bad response slot"));
        return;
      }
      this.onResponse(h.id, r);
      return;
    }
    if (h.kind !== KIND.REQ && h.kind !== KIND.NOTI) {
      this.close(new RpcError(`bad frame kind ${h.kind}`));
      return;
    }
    // REQ / NOTI
    const n = h.nargs;
    const valsOff = HEAD;
    const typesOff = valsOff + 8 * n;
    if (body.byteLength !== typesOff + n) {
      this.close(new RpcError("args frame length mismatch"));
      return;
    }
    const types = body.subarray(typesOff, typesOff + n);
    const dv = new DataView(body.buffer, body.byteOffset);
    const p: any[] = new Array(n);
    const deferred: number[] = []; // every shm slot in this frame: ACKed on error, byte args on success
    const immediate: number[] = []; // string args used by one argument only: freed after decoding
    // Claim all shm slots up front so a decode error returns slots of arguments we have not reached.
    const seen = new Set<number>();
    const shared = new Set<number>();
    for (let i = 0; i < n; i++) {
      const t = types[i];
      if (t === AT.S || t === AT.Y) {
        const slot = dv.getUint32(valsOff + 8 * i, true);
        deferred.push(slot);
        if (seen.has(slot)) shared.add(slot); // another argument still holds a view into this slot
        seen.add(slot);
      }
    }
    // One slot must be ACKed once even if a frame references it in several arguments.
    const uniqueDeferred = [...new Set(deferred)];
    deferred.length = 0;
    deferred.push(...uniqueDeferred);
    const fail = (msg: string) => {
      if (deferred.length) {
        // Flush synchronously before close(): kickFrees() defers via setTimeout(0), whose
        // callback would see `closed` and drop the ACK, leaking the peer's slots.
        this.frees.push(...deferred);
        this.flushFrees();
      }
      this.close(new RpcError(msg));
    };
    for (let i = 0; i < n; i++) {
      const off = valsOff + 8 * i;
      switch (types[i]) {
        case AT.S: {
          const slot = dv.getUint32(off, true);
          const len = dv.getUint32(off + 4, true);
          const view = this.shm?.view(slot, len);
          if (!view) {
            fail("bad string slot");
            return;
          }
          try {
            p[i] = decUtf8Strict.decode(view);
          } catch {
            fail("s not utf-8");
            return;
          }
          // Only free a string slot immediately when no other argument holds a view into it;
          // otherwise the peer could reuse the slot while an AT.Y argument is still in use.
          if (!shared.has(slot)) immediate.push(slot);
          break;
        }
        case AT.Y: {
          const slot = dv.getUint32(off, true);
          const len = dv.getUint32(off + 4, true);
          const view = this.shm?.view(slot, len);
          if (!view) {
            fail("bad bytes slot");
            return;
          }
          p[i] = view; // zero-copy view, valid for the duration of the handler
          break;
        }
        case AT.N: {
          const value = dv.getFloat64(off, true);
          if (!Number.isFinite(value)) {
            fail(`non-finite number ${value}`);
            return;
          }
          p[i] = value;
          break;
        }
        case AT.B:
          p[i] = dv.getUint32(off, true) !== 0;
          break;
        case AT.Z:
          p[i] = null;
          break;
        default:
          fail(`bad arg type ${types[i]}`);
          return;
      }
    }
    if (immediate.length) {
      for (const s of immediate) {
        const k = deferred.indexOf(s);
        if (k >= 0) deferred.splice(k, 1);
      }
      this.frees.push(...immediate);
      this.kickFrees();
    }
    if (h.kind === KIND.REQ) {
      void this.onRequest({ i: h.id, mi: h.mi, p }, deferred); // not awaited, or nested calls deadlock
      return;
    }
    this.onNotify({ mi: h.mi, p }, deferred);
  }

  /** Response slots live in the peer region: ACK on every path (errors, RT_NONE, late responses).
   *  Slots are 0-based, so slot 0 is valid for RT.S/RT.J/RT.B; RT.NONE/RT.ERR carry no slot only when it is 0. */
  private releaseResSlot(r: NonNullable<ReturnType<typeof readRes>>) {
    if (r.slot !== 0 || (r.rkind !== RT.NONE && r.rkind !== RT.ERR)) {
      this.frees.push(r.slot);
      this.kickFrees();
    }
  }

  private onResponse(id: number, r: NonNullable<ReturnType<typeof readRes>>) {
    const p = this.pending.get(id);
    if (!p) {
      this.releaseResSlot(r);
      return;
    }
    this.pending.delete(id);
    clearTimeout(p.timer);
    p.settle(() => {});
    if (r.rkind === RT.ERR) {
      p.rej(new RpcError(r.msg || "error"));
      this.releaseResSlot(r);
      return;
    }
    if (r.rkind === RT.NONE) {
      p.res(null);
      this.releaseResSlot(r);
      return;
    }
    const view = this.shm?.view(r.slot, r.len);
    if (!view) {
      p.rej(new RpcError("bad response slot"));
      this.releaseResSlot(r);
      return;
    }
    let v: any;
    try {
      if (r.rkind === RT.S) {
        v = decUtf8Strict.decode(view);
      } else if (r.rkind === RT.J) {
        v = JSON.parse(decUtf8Strict.decode(view));
      } else if (r.rkind === RT.B) {
        // Copy before ACK: the caller keeps this buffer after the peer can reuse the slot.
        v = Buffer.from(view);
      } else {
        this.releaseResSlot(r);
        p.rej(new RpcError(`unknown rkind ${r.rkind}`));
        return;
      }
    } catch (e: any) {
      // Match Rust's decode_res: invalid UTF-8 or bad JSON is an error, never U+FFFD or a string.
      const label = r.rkind === RT.S || (r.rkind === RT.J && !(e instanceof SyntaxError))
        ? "res not utf-8"
        : "res not json";
      this.releaseResSlot(r);
      p.rej(new RpcError(`${label}: ${e?.message ?? e}`));
      return;
    }
    this.releaseResSlot(r);
    p.res(v);
  }

  private async onRequest(msg: any, deferred: number[] = []) {
    const name = this.table[msg.mi];
    const h = name === undefined ? undefined : this.local.get(name);
    if (!h) {
      try {
        await this.emitErr(msg.i, `method not found: mi=${msg.mi}`);
      } finally {
        // The peer's request slots are ours to ack even when the method is unknown.
        if (deferred.length) {
          this.frees.push(...deferred);
          this.kickFrees();
        }
      }
      return;
    }
    this.inflight++;
    try {
      let r: any = h(msg.p ?? [], this);
      // A sync handler yields the value directly, with no extra microtask
      if (r && typeof r.then === "function") r = await r;
      await this.emit({ i: msg.i, r: r === undefined ? null : r });
    } catch (e: any) {
      this.emitErr(msg.i, String(e?.message ?? e));
    } finally {
      this.inflight--;
      if (deferred.length) {
        this.frees.push(...deferred); // handler returned, the views are no longer referenced
        this.kickFrees(); // the response is out and no further frame may follow, so push the ACK ourselves
      }
    }
  }

  private onNotify(msg: any, deferred: number[] = []) {
    const name = this.table[msg.mi];
    const h = name === undefined ? undefined : this.local.get(name);
    if (!h) {
      if (deferred.length) {
        this.frees.push(...deferred);
        this.kickFrees();
      }
      return;
    }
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

  // ---------------- send ----------------
  async call<T = any>(method: string, params: any[] = [], timeoutMs?: number): Promise<T> {
    const ms = clampTimeout(timeoutMs ?? this.opts.defaultTimeoutMs ?? 20_000);
    const started = Date.now();
    await this.awaitReady(ms);
    // One timeout budget covers handshake and response: restarting it after HI would allow 2x the caller's timeout.
    const left = ms - (Date.now() - started);
    if (left <= 0) throw new RpcError(`handshake timeout after ${ms}ms`);
    // A name missing from the negotiated table cannot go on the wire: reject locally, matching the peer's behavior
    const mi = this.idx.get(method);
    if (mi === undefined) throw new RpcError(`method not in table: ${method}`);
    return this.callMi<T>(mi, params, left, method);
  }

  /** Reserve an id without replacing a pending call when the u32 counter wraps. */
  private reserveId(): number {
    for (let i = 0; i <= this.pending.size; i++) {
      const id = this.nextId;
      this.nextId = (this.nextId + 2) >>> 0;
      if (!this.pending.has(id)) return id;
    }
    throw new RpcError("no free request id (pending table saturated)");
  }

  /** Call by method index (for probing a missing peer mi in tests; business code should not call this) */
  callMi<T = any>(mi: number, params: any[] = [], timeoutMs?: number, label?: string): Promise<T> {
    const tag = label ?? `mi=${mi}`;
    if (this.closed) return Promise.reject(new RpcError("channel closed"));
    // A single out-of-band block exceeds a slot: do not fall back to inline (it would blow the 64 MiB frame), fail
    const cap = this.shm ? this.shm.slotSize : MAX_FRAME;
    for (const v of Array.isArray(params) ? params : []) {
      const n = typeof v === "string" ? RpcEndpoint.byteLen(v) : v instanceof RawBytes ? v.bytes.length : 0;
      if (n > cap) {
        return Promise.reject(
          new RpcError(`payload ${n} > slot ${cap}: raise RPC_SHM_SLOT`),
        );
      }
    }
    return new Promise<T>((res, rej) => {
      // The wire id is u32; skip ids still pending after wrap instead of overwriting their callbacks.
      const id = this.reserveId();
      // Clamp like Rust's cap_timeout (setTimeout overflows past 2^31-1 ms and fires immediately).
      const ms = clampTimeout(timeoutMs ?? this.opts.defaultTimeoutMs ?? 30_000);
      this.outInflight++;
      const ctrl = new AbortController();
      let settled = false;
      const settle = (fn: () => void) => {
        if (settled) return;
        settled = true;
        this.outInflight--;
        fn();
      };
      const timer = setTimeout(() => {
        if (!this.pending.has(id)) return;
        this.pending.delete(id);
        // Abort any in-progress slot wait so a timed-out call never emits a late REQ.
        ctrl.abort();
        settle(() => rej(new RpcError(`timeout after ${ms}ms: ${tag}`)));
      }, ms);
      (timer as any).unref?.();
      this.pending.set(id, { res: res as any, rej, timer, method: tag, settle });
      void this.emit({ i: id, mi, p: params }, ctrl.signal).catch((e) => {
        if (!this.pending.has(id)) return;
        this.pending.delete(id);
        clearTimeout(timer);
        settle(() => rej(e));
      });
    });
  }

  notify(method: string, params: any[] = []) {
    if (this.closed) return;
    if (!this.ready) {
      // Notifying before negotiation finishes: wait one turn instead of dropping it
      void this.awaitReady(this.opts.defaultTimeoutMs ?? 20_000)
        .then(() => this.notify(method, params))
        .catch(() => {}); // handshake failure already rejects pending calls; never raise an unhandled rejection
      return;
    }
    const mi = this.idx.get(method);
    if (mi === undefined) return;
    void this.emit({ mi, p: params }).catch(() => {});
  }

  // ---------------- slot scheduling ----------------

  /** Per-side per-class quota: requests and responses each <= count/2-1, so a side holds <= count-2 and 2 slots always remain */
  private quota(): number {
    return Math.max(1, Math.floor((this.shm!.count - 2) / 2));
  }

  private canAlloc(cls: "req" | "resp", need: number): boolean {
    const shm = this.shm!;
    return shm.freeCount >= need && this.quota() - shm.heldCount(cls) >= need;
  }

  /** Return slots: emit one ACK frame immediately. Waiting for the next outgoing frame fails when both sides wait */
  private flushFrees() {
    if (!this.frees.length || this.closed) return;
    const f = this.frees.splice(0, this.frees.length);
    this.queue.push(encAck(f));
    void this.drain();
  }

  /** Fallback when slots were freed but no outgoing frame follows: kick an ACK out (setTimeout 0 + dedup) */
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

  /** Register the waiter before re-checking the condition, or a release between check and register loses the wakeup */
  private waitSlot(ms: number, check: () => boolean, signal?: AbortSignal): Promise<boolean> {
    return new Promise((resolve) => {
      let done = false;
      let timer: any;
      const finish = (ok: boolean) => {
        if (done) return;
        done = true;
        clearTimeout(timer);
        signal?.removeEventListener("abort", onAbort);
        const i = this.slotWaiters.indexOf(finish);
        if (i >= 0) this.slotWaiters.splice(i, 1);
        resolve(ok);
      };
      const onAbort = () => finish(false);
      if (signal?.aborted) {
        finish(false);
        return;
      }
      timer = setTimeout(() => finish(false), Math.max(0, Math.min(ms, MAX_TIMEOUT_MS)));
      signal?.addEventListener("abort", onAbort, { once: true });
      this.slotWaiters.push(finish);
      if (check()) finish(true);
    });
  }

  /** Wake every slot waiter; each `waitSlot` check() decides whether its own need is now met.
   *  Waking only the first waiter can stall a satisfiable caller behind one that needs more slots
   *  than were freed (Rust uses `slot_notify.notify_waiters()` for the same reason). */
  private wakeWaiters() {
    for (const w of [...this.slotWaiters]) w(true);
  }

  /** Reserve all slots or none before writing; timing out returns null (never falls back to inline) */
  /** Bytes each out-of-band item needs: strings counted as UTF-8 (no pre-encode, saving a large allocation) */
  private static byteLen(b: Uint8Array | string): number {
    return typeof b === "string" ? Buffer.byteLength(b, "utf8") : b.length;
  }

  private async allocSlots(
    blobs: Array<Uint8Array | string>,
    cls: "req" | "resp",
    signal?: AbortSignal,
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
    if (need > this.quota()) {
      return null; // impossible to satisfy: fail now instead of waiting out slotWaitMs
    }
    const deadline = Date.now() + Math.max(0, Math.min(this.opts.slotWaitMs ?? 30_000, MAX_TIMEOUT_MS));
    for (;;) {
      if (this.closed || signal?.aborted) return null;
      this.flushFrees(); // return owed slots first, or the two sides wait on each other
      if (this.canAlloc(cls, need)) {
        const descs: Array<[number, number]> = [];
        for (const b of blobs) {
          if (typeof b === "string") {
            // Strings: encodeInto writes straight into shared memory after reservation (no intermediate buffer)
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
        for (const [slot] of descs) shm.release(slot); // not enough slots: give them all back and wait again
        this.wakeWaiters();
        continue;
      }
      const left = deadline - Date.now();
      if (left <= 0) return null;
      this.slotWaits++;
      const ok = await this.waitSlot(
        left,
        () => this.closed || !!signal?.aborted || this.canAlloc(cls, need),
        signal,
      );
      if (this.closed || signal?.aborted) return null;
      if (!ok && !this.canAlloc(cls, need)) return null;
    }
  }

  /** Args -> (types, 8-byte value area, out-of-band bytes). s/y slots stay empty until reservation patches slot+len. */
  private encParams(p: any[]): {
    types: Uint8Array;
    vals: Uint8Array;
    blobs: Array<Uint8Array | string>;
  } {
    const n = p.length;
    if (n > 255) throw new RpcError(`bad params: ${n} arguments exceed the u8 nargs limit (255)`);
    const types = new Uint8Array(n);
    const vals = new Uint8Array(8 * n);
    const dv = new DataView(vals.buffer);
    const blobs: Array<Uint8Array | string> = [];
    for (let i = 0; i < n; i++) {
      const v = p[i];
      if (typeof v === "string") {
        types[i] = AT.S;
        blobs.push(v); // hand the string to the allocator as-is; encodeInto writes into shm
      } else if (v instanceof RawBytes) {
        types[i] = AT.Y;
        blobs.push(v.bytes);
      } else if (typeof v === "number") {
        // JSON (and Rust's decoder) has no NaN/Infinity; fail fast before reserving any slot.
        if (!Number.isFinite(v)) {
          throw new RpcError(`bad params: arg ${i}: non-finite number ${v}`);
        }
        types[i] = AT.N;
        dv.setFloat64(8 * i, v, true);
      } else if (typeof v === "boolean") {
        types[i] = AT.B;
        dv.setUint32(8 * i, v ? 1 : 0, true);
      } else if (v === null || v === undefined) {
        types[i] = AT.Z;
      } else {
        throw new RpcError(`bad params: arg ${i}: structured values are unsupported; JSON.stringify it and pass a string`);
      }
    }
    return { types, vals, blobs };
  }

  private emitErr(id: number, msg: string) {
    this.queue.push(encRes(id, RT.ERR, 0, 0, msg));
    void this.drain();
  }

  /** Single exit: requests, notifications and responses all leave here, keeping slots and frames in step */
  private async emit(msg: any, signal?: AbortSignal) {
    if (this.closed || signal?.aborted) throw new RpcError("channel closed");

    // ---- request / notification ----
    if (msg.p !== undefined) {
      const { types, vals, blobs } = this.encParams(msg.p);
      if (blobs.length) {
        if (!this.shm) throw new RpcError("strings/bytes require shared memory: set RPC_SHM");
        const descs = await this.allocSlots(blobs, "req", signal);
        if (signal?.aborted) {
          if (descs) for (const [slot] of descs) this.shm!.release(slot);
          throw new RpcError("request aborted");
        }
        if (this.closed) {
          // The channel closed while awaiting slots: hand them back instead of leaking them.
          if (descs) for (const [slot] of descs) this.shm.release(slot);
          throw new RpcError("channel closed");
        }
        if (!descs) {
          const q = this.quota();
          throw new RpcError(
            blobs.length > q
              ? `${blobs.length} string/byte arguments exceed the per-side slot quota of ${q}`
              : "shm slots exhausted: sender waited too long",
          );
        }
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

    // ---- response ----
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
      const text = JSON.stringify(rv, (_key, value) => {
        if (typeof value === "number" && !Number.isFinite(value)) {
          throw new RpcError("bad response: non-finite number");
        }
        return value;
      });
      if (text === undefined) throw new RpcError("bad response: value is not JSON-serializable");
      blob = text;
    }
    let slot = 0;
    let len = 0;
    // `blob` can be an empty string or empty Uint8Array: RT.S/RT.B still require a real slot,
    // otherwise the peer would ACK slot 0 (which may be in use) on a zero-length response.
    if (blob !== null) {
      if (!this.shm) throw new RpcError("strings/bytes require shared memory: set RPC_SHM");
      const descs = await this.allocSlots([blob], "resp");
      if (this.closed) {
        if (descs) this.shm.release(descs[0][0]);
        throw new RpcError("channel closed");
      }
      if (!descs) throw new RpcError("shm slots exhausted: sender waited too long");
      [slot, len] = descs[0];
    }
    this.queue.push(encRes(msg.i, rkind, slot, len));
    void this.drain();
  }

  /** Single writer + batching: coalesce queued frames into one write to cut syscalls */
  private drain(): Promise<void> {
    if (this.draining) return this.drainTask ?? Promise.resolve();
    this.draining = true;
    let done!: () => void;
    const task = new Promise<void>((res) => { done = res; });
    this.drainTask = task;
    void (async () => {
      try {
        // Frames queued before close() (notably a decode-failure ACK flushed right before close)
        // must still go out; otherwise an already-running drain would drop them.
        while (this.queue.length) {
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
          let written = 0;
          while (written < out.length) {
            const w = this.sink.write(out.subarray(written));
            const n = isThenable(w) ? await w : w; // Bun's FileSink returns a Promise<number>
            if (n === undefined) {
              written = out.length; // void means the sink consumed the whole slice
            } else {
              if (!Number.isInteger(n) || n < 0 || n > out.length - written) {
                throw new Error(`sink wrote invalid byte count: ${n}`);
              }
              if (n === 0) throw new Error("sink made no write progress");
              written += n;
            }
          }
          const f = this.sink.flush?.();
          if (isThenable(f)) await f;
        }
      } catch (e) {
        this.close(new RpcError(`write failed: ${(e as Error).message}`));
      } finally {
        this.draining = false;
        this.drainTask = null;
        done();
      }
    })();
    return task;
  }

  /** Wait until every queued frame (including ACKs emitted during shutdown) has reached the sink. */
  async flush(): Promise<void> {
    while (this.draining && this.drainTask) {
      await this.drainTask;
    }
  }

  private close(err: Error, fatal = true) {
    if (this.closed) return;
    this.closed = true;
    this.fatal = fatal;
    if (fatal) console.error(`[rpc] fatal: ${err.message}`);
    for (const [, p] of this.pending) {
      clearTimeout(p.timer);
      p.settle(() => p.rej(err));
    }
    this.pending.clear();
    // Wake handshake waiters too: EOF before HI must not leave waitReady()/call() hanging
    // until the timeout (matching Rust's `ready.send(2)` in `fail_all`).
    for (const w of this.readyWaiters.splice(0)) w(false);
    // Wake slot waiters immediately instead of leaving them until slotWaitMs expires.
    for (const w of this.slotWaiters.splice(0)) w(false);
    // A fatal failure must not leave run() waiting for the peer's next frame / EOF.
    if (fatal) this.abortRead?.();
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

