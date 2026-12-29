//! Bidirectional RPC core: a Peer both issues requests and serves them.
//!
//! Large payloads go through shared memory, small ones inline over the pipe; the choice is fully transparent:
//! handlers always see ordinary serde values.
use std::collections::HashMap;
use std::future::Future;
use std::pin::Pin;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, Mutex, MutexGuard};
use std::time::Duration;

use serde_json::{json, Value};
use tokio::sync::{mpsc, oneshot};

use crate::wire;
use crate::shm::Shm;

/// A handler's return: a plain JSON value, or raw bytes (RT_B, zero-copy on the way back)
pub enum Out {
    Val(Value),
    Bytes(Vec<u8>),
}

impl Out {
    /// Take it as a JSON value. `Bytes` expands into an array of numbers, so prefer `into_bytes` for large payloads
    pub fn into_val(self) -> Value {
        match self {
            Out::Val(v) => v,
            Out::Bytes(b) => Value::Array(b.into_iter().map(|x| json!(x)).collect()),
        }
    }

    /// Take it as raw bytes (a string in `Val` is read as UTF-8)
    pub fn into_bytes(self) -> Vec<u8> {
        match self {
            Out::Bytes(b) => b,
            Out::Val(Value::String(s)) => s.into_bytes(),
            Out::Val(v) => v.to_string().into_bytes(),
        }
    }

    pub fn as_str(&self) -> Option<&str> {
        match self {
            Out::Val(Value::String(s)) => Some(s),
            _ => None,
        }
    }

    pub fn is_bytes(&self) -> bool {
        matches!(self, Out::Bytes(_))
    }
}

impl std::fmt::Display for Out {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Out::Val(v) => write!(f, "{v}"),
            Out::Bytes(b) => write!(f, "<{} bytes>", b.len()),
        }
    }
}

impl std::fmt::Debug for Out {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Out::Val(v) => write!(f, "{v:?}"),
            Out::Bytes(b) => write!(f, "<{} bytes>", b.len()),
        }
    }
}

impl From<Value> for Out {
    fn from(v: Value) -> Self {
        Out::Val(v)
    }
}
impl From<Vec<u8>> for Out {
    fn from(b: Vec<u8>) -> Self {
        Out::Bytes(b)
    }
}
impl From<String> for Out {
    fn from(s: String) -> Self {
        Out::Val(Value::String(s))
    }
}
impl From<&str> for Out {
    fn from(s: &str) -> Self {
        Out::Val(Value::String(s.to_owned()))
    }
}
impl From<i64> for Out {
    fn from(n: i64) -> Self {
        Out::Val(Value::from(n))
    }
}
impl From<bool> for Out {
    fn from(b: bool) -> Self {
        Out::Val(Value::from(b))
    }
}

pub type Fut = Pin<Box<dyn Future<Output = Result<Out, RpcErr>> + Send>>;
pub type Handler = Arc<dyn Fn(Value, Arc<Peer>) -> Fut + Send + Sync>;

/// Errors carry a message only: the ERR frame on the wire has text and no code
#[derive(Debug, Clone)]
pub struct RpcErr {
    pub message: String,
}

impl RpcErr {
    pub fn msg(message: impl Into<String>) -> Self {
        Self { message: message.into() }
    }
    pub fn method_not_found(m: &str) -> Self {
        Self::msg(format!("method not found: {m}"))
    }
    pub fn bad_params(m: impl Into<String>) -> Self {
        Self::msg(format!("bad params: {}", m.into()))
    }
}

impl std::fmt::Display for RpcErr {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(&self.message)
    }
}

impl std::error::Error for RpcErr {}

/// Out-of-band byte placeholder: `peer.call_blob(m, json!({"data": blob_ref(0)}), vec![bytes])`
pub fn blob_ref(idx: usize) -> Value {
    json!({ "bsend": idx })
}

/// JSON has no NaN/Infinity. Traverse iteratively so deeply nested values cannot overflow the stack.
fn finite_json(root: &Value) -> bool {
    let mut stack = vec![root];
    while let Some(v) = stack.pop() {
        match v {
            Value::Number(n) => {
                if !n.as_f64().is_some_and(f64::is_finite) {
                    return false;
                }
            }
            Value::Array(a) => stack.extend(a.iter()),
            Value::Object(o) => stack.extend(o.values()),
            _ => {}
        }
    }
    true
}

/// Argument encoding: positional array -> (types, 8-byte value area, bytes to send out of band).
/// Only five scalar kinds are allowed; stringify structured values before passing them.
struct EncodedArgs {
    types: Vec<u8>,
    vals: Vec<u8>,
    blobs: Vec<Vec<u8>>,
}

fn encode_args(params: &Value, extra: Vec<Vec<u8>>) -> Result<EncodedArgs, RpcErr> {
    let items: Vec<Value> = match params {
        Value::Array(a) => a.clone(),
        Value::Null => Vec::new(),
        v => vec![v.clone()],
    };
    let n = items.len();
    if n > u8::MAX as usize {
        return Err(RpcErr::bad_params(format!("too many arguments ({n}, max 255)")));
    }
    let mut extra: Vec<Option<Vec<u8>>> = extra.into_iter().map(Some).collect();
    let mut e = EncodedArgs { types: vec![0; n], vals: vec![0; 8 * n], blobs: Vec::new() };
    for (i, v) in items.into_iter().enumerate() {
        let off = 8 * i;
        match v {
            Value::String(s) => {
                e.types[i] = wire::AT_S;
                e.blobs.push(s.into_bytes());
            }
            Value::Object(m) if m.len() == 1 && m.contains_key("bsend") => {
                let k = m["bsend"].as_u64().and_then(|k| usize::try_from(k).ok()).ok_or_else(|| {
                    RpcErr::bad_params(format!("arg {i}: blob_ref expects a non-negative integer index"))
                })?;
                let count = extra.len();
                let slot = extra.get_mut(k).ok_or_else(|| {
                    RpcErr::bad_params(format!("arg {i}: blob_ref index {k} out of range ({count} blobs)"))
                })?;
                let bytes = slot.take().ok_or_else(|| {
                    RpcErr::bad_params(format!("arg {i}: blob_ref index {k} used more than once"))
                })?;
                e.types[i] = wire::AT_Y;
                e.blobs.push(bytes);
            }
            Value::Number(num) => {
                let f = num.as_f64().unwrap_or(0.0);
                e.types[i] = wire::AT_N;
                e.vals[off..off + 8].copy_from_slice(&f.to_bits().to_le_bytes());
            }
            Value::Bool(b) => {
                e.types[i] = wire::AT_B;
                let x = if b { 1u32 } else { 0 };
                e.vals[off..off + 4].copy_from_slice(&x.to_le_bytes());
            }
            Value::Null => e.types[i] = wire::AT_Z,
            _ => {
                return Err(RpcErr::bad_params(format!(
                    "arg {i}: structured values are unsupported; JSON.stringify it and pass a string"
                )))
            }
        }
    }
    if let Some(unused) = extra.iter().position(Option::is_some) {
        return Err(RpcErr::bad_params(format!(
            "blob_ref index {unused} was never referenced by params"
        )));
    }
    Ok(e)
}
/// Queue of slots awaiting ack: this side must actually push the ack frame out (retry on failure, kick on new items).
/// Batching until the next outgoing frame is wrong: this side may never send another frame,
/// so the peer can never reclaim its request slots and both sides block once its quota fills.
pub struct FreeQ {
    frees: Mutex<Vec<u32>>,
    flag: AtomicBool,
    tx: mpsc::Sender<Vec<u8>>,
    handle: tokio::runtime::Handle,
}

impl FreeQ {
    fn new(tx: mpsc::Sender<Vec<u8>>, handle: tokio::runtime::Handle) -> Arc<Self> {
        Arc::new(FreeQ { frees: Mutex::new(Vec::new()), flag: AtomicBool::new(false), tx, handle })
    }

    fn push(self: &Arc<Self>, slots: &[u32]) {
        if slots.is_empty() {
            return;
        }
        self.frees.lock().unwrap_or_else(|e| e.into_inner()).extend_from_slice(slots);
        self.kick();
    }

    fn take(&self) -> Vec<u32> {
        let mut g = self.frees.lock().unwrap_or_else(|e| e.into_inner());
        g.drain(..).collect()
    }

    fn kick(self: &Arc<Self>) {
        if self.flag.swap(true, Ordering::SeqCst) {
            return;
        }
        let me = self.clone();
        let handle = me.handle.clone();
        handle.spawn(async move {
            loop {
                let list = me.take();
                if list.is_empty() {
                    me.flag.store(false, Ordering::SeqCst);
                    if me.frees.lock().unwrap_or_else(|e| e.into_inner()).is_empty() {
                        break;
                    }
                    if me.flag.swap(true, Ordering::SeqCst) {
                        break; // already taken by someone else
                    }
                    continue;
                }
                let _ = me.tx.send(crate::wire::build_ack(&list)).await;
            }
        });
    }
}

/// A method registered locally: signature + implementation. The protocol layer knows names and signatures, not business logic.
#[derive(Clone)]
pub struct LocalMethod {
    pub sig: crate::wire::SigEntry,
    pub handler: Handler,
}

pub struct Peer {
    name: &'static str,
    tx: mpsc::Sender<Vec<u8>>,
    /// Wire ids are u32: key by u32 so a response after counter wrap can never match a stale u64 key.
    pending: Mutex<HashMap<u32, oneshot::Sender<Result<Out, RpcErr>>>>,
    next_id: AtomicU64,
    /// Locally declared methods (name -> signature + implementation)
    local: Mutex<HashMap<String, LocalMethod>>,
    /// Read-only globals pushed one-way by the parent in HI (always empty on the child)
    readonly_globals: Mutex<Vec<wire::ReadonlyGlobal>>,
    /// Negotiated union: index equals mi; idx maps name -> mi
    table: Mutex<Vec<String>>,
    idx: Mutex<HashMap<String, u16>>,
    ready: tokio::sync::watch::Sender<u8>,
    ready_rx: tokio::sync::watch::Receiver<u8>,
    default_timeout_ms: std::sync::atomic::AtomicU64,
    /// The reader thread lives outside the runtime, so spawn needs a captured handle
    handle: tokio::runtime::Handle,
    shm: Option<Arc<Shm>>,
    /// Slots awaiting ack (with a fallback retry that pushes the ack frame)
    frees: Arc<FreeQ>,
    /// Wakes senders waiting for slots when one is freed
    slot_notify: tokio::sync::Notify,
    /// How long a sender waits when slots are exhausted
    slot_wait: Duration,
    silent: std::sync::atomic::AtomicBool,
    /// Whether the HI frame has already been sent (late registrations cannot join negotiation)
    hi_sent: AtomicBool,
}

/// Millisecond env setting, saturated so `Instant + timeout` cannot overflow.
fn env_ms(k: &str, default: u64) -> u64 {
    std::env::var(k)
        .ok()
        .and_then(|v| v.parse::<u64>().ok())
        .unwrap_or(default)
        .min(u32::MAX as u64)
}

/// Cap any timeout (env, config or caller-supplied) so tokio's `Instant + timeout` cannot overflow.
fn cap_timeout(d: Duration) -> Duration {
    d.min(Duration::from_millis(u32::MAX as u64))
}

/// Per-side, per-class slot quota: requests and responses each get at most `count/2 - 1`,
/// leaving room for both classes even when one is saturated. `count <= 3` still allows one slot.
fn class_quota(slot_count: usize) -> usize {
    std::cmp::max(1, slot_count.saturating_sub(2) / 2)
}

impl Peer {
    pub fn new(
        name: &'static str,
        cap: usize,
        shm: Option<Arc<Shm>>,
        // id origin: parent starts at 1 (odd), child at 2 (even); each side then increments by 2
        id_start: u64,
    ) -> (Arc<Peer>, mpsc::Receiver<Vec<u8>>) {
        let (tx, rx) = mpsc::channel::<Vec<u8>>(cap);
        let frees_q = FreeQ::new(tx.clone(), tokio::runtime::Handle::current());
        // 0 = pending, 1 = negotiated, 2 = closed (EOF / protocol error)
        let (ready, ready_rx) = tokio::sync::watch::channel(0u8);
        let peer = Arc::new(Peer {
            name,
            tx,
            pending: Mutex::new(HashMap::new()),
            next_id: AtomicU64::new(id_start),
            local: Mutex::new(HashMap::new()),
            readonly_globals: Mutex::new(Vec::new()),
            table: Mutex::new(Vec::new()),
            idx: Mutex::new(HashMap::new()),
            ready,
            ready_rx,
            default_timeout_ms: std::sync::atomic::AtomicU64::new(env_ms("BUN_BRIDGE_TIMEOUT_MS", 20_000)),
            handle: tokio::runtime::Handle::current(),
            frees: frees_q,
            slot_notify: tokio::sync::Notify::new(),
            slot_wait: Duration::from_millis(env_ms("RPC_SHM_WAIT_MS", 30_000)),
            shm,
            silent: std::sync::atomic::AtomicBool::new(false),
            hi_sent: AtomicBool::new(false),
        });
        (peer, rx)
    }

    // ---------------- method table: registration + startup negotiation ----------------
    /// Register a method. params/ret serve only startup signature checks with the peer; runtime encoding is self-describing.
    /// Must be called before `start()` (HI), otherwise the peer never learns the name and calls fail.
    pub fn register(&self, name: &str, params: &str, ret: &str, handler: Handler) -> Result<(), RpcErr> {
        // HI length fields are u16 and the method-name budget is 4096 bytes (see design section 4).
        if name.is_empty() || name.len() > 4096 {
            return Err(RpcErr::msg(format!(
                "invalid method name length {} (expected 1..=4096 bytes)",
                name.len()
            )));
        }
        if params.len() > 4096 || ret.len() != 1 {
            return Err(RpcErr::msg("method signature too long or return signature is not one byte"));
        }
        if !params.bytes().all(|c| matches!(c, b's' | b'y' | b'n' | b'b' | b'z')) {
            return Err(RpcErr::msg(format!("invalid param signature `{params}`")));
        }
        if !matches!(ret.as_bytes()[0], b's' | b'j' | b'b' | b'v') {
            return Err(RpcErr::msg(format!("invalid return signature `{ret}`")));
        }
        let sig = crate::wire::SigEntry {
            name: name.to_owned(),
            params: params.to_owned(),
            ret: ret.to_owned(),
        };
        // The same lock guards `hi_sent` transition in start(), so a registration cannot slip
        // between the HI snapshot and the flag flip and then be silently omitted from the wire.
        let mut local = self.local.lock().unwrap_or_else(|e| e.into_inner());
        if self.hi_sent.load(Ordering::Acquire) {
            return Err(RpcErr::msg(format!(
                "cannot register `{name}` after HI; declare parent methods in start_with_setup before HI"
            )));
        }
        if local.contains_key(name) {
            return Err(RpcErr::msg(format!("duplicate local method: `{name}`")));
        }
        local.insert(name.to_owned(), LocalMethod { sig, handler });
        Ok(())
    }

    /// Locally declared method table (the HI frame payload)
    fn local_table(&self) -> Vec<crate::wire::SigEntry> {
        let mut v: Vec<_> = self
            .local
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .values()
            .map(|m| m.sig.clone())
            .collect();
        v.sort_by(|a, b| crate::methods::cmp_js_str(&a.name, &b.name));
        v
    }

    /// Push a read-only global variable to the child during HI negotiation.
    /// Parent-only and one-way: must be set before `start()`, and the child verifies both the
    /// read-only flag and that none of its JS/TS sources reassign the variable.
    pub fn set_readonly_global(
        &self,
        name: impl Into<String>,
        value: serde_json::Value,
    ) -> Result<(), RpcErr> {
        let name = name.into();
        if self.hi_sent.load(Ordering::Acquire) {
            return Err(RpcErr::msg(format!(
                "cannot set readonly global `{name}` after HI; pass it in start_with_setup or BridgeConfig"
            )));
        }
        if !wire::valid_global_name(&name) {
            return Err(RpcErr::msg(format!("invalid readonly global name: `{name}`")));
        }
        if !finite_json(&value) {
            return Err(RpcErr::msg(format!("non-finite number in readonly global `{name}`")));
        }
        let encoded = serde_json::to_vec(&value)
            .map_err(|e| RpcErr::msg(format!("readonly global `{name}` is not JSON: {e}")))?;
        if encoded.len() > wire::MAX_GLOBAL_VALUE {
            return Err(RpcErr::msg(format!(
                "readonly global `{name}` value too large ({} > {} bytes)",
                encoded.len(),
                wire::MAX_GLOBAL_VALUE
            )));
        }
        let mut globals = self
            .readonly_globals
            .lock()
            .unwrap_or_else(|e| e.into_inner());
        // Re-check under the same lock start() uses to freeze the HI payload.
        if self.hi_sent.load(Ordering::Acquire) {
            return Err(RpcErr::msg(format!(
                "cannot set readonly global `{name}` after HI; pass it in start_with_setup or BridgeConfig"
            )));
        }
        if globals.iter().any(|g| g.name == name) {
            return Err(RpcErr::msg(format!("duplicate readonly global: `{name}`")));
        }
        if globals.len() >= wire::MAX_GLOBALS {
            return Err(RpcErr::msg(format!("too many readonly globals (max {})", wire::MAX_GLOBALS)));
        }
        let total: usize = globals
            .iter()
            .map(|g| serde_json::to_vec(&g.value).map(|v| v.len()).unwrap_or(0))
            .sum::<usize>()
            + encoded.len();
        if total > wire::MAX_GLOBALS_TOTAL {
            return Err(RpcErr::msg(format!(
                "readonly globals total exceeds {} bytes",
                wire::MAX_GLOBALS_TOTAL
            )));
        }
        globals.push(wire::ReadonlyGlobal {
            name,
            ro: wire::GLOBAL_RO,
            value,
        });
        globals.sort_by(|a, b| crate::methods::cmp_js_str(&a.name, &b.name));
        Ok(())
    }

    /// Snapshot of the read-only globals that will be sent in HI.
    pub fn readonly_globals(&self) -> Vec<wire::ReadonlyGlobal> {
        self.readonly_globals
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .clone()
    }

    /// Default timeout in milliseconds; used by `call`, `notify` and the handshake.
    pub fn set_default_timeout(&self, d: Duration) {
        // Saturate instead of truncating u128 -> u64, and cap so `Instant + timeout` cannot overflow.
        let ms = u64::try_from(cap_timeout(d).as_millis()).unwrap_or(u64::MAX);
        self.default_timeout_ms
            .store(ms, std::sync::atomic::Ordering::Relaxed);
    }

    fn default_timeout(&self) -> Duration {
        Duration::from_millis(
            self.default_timeout_ms
                .load(std::sync::atomic::Ordering::Relaxed),
        )
    }

    pub fn method_table(&self) -> Vec<String> {
        self.table.lock().unwrap_or_else(|e| e.into_inner()).clone()
    }

    /// Send HI: once by the parent after spawn, once by the child before its read loop
    pub fn start(&self) {
        // Freeze registrations and readonly globals atomically with the HI snapshot. Holding both
        // locks in a fixed order makes register()/set_readonly_global() racing with start() either
        // join the frame or fail explicitly; neither can succeed and then be silently omitted.
        let (table, globals) = {
            let local = self.local.lock().unwrap_or_else(|e| e.into_inner());
            let globals_guard = self.readonly_globals.lock().unwrap_or_else(|e| e.into_inner());
            if self.hi_sent.swap(true, Ordering::AcqRel) {
                drop(globals_guard);
                drop(local);
                self.shutdown("HI already sent");
                return;
            }
            let mut table: Vec<crate::wire::SigEntry> = local
                .values()
                .map(|m| m.sig.clone())
                .collect();
            table.sort_by(|a, b| crate::methods::cmp_js_str(&a.name, &b.name));
            (table, globals_guard.clone())
        };
        match crate::wire::build_hi_with_globals(&table, &globals) {
            Ok(frame) => {
                if self.tx.try_send(frame).is_err() {
                    self.shutdown("cannot enqueue HI frame: outgoing queue full");
                }
            }
            Err(e) => self.shutdown(&format!("cannot build HI frame: {e}")),
        }
    }

    /// Wait for negotiation to finish (every business call passes through here)
    async fn await_ready(&self) -> Result<(), RpcErr> {
        self.await_ready_with(self.default_timeout()).await
    }

    async fn await_ready_with(&self, timeout: Duration) -> Result<(), RpcErr> {
        let timeout = cap_timeout(timeout);
        let mut rx = self.ready_rx.clone();
        let wait = async {
            loop {
                match *rx.borrow() {
                    1 => return Ok(()),
                    2 => return Err(RpcErr::msg("channel closed")),
                    _ => {}
                }
                if rx.changed().await.is_err() {
                    return Err(RpcErr::msg("channel closed"));
                }
            }
        };
        tokio::time::timeout(timeout, wait)
            .await
            .map_err(|_| RpcErr::msg(format!("handshake timeout after {timeout:?}")))?
    }

    /// Wait for negotiation (the parent may await once after startup to confirm the table)
    pub async fn wait_ready(&self) -> Result<(), RpcErr> {
        self.await_ready().await
    }

    /// Peer method table received: build the union and verify signatures
    fn on_hi(&self, peer: Vec<crate::wire::SigEntry>) {
        let mine = self.local_table();
        // Never use a nested scan here: a 32k x 32k table would block the reader thread for seconds.
        let mut peer_names = std::collections::HashSet::with_capacity(peer.len());
        if peer.iter().any(|e| !wire::valid_sig_entry(e) || !peer_names.insert(e.name.as_str())) {
            self.shutdown("invalid or duplicate method in peer HI");
            return;
        }
        // Cross-side duplicates are rejected below; after that the union size is exactly the sum.
        // Never let build_index truncate a too-large union into a seemingly successful negotiation.
        if mine.len() + peer.len() > u16::MAX as usize {
            self.shutdown("too many methods for u16 mi");
            return;
        }
        // Hard rule: a method name belongs to exactly one side. A duplicate means ambiguous ownership, so fail the link.
        if let Some(dup) = mine.iter().find(|m| peer_names.contains(m.name.as_str())) {
            self.shutdown(&format!(
                "duplicate method: {} implemented on both sides",
                dup.name
            ));
            return;
        }
        let (table, idx) = crate::methods::build_index(&mine, &peer);
        *self.table.lock().unwrap_or_else(|e| e.into_inner()) = table;
        *self.idx.lock().unwrap_or_else(|e| e.into_inner()) = idx;
        let _ = self.ready.send(1);
        eprintln!("[{}] method table negotiated: {} → {:?}", self.name, self.method_table().len(), self.method_table());
    }

    // ---------------- send ----------------
    /// Send a regular frame (length prefix already included)
    async fn send_frame(&self, frame: Vec<u8>) -> bool {
        // The reader is gone after shutdown, so anything pushed into `tx` would never be read and
        // any slots reserved for this frame would leak. Fail before enqueueing; callers reclaim slots.
        if *self.ready_rx.borrow() == 2 {
            return false;
        }
        self.tx.send(frame).await.is_ok()
    }

    /// Request / notification: encode args into (types, 8-byte area, out-of-band bytes), reserve slots, then patch slot+len
    async fn send_call(
        &self,
        kind: u8,
        mi: u16,
        id: u32,
        params: &Value,
        extra: Vec<Vec<u8>>,
        deadline: tokio::time::Instant,
    ) -> Result<(), RpcErr> {
        let mut e = encode_args(params, extra)?;
        let mut reserved: Vec<(u32, u32)> = Vec::new();
        if !e.blobs.is_empty() {
            let shm = self.shm.as_ref().ok_or_else(|| {
                RpcErr::msg("strings/bytes require shared memory: set RPC_SHM")
            })?;
            let quota = class_quota(shm.slot_count());
            if let Some(big) = e.blobs.iter().find(|b| b.len() > shm.slot_size()) {
                return Err(RpcErr::bad_params(format!(
                    "blob {} > slot {}: raise RPC_SHM_SLOT",
                    big.len(),
                    shm.slot_size()
                )));
            }
            if e.blobs.len() > quota {
                // Otherwise alloc_slots can never succeed and the caller would hang until slot_wait.
                return Err(RpcErr::bad_params(format!(
                    "{} string/byte arguments exceed the per-side slot quota of {quota}",
                    e.blobs.len()
                )));
            }
            let descs = self.alloc_slots(&e.blobs, true, deadline).await.ok_or_else(|| {
                eprintln!(
                    "[{}] shm slots exhausted: wait deadline reached (slot_wait={:?}, free={}/{}, held req={} resp={}, blobs={})",
                    self.name,
                    self.slot_wait,
                    shm.free_count(),
                    shm.slot_count(),
                    shm.held_count(Some(true)),
                    shm.held_count(Some(false)),
                    e.blobs.len(),
                );
                RpcErr::msg("shm slots exhausted: sender waited too long")
            })?;
            let mut k = 0usize;
            for i in 0..e.types.len() {
                if e.types[i] == wire::AT_S || e.types[i] == wire::AT_Y {
                    let (slot, len) = descs[k];
                    k += 1;
                    e.vals[8 * i..8 * i + 4].copy_from_slice(&slot.to_le_bytes());
                    e.vals[8 * i + 4..8 * i + 8].copy_from_slice(&len.to_le_bytes());
                }
            }
            reserved = descs;
        }
        let release_local = |shm: &crate::shm::Shm, tag: &str| {
            for (slot, _) in &reserved {
                shm.release_tagged(*slot, tag);
            }
        };
        let frame = match wire::build_call(kind, mi, id, &e.types, &e.vals) {
            Ok(f) => f,
            Err(err) => {
                if let Some(shm) = &self.shm {
                    release_local(shm, "send_call.build_failed");
                }
                return Err(RpcErr::bad_params(err));
            }
        };
        if self.send_frame(frame).await {
            Ok(())
        } else {
            // The peer never received the frame, so it cannot ack our slots: reclaim them locally.
            if let Some(shm) = &self.shm {
                release_local(shm, "send_call.failed");
            }
            Err(RpcErr::msg("send failed"))
        }
    }

    /// Response: strings use RS, everything else uses RJ (JSON text), errors are inlined
    async fn send_res(&self, id: u32, r: Result<Out, RpcErr>) -> bool {
        let (rkind, blob, msg) = match r {
            Err(e) => (wire::RT_ERR, None, e.message.into_bytes()),
            Ok(Out::Bytes(b)) => (wire::RT_B, Some(b), Vec::new()),
            Ok(Out::Val(Value::String(s))) => (wire::RT_S, Some(s.into_bytes()), Vec::new()),
            Ok(Out::Val(Value::Null)) => (wire::RT_NONE, None, Vec::new()),
            Ok(Out::Val(v)) => (
                wire::RT_J,
                Some(serde_json::to_vec(&v).unwrap_or_else(|_| b"null".to_vec())),
                Vec::new(),
            ),
        };

        let Some(blob) = blob else {
            return self.send_frame(wire::build_res(id, rkind, 0, 0, &msg)).await;
        };
        if self.shm.is_none() {
            let m = "string/byte responses require shared memory";
            return self
                .send_frame(wire::build_res(id, wire::RT_ERR, 0, 0, m.as_bytes()))
                .await;
        }
        let blob_len = blob.len();
        let Some(descs) = self
            .alloc_slots(&[blob], false, tokio::time::Instant::now() + self.slot_wait)
            .await
        else {
            let cap = self.shm.as_ref().map(|s| s.slot_size()).unwrap_or(0);
            let m = if blob_len > cap {
                format!("response blob {blob_len} > slot {cap}: raise RPC_SHM_SLOT")
            } else {
                "shm slots exhausted: response waited too long".to_string()
            };
            return self
                .send_frame(wire::build_res(id, wire::RT_ERR, 0, 0, m.as_bytes()))
                .await;
        };
        let (slot, len) = descs[0];
        if self.send_frame(wire::build_res(id, rkind, slot, len, &msg)).await {
            true
        } else {
            // No frame reached the peer, so no ack will come: reclaim our local slot.
            if let Some(shm) = &self.shm {
                shm.release_tagged(slot, "send_res.failed");
            }
            false
        }
    }

    /// Reserve all slots or none before writing; timing out returns None (never falls back to inline)
    async fn alloc_slots(
        &self,
        blobs: &[Vec<u8>],
        is_req: bool,
        deadline: tokio::time::Instant,
    ) -> Option<Vec<(u32, u32)>> {
        let shm = self.shm.as_ref()?;
        if blobs.is_empty() {
            return Some(Vec::new());
        }
        for b in blobs {
            if b.len() > shm.slot_size() {
                return None;
            }
        }
        // Per-side, per-class quota: requests and responses each <= count/2-1, total <= count-2,
        // so a saturated request quota still leaves room to answer, and nested calls cannot deadlock.
        let quota = class_quota(shm.slot_count());
        let need = blobs.len();
        if need > quota {
            return None; // impossible to satisfy; never wait for the slot timeout
        }
        loop {
            if *self.ready_rx.borrow() == 2 {
                return None;
            }
            let ok = shm.free_count() >= need
                && quota.saturating_sub(shm.held_count(Some(is_req))) >= need;
            if ok {
                if let Some(descs) = shm.alloc_batch(blobs, is_req, quota) {
                    return Some(descs);
                }
                // Another sender took the slots first; retry on the next wakeup.
                continue;
            }
            let left = deadline.saturating_duration_since(tokio::time::Instant::now());
            if left.is_zero() {
                return None;
            }
            // Watch for shutdown alongside slot notifications: `notify_waiters()` alone can be
            // missed if shutdown happens before `Notified` is first polled, while `watch::changed`
            // fires for a state change that occurred after `rx` was cloned.
            let mut rx = self.ready_rx.clone();
            let fut = self.slot_notify.notified();
            tokio::pin!(fut);
            // Register the waiter before checking availability: `notify_waiters()` only wakes
            // waiters already registered, and `notified()` does not register until polled.
            // Without `enable()`, a release between the check below and the first poll is lost
            // and the caller sleeps until the deadline even though a slot is free.
            fut.as_mut().enable();
            let now_ok = shm.free_count() >= need
                && quota.saturating_sub(shm.held_count(Some(is_req))) >= need;
            if now_ok || *rx.borrow() == 2 {
                continue;
            }
            let wait = async {
                tokio::select! {
                    _ = &mut fut => {}
                    _ = rx.changed() => {}
                }
            };
            if tokio::time::timeout_at(deadline, wait).await.is_err() {
                return None;
            }
        }
    }

    pub async fn call(&self, method: &str, params: Value) -> Result<Out, RpcErr> {
        self.call_with_timeout(method, params, self.default_timeout()).await
    }

    pub async fn call_blob(
        &self,
        method: &str,
        params: Value,
        blobs: Vec<Vec<u8>>,
    ) -> Result<Out, RpcErr> {
        self.call_inner(method, params, blobs, self.default_timeout()).await
    }

    pub async fn call_with_timeout(
        &self,
        method: &str,
        params: Value,
        timeout: Duration,
    ) -> Result<Out, RpcErr> {
        self.call_inner(method, params, Vec::new(), timeout).await
    }

    async fn call_inner(
        &self,
        method: &str,
        params: Value,
        blobs: Vec<Vec<u8>>,
        timeout: Duration,
    ) -> Result<Out, RpcErr> {
        // One timeout budget covers both handshake and response wait; restarting the clock after HI
        // would let a single call take up to twice the caller's timeout.
        let timeout = cap_timeout(timeout);
        let started = tokio::time::Instant::now();
        self.await_ready_with(timeout).await?;
        let left = timeout.saturating_sub(started.elapsed());
        if left.is_zero() {
            return Err(RpcErr::msg(format!("timeout after {:?}: {method}", timeout)));
        }
        let mi = self
            .idx
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .get(method)
            .copied()
            .ok_or_else(|| RpcErr::msg(format!("method not in table: {method}")))?;
        self.call_mi_inner(mi, params, blobs, left, method).await
    }

    /// Call by method index (for probing a missing peer `mi` in tests; business code uses `call`)
    pub async fn call_mi(&self, mi: u16, params: Value, timeout: Duration) -> Result<Out, RpcErr> {
        let label = format!("mi={mi}");
        self.call_mi_inner(mi, params, Vec::new(), timeout, &label)
            .await
    }

    /// Reserve a wire id without overwriting a still-pending call after the u32 counter wraps.
    /// At most `pending.len() + 1` probes are needed: only that many ids of this parity can be occupied.
    fn reserve_call_id(
        &self,
        otx: oneshot::Sender<Result<Out, RpcErr>>,
    ) -> Result<u32, RpcErr> {
        let mut pending = self.pending();
        for _ in 0..=pending.len() {
            let id = self.next_id.fetch_add(2, Ordering::Relaxed) as u32;
            if !pending.contains_key(&id) {
                pending.insert(id, otx);
                return Ok(id);
            }
        }
        Err(RpcErr::msg("no free request id (pending table saturated)"))
    }

    async fn call_mi_inner(
        &self,
        mi: u16,
        params: Value,
        blobs: Vec<Vec<u8>>,
        timeout: Duration,
        label: &str,
    ) -> Result<Out, RpcErr> {
        let timeout = cap_timeout(timeout);
        // ids: parent odd (1,3,5...), child even (2,4,6...); wrap in u32 so the pending key
        // always matches the truncated u32 `id` carried by the wire frame.
        let (otx, orx) = oneshot::channel();
        let id = self.reserve_call_id(otx)?;
        // The caller's deadline also bounds slot allocation, so a saturated arena cannot make a
        // short call hang for the full 30s `slot_wait` before the response timeout even starts.
        let deadline = tokio::time::Instant::now() + timeout;
        if let Err(e) = self
            .send_call(wire::KIND_REQ, mi, id, &params, blobs, deadline)
            .await
        {
            self.pending().remove(&id);
            return Err(if deadline <= tokio::time::Instant::now() {
                RpcErr::msg(format!("timeout after {:?}: {label}", timeout))
            } else {
                e
            });
        }
        match tokio::time::timeout_at(deadline, orx).await {
            Ok(Ok(r)) => r,
            Ok(Err(_)) => {
                self.pending().remove(&id);
                Err(RpcErr::msg("channel closed"))
            }
            Err(_) => {
                self.pending().remove(&id); // a late response is silently dropped
                Err(RpcErr::msg(format!("timeout after {:?}: {label}", timeout)))
            }
        }
    }

    pub async fn notify(&self, method: &str, params: Value) -> bool {
        if self.await_ready().await.is_err() {
            return false;
        }
        let mi = self
            .idx
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .get(method)
            .copied();
        let Some(mi) = mi else {
            eprintln!("[{}] notify: method not in table: {method}", self.name);
            return false;
        };
        self.send_call(
            wire::KIND_NOTI,
            mi,
            0,
            &params,
            Vec::new(),
            tokio::time::Instant::now() + self.slot_wait,
        )
        .await
        .is_ok()
    }

    /// Whether the endpoint has been shut down (EOF / protocol error / owner drop).
    pub(crate) fn is_closed(&self) -> bool {
        *self.ready_rx.borrow() == 2
    }

    /// Push pending acks after every processed frame: waiting for the next outgoing frame is not allowed,
    /// otherwise two sides waiting on slots never emit the ack that frees them (all 12 peer slots held, zero local).
    fn kick_frees(&self) {
        self.frees.kick();
    }

    /// Free slots. Runs on the reader thread and uses blocking_send: waiting beats dropping (a drop leaks the slot forever)
    fn free_slots_blocking(&self, slots: &[u32]) {
        if slots.is_empty() {
            return;
        }
        self.frees.push(slots);
    }

    /// Reader entry: one frame (4-byte length prefix already stripped)
    pub fn dispatch(self: &Arc<Self>, body: Vec<u8>) {
        let Some(h) = wire::parse_hdr(&body) else {
            self.shutdown("short frame");
            return;
        };
        match h.kind {
            wire::KIND_HI => {
                if *self.ready_rx.borrow() != 0 {
                    self.shutdown("duplicate HI frame after negotiation");
                    return;
                }
                let Some(peer_table) = wire::parse_hi(&body) else {
                    self.shutdown("bad hi frame");
                    return;
                };
                self.on_hi(peer_table);
            }
            wire::KIND_ACK => {
                let Some(slots) = wire::parse_ack(&body) else {
                    self.shutdown("bad ack frame");
                    return;
                };
                if let Some(shm) = &self.shm {
                    for slot in &slots {
                        shm.release_tagged(*slot, "peer.ack");
                    }
                }
                // Freeing a peer slot must wake local waiters, or they sleep until timeout
                self.slot_notify.notify_waiters();
            }
            wire::KIND_RES => {
                let Some(r) = wire::parse_res(&body) else {
                    self.shutdown("short res");
                    return;
                };
                // Fail closed on a response whose slot cannot be read before it is ACKed,
                // matching the strict AT_S/AT_Y argument validation in decode_args.
                if matches!(r.rkind, wire::RT_S | wire::RT_J | wire::RT_B)
                    && self.shm.as_ref().map_or(true, |s| s.view(r.slot, r.len).is_none())
                {
                    self.shutdown("bad response slot");
                    return;
                }
                self.on_response(h.id as u64, &r);
            }
            wire::KIND_REQ | wire::KIND_NOTI => {
                let mut deferred: Vec<u32> = Vec::new();
                let params = match self.decode_args(&h, &body, &mut deferred) {
                    Ok(p) => p,
                    Err(e) => {
                        eprintln!("[{}] parse error: {}", self.name, e.message);
                        self.free_slots_blocking(&deferred);
                        if h.kind == wire::KIND_REQ {
                            let me = self.clone();
                            let hd = me.handle.clone();
                            let id = h.id;
                            hd.spawn(async move {
                                me.send_res(id, Err(RpcErr::msg("bad payload")))
                                    .await;
                            });
                        }
                        return;
                    }
                };
                match h.kind {
                    wire::KIND_REQ => {
                        let name = self
                            .table
                            .lock()
                            .unwrap_or_else(|e| e.into_inner())
                            .get(h.mi as usize)
                            .cloned();
                        let Some(name) = name else {
                            let me = self.clone();
                            let hd = me.handle.clone();
                            let id = h.id;
                            hd.spawn(async move {
                                me.free_slots_blocking(&deferred);
                                me.send_res(id, Err(RpcErr::method_not_found(&format!("mi={}", h.mi))))
                                    .await;
                            });
                            return;
                        };
                        let me = self.clone();
                        self.handle.spawn(async move {
                            me.on_request(h.id, name.to_owned(), params, deferred).await
                        });
                    }
                    _ => {
                        let name = self
                            .table
                            .lock()
                            .unwrap_or_else(|e| e.into_inner())
                            .get(h.mi as usize)
                            .cloned();
                        let Some(name) = name else {
                            self.free_slots_blocking(&deferred);
                            return;
                        };
                        let me = self.clone();
                        self.handle.spawn(async move {
                            me.on_notify(name.to_owned(), params, deferred).await
                        });
                    }
                }
            }
            _ => self.shutdown("bad frame kind"),
        }
    }

    /// Fixed header + value area -> argument array. Byte args become {"blob":[slot,len]} views recorded in deferred.
    /// On any error, every peer slot claimed while decoding is returned to `deferred` so `dispatch` ACKs it
    /// instead of leaking it until the peer exhausts its slot quota.
    fn decode_args(
        &self,
        h: &wire::Hdr,
        body: &[u8],
        deferred: &mut Vec<u32>,
    ) -> Result<Value, RpcErr> {
        let n = h.nargs as usize;
        let vals = wire::HEAD;
        let types_at = vals + 8 * n;
        if body.len() != types_at + n {
            return Err(RpcErr::msg("args frame length mismatch"));
        }
        let types = &body[types_at..types_at + n];
        // Claim every shm slot in this frame up front: if any argument fails to decode,
        // `dispatch` ACKs all of them instead of leaking slots from unvisited arguments.
        let mut seen = std::collections::HashSet::new();
        let mut shared = std::collections::HashSet::new();
        for i in 0..n {
            if matches!(types[i], wire::AT_S | wire::AT_Y) {
                let off = vals + 8 * i;
                let slot = u32::from_le_bytes(body[off..off + 4].try_into().unwrap());
                deferred.push(slot);
                if !seen.insert(slot) {
                    shared.insert(slot); // another argument (possibly AT_Y) still holds a view
                }
            }
        }
        // One slot must be ACKed once even if a frame references it in several arguments.
        deferred.sort_unstable();
        deferred.dedup();
        let mut strings: Vec<u32> = Vec::new();
        let res = self.decode_args_inner(body, types, &shared, &mut strings);
        match res {
            Ok(v) => {
                deferred.retain(|s| !strings.contains(s));
                self.free_slots_blocking(&strings); // return string slots as soon as decoding is done
                Ok(v)
            }
            Err(e) => Err(e), // every claimed slot stays in `deferred` for dispatch to ACK
        }
    }

    fn decode_args_inner(
        &self,
        body: &[u8],
        types: &[u8],
        shared: &std::collections::HashSet<u32>,
        strings: &mut Vec<u32>,
    ) -> Result<Value, RpcErr> {
        let n = types.len();
        let vals = wire::HEAD;
        let mut out = Vec::with_capacity(n);
        for i in 0..n {
            let off = vals + 8 * i;
            let slot = u32::from_le_bytes(body[off..off + 4].try_into().unwrap());
            let len = u32::from_le_bytes(body[off + 4..off + 8].try_into().unwrap());
            match types[i] {
                wire::AT_S => {
                    let shm = self
                        .shm
                        .as_ref()
                        .ok_or_else(|| RpcErr::msg("string but no shm"))?;
                    let bytes = shm
                        .view(slot, len)
                        .ok_or_else(|| RpcErr::msg("bad string slot"))?;
                    let text = std::str::from_utf8(bytes)
                        .map_err(|e| RpcErr::msg(format!("s not utf-8: {e}")))?
                        .to_owned();
                    // Only free a string slot immediately when no other argument holds a view into it;
                    // otherwise the peer could reuse the slot while an AT_Y argument is still in use.
                    if !shared.contains(&slot) {
                        strings.push(slot);
                    }
                    out.push(Value::String(text));
                }
                wire::AT_Y => {
                    // Validate the peer slot now, matching ts/rpc.ts: an out-of-range byte slot
                    // must fail the frame instead of reaching a handler as a broken `{"blob":...}`.
                    let shm = self
                        .shm
                        .as_ref()
                        .ok_or_else(|| RpcErr::msg("bytes but no shm"))?;
                    if shm.view(slot, len).is_none() {
                        return Err(RpcErr::msg("bad bytes slot"));
                    }
                    out.push(json!({ "blob": [slot, len] }));
                }
                wire::AT_N => {
                    // JS has only numbers: restore integral values as i64, keep the rest as f64.
                    // Otherwise `as_i64()` sees 3.0 as a float and rejects it with bad params.
                    let bits = u64::from_le_bytes(body[off..off + 8].try_into().unwrap());
                    let f = f64::from_bits(bits);
                    // JSON has no NaN/Infinity; serde_json would silently turn them into null.
                    if !f.is_finite() {
                        return Err(RpcErr::msg(format!("arg {i}: non-finite number {f}")));
                    }
                    let n = if f.fract() == 0.0 && f.abs() < 9.007_199_254_740_992e15 {
                        json!(f as i64)
                    } else {
                        json!(f)
                    };
                    out.push(n);
                }
                wire::AT_B => out.push(json!(slot != 0)),
                wire::AT_Z => out.push(Value::Null),
                other => {
                    return Err(RpcErr::msg(format!("bad arg type {other}")))
                }
            }
        }
        Ok(Value::Array(out))
    }

    pub fn blob<'a>(&'a self, v: &Value) -> Option<&'a [u8]> {
        let a = v.get("blob")?.as_array()?;
        let slot = u32::try_from(a.first()?.as_u64()?).ok()?;
        let len = u32::try_from(a.get(1)?.as_u64()?).ok()?;
        self.shm.as_ref()?.view(slot, len)
    }

    fn release_res_slot(&self, r: &wire::Res) {
        // Every response slot lives in the peer region; ACK it on all paths (including errors and
        // no-pending). Slots are 0-based, so slot 0 is a valid slot for RT_S/RT_J/RT_B; RT_NONE
        // and RT_ERR only carry no slot when their slot field is 0.
        let has_slot = r.slot != 0
            || (r.rkind != wire::RT_NONE && r.rkind != wire::RT_ERR);
        if has_slot {
            self.free_slots_blocking(&[r.slot]);
            self.kick_frees();
        }
    }

    fn decode_res(&self, r: &wire::Res) -> Result<Out, RpcErr> {
        if r.rkind == wire::RT_ERR {
            return Err(RpcErr::msg(String::from_utf8_lossy(r.msg).into_owned()));
        }
        if r.rkind == wire::RT_NONE {
            return Ok(Out::Val(Value::Null));
        }
        let shm = self.shm.as_ref().ok_or_else(|| RpcErr::msg("response but no shm"))?;
        let view = shm.view(r.slot, r.len).ok_or_else(|| RpcErr::msg("bad response slot"))?;
        match r.rkind {
            wire::RT_S => std::str::from_utf8(view)
                .map(|s| Out::Val(Value::String(s.to_owned())))
                .map_err(|e| RpcErr::msg(format!("res not utf-8: {e}"))),
            wire::RT_J => serde_json::from_slice::<Value>(view)
                .map(Out::Val)
                .map_err(|e| RpcErr::msg(format!("res not json: {e}"))),
            // Raw byte response: one copy across regions; size is bounded by the slot limit (no extra threshold)
            wire::RT_B => Ok(Out::Bytes(view.to_vec())),
            other => Err(RpcErr::msg(format!("unknown rkind {other}"))),
        }
    }

    fn on_response(&self, id: u64, r: &wire::Res) {
        if let Some(tx) = self.pending().remove(&(id as u32)) {
            let out = self.decode_res(r);
            let _ = tx.send(out);
        }
        self.release_res_slot(r);
    }

    /// Run a user handler without letting a panic strand the request's shared-memory slots.
    /// The panic is converted into an ordinary RPC error, so the caller gets a response instead
    /// of waiting for its timeout and the peer's slots are ACKed by the normal finally path.
    async fn run_handler(
        handler: Handler,
        params: Value,
        peer: Arc<Peer>,
    ) -> Result<Out, RpcErr> {
        let mut fut: Option<Fut> = None;
        let mut handler = Some(handler);
        let mut params = Some(params);
        let mut peer = Some(peer);
        std::future::poll_fn(move |cx| {
            let polled = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
                if fut.is_none() {
                    fut = Some(handler.take().unwrap()(params.take().unwrap(), peer.take().unwrap()));
                }
                fut.as_mut().unwrap().as_mut().poll(cx)
            }));
            match polled {
                Ok(std::task::Poll::Ready(result)) => std::task::Poll::Ready(result),
                Ok(std::task::Poll::Pending) => std::task::Poll::Pending,
                Err(_) => std::task::Poll::Ready(Err(RpcErr::msg("handler panicked"))),
            }
        })
        .await
    }

    async fn on_request(
        self: Arc<Self>,
        id: u32,
        method: String,
        params: Value,
        deferred: Vec<u32>,
    ) {
        let handler = self
            .local
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .get(&method)
            .map(|m| m.handler.clone());
        let result = match handler {
            Some(h) => Self::run_handler(h, params, self.clone()).await,
            None => Err(RpcErr::method_not_found(&method)),
        };
        self.free_slots_blocking(&deferred); // handler returned, byte views are no longer referenced
        let _ = self.send_res(id, result).await;
    }

    async fn on_notify(self: Arc<Self>, method: String, params: Value, deferred: Vec<u32>) {
        let h = self
            .local
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .get(&method)
            .map(|m| m.handler.clone());
        if let Some(h) = h {
            let _ = Self::run_handler(h, params, self.clone()).await;
        }
        self.free_slots_blocking(&deferred);
    }

    /// Wake every pending call when the channel closes
    /// Silence further `fatal:` logs (used on the normal teardown path)
    pub fn silence(&self) {
        self.silent.store(true, std::sync::atomic::Ordering::Relaxed);
    }

    /// Close quietly (normal teardown: no `fatal:` log, but the reason is visible when not silenced)
    pub fn shutdown_quiet(&self, reason: &str) {
        if !self.silent.load(std::sync::atomic::Ordering::Relaxed) {
            eprintln!("[{}] shutting down: {reason}", self.name);
        }
        self.fail_all(RpcErr::msg("channel closed"));
    }

    pub fn shutdown(&self, reason: &str) {
        if !self.silent.load(std::sync::atomic::Ordering::Relaxed) {
            eprintln!("[{}] fatal: {reason}", self.name);
        }
        self.fail_all(RpcErr::msg(reason.to_string()));
    }

    /// Adjust the out-of-band threshold for long strings (0 disables it)
    pub fn pending_len(&self) -> usize {
        self.pending().len()
    }

    fn fail_all(&self, err: RpcErr) {
        // Unblock `wait_ready` / `call` immediately on EOF or protocol failure, including after HI
        // (otherwise a post-negotiation shutdown would still let new calls enter the send path).
        let _ = self.ready.send(2);
        // Wake senders blocked on slot allocation so they fail immediately instead of waiting slot_wait.
        self.slot_notify.notify_waiters();
        for (_, tx) in self.pending().drain() {
            let _ = tx.send(Err(err.clone()));
        }
    }

    /// The critical section only touches maps and never awaits while holding the lock
    fn pending(&self) -> MutexGuard<'_, HashMap<u32, oneshot::Sender<Result<Out, RpcErr>>>> {
        self.pending.lock().unwrap_or_else(|e| e.into_inner())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn finite_json_handles_deep_values_iteratively() {
        std::thread::Builder::new()
            .stack_size(64 * 1024 * 1024)
            .spawn(|| {
                let mut value = Value::Null;
                for _ in 0..16_384 {
                    value = Value::Array(vec![value]);
                }
                assert!(finite_json(&value));
            })
            .unwrap()
            .join()
            .unwrap();
    }

    #[tokio::test]
    async fn request_id_wrap_skips_pending_ids() {
        let (peer, _rx) = Peer::new("test", 4, None, 1);
        peer.next_id.store(u32::MAX as u64 - 2, Ordering::Relaxed);
        let (first_tx, _first_rx) = oneshot::channel();
        let (second_tx, _second_rx) = oneshot::channel();
        assert_eq!(peer.reserve_call_id(first_tx).unwrap(), u32::MAX - 2);
        let (last_tx, _last_rx) = oneshot::channel();
        assert_eq!(peer.reserve_call_id(last_tx).unwrap(), u32::MAX);
        // id 1 is still pending after wrap; the next reservation must skip it.
        peer.pending().insert(1, second_tx);
        let (third_tx, _third_rx) = oneshot::channel();
        assert_eq!(peer.reserve_call_id(third_tx).unwrap(), 3);
        assert_eq!(peer.pending_len(), 4);
    }

    #[tokio::test]
    async fn response_after_u32_wrap_reaches_the_matching_pending_call() {
        let (peer, _rx) = Peer::new("test", 4, None, 1);
        // A call from the previous u32 wrap is still pending on wire id 1; the u64 counter is
        // now at the same truncated wire id. keying pending by u64 used to insert a second
        // distinct key and misdeliver the response to the stale call.
        peer.next_id.store((1u64 << 32) + 1, Ordering::Relaxed);
        let (old_tx, mut old_rx) = oneshot::channel();
        peer.pending().insert(1, old_tx);
        let (new_tx, mut new_rx) = oneshot::channel();
        let id = peer.reserve_call_id(new_tx).unwrap();
        assert_eq!(id, 3, "must skip wire id 1 still held by the older call");
        let frame = wire::build_res(id, wire::RT_NONE, 0, 0, b"");
        peer.dispatch(frame[4..].to_vec());
        let out = tokio::time::timeout(Duration::from_secs(1), &mut new_rx)
            .await
            .unwrap()
            .unwrap();
        assert!(out.is_ok());
        assert!(peer.pending().contains_key(&1));
        assert!(old_rx.try_recv().is_err());
    }

    #[tokio::test]
    async fn call_timeout_caps_handshake_wait() {
        let (peer, _rx) = Peer::new("test", 4, None, 1);
        peer.set_default_timeout(Duration::from_secs(30));
        let started = tokio::time::Instant::now();
        let err = peer
            .call_with_timeout("m", json!([]), Duration::from_millis(50))
            .await
            .unwrap_err();
        assert!(err.message.contains("handshake timeout after 50ms"), "{}", err.message);
        assert!(started.elapsed() < Duration::from_secs(2));
    }

    #[tokio::test]
    async fn call_timeout_covers_handshake_and_response_with_one_budget() {
        let (peer, _rx) = Peer::new("test", 4, None, 1);
        let hi = wire::build_hi(&[wire::SigEntry {
            name: "m".into(),
            params: String::new(),
            ret: "v".into(),
        }])
        .unwrap();
        let p = peer.clone();
        tokio::spawn(async move {
            tokio::time::sleep(Duration::from_millis(80)).await;
            p.dispatch(hi[4..].to_vec());
        });
        let started = tokio::time::Instant::now();
        let err = peer
            .call_with_timeout("m", json!([]), Duration::from_millis(100))
            .await
            .unwrap_err();
        assert!(err.message.contains("timeout after"), "{}", err.message);
        assert!(
            started.elapsed() < Duration::from_millis(150),
            "handshake + response must share one 100ms budget, got {:?}",
            started.elapsed()
        );
    }

    #[tokio::test]
    async fn call_timeout_caps_slot_wait() {
        let path = "/tmp/bb-rpc-call-timeout-slot.shm";
        let _ = std::fs::remove_file(path);
        let shm = Arc::new(Shm::create(path, 64, 2).unwrap());
        let (peer, mut rx) = Peer::new("test", 4, Some(shm.clone()), 1);
        let hi = wire::build_hi(&[wire::SigEntry {
            name: "m".into(),
            params: "s".into(),
            ret: "v".into(),
        }])
        .unwrap();
        peer.dispatch(hi[4..].to_vec());
        let _held = shm.alloc(1).unwrap(); // hold the only slot so alloc_slots waits
        let started = tokio::time::Instant::now();
        let err = peer
            .call_with_timeout("m", json!(["x"]), Duration::from_millis(80))
            .await
            .unwrap_err();
        assert!(err.message.contains("timeout after"), "{}", err.message);
        assert!(
            started.elapsed() < Duration::from_millis(300),
            "slot wait must honor the caller timeout, got {:?}",
            started.elapsed()
        );
        assert!(rx.try_recv().is_err(), "timed-out call must not enqueue a REQ");
        assert_eq!(shm.free_count(), 1);
        let _ = std::fs::remove_file(path);
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 4)]
    async fn slot_waiter_does_not_miss_a_release_wakeup() {
        let path = "/tmp/bb-rpc-slot-wakeup.shm";
        let _ = std::fs::remove_file(path);
        let shm = Arc::new(Shm::create(path, 64, 2).unwrap());
        let (peer, _rx) = Peer::new("test", 4, Some(shm.clone()), 1);
        for _ in 0..500 {
            let held = shm.alloc(1).unwrap();
            let p = peer.clone();
            let waiter = tokio::spawn(async move {
                let deadline = tokio::time::Instant::now() + Duration::from_millis(100);
                p.alloc_slots(&[b"x".to_vec()], true, deadline).await
            });
            tokio::task::yield_now().await;
            shm.release_tagged(held, "test.ack");
            peer.slot_notify.notify_waiters();
            let got = waiter.await.unwrap();
            assert!(
                got.is_some(),
                "slot was available but waiter timed out on a lost wakeup"
            );
            for (slot, _) in got.unwrap() {
                shm.release_tagged(slot, "test.finish");
            }
        }
        assert_eq!(shm.free_count(), 2);
        let _ = std::fs::remove_file(path);
    }

    #[tokio::test]
    async fn enabled_notify_waiter_cannot_miss_notify_waiters() {
        let notify = tokio::sync::Notify::new();
        let waiter = notify.notified();
        tokio::pin!(waiter);
        waiter.as_mut().enable();
        notify.notify_waiters();
        assert!(
            tokio::time::timeout(Duration::from_millis(50), waiter).await.is_ok(),
            "registering before the check must make notify_waiters observable"
        );
    }

    #[tokio::test]
    async fn oversized_call_blob_reports_slot_limit() {
        let path = "/tmp/bb-rpc-oversized-call-blob.shm";
        let _ = std::fs::remove_file(path);
        let shm = Arc::new(Shm::create(path, 8, 2).unwrap());
        let (peer, _rx) = Peer::new("test", 4, Some(shm), 1);
        let hi = wire::build_hi(&[wire::SigEntry {
            name: "m".into(),
            params: "y".into(),
            ret: "v".into(),
        }])
        .unwrap();
        peer.dispatch(hi[4..].to_vec());
        let err = peer
            .call_blob("m", json!([blob_ref(0)]), vec![vec![0u8; 16]])
            .await
            .unwrap_err();
        assert!(
            err.message.contains("blob 16 > slot 8: raise RPC_SHM_SLOT"),
            "{}",
            err.message
        );
        let _ = std::fs::remove_file(path);
    }

    #[tokio::test]
    async fn default_timeout_saturates_without_u128_truncation() {
        let (peer, _rx) = Peer::new("test", 4, None, 1);
        peer.set_default_timeout(Duration::MAX);
        assert_eq!(peer.default_timeout().as_millis(), u32::MAX as u128);
        peer.set_default_timeout(Duration::from_millis(1234));
        assert_eq!(peer.default_timeout(), Duration::from_millis(1234));
    }

    #[test]
    fn caller_timeout_and_class_quota_are_saturated() {
        assert_eq!(cap_timeout(Duration::MAX), Duration::from_millis(u32::MAX as u64));
        assert_eq!(cap_timeout(Duration::from_secs(5)), Duration::from_secs(5));
        assert_eq!(class_quota(1), 1);
        assert_eq!(class_quota(2), 1);
        assert_eq!(class_quota(4), 1);
        assert_eq!(class_quota(8), 3);
        assert_eq!(class_quota(12), 5);
    }

    #[tokio::test]
    async fn hi_enqueue_failure_fails_closed() {
        let (peer, _rx) = Peer::new("test", 1, None, 1);
        peer.tx.try_send(wire::build_ack(&[])).unwrap();
        peer.start();
        assert_eq!(*peer.ready_rx.borrow(), 2);
        assert!(peer.await_ready().await.unwrap_err().message.contains("channel closed"));
    }

    #[tokio::test]
    async fn single_slot_arena_send_call_does_not_underflow_quota() {
        let path = "/tmp/bb-regress-single.shm";
        let _ = std::fs::remove_file(path);
        let shm = Arc::new(Shm::create(path, 64, 1).unwrap());
        let (peer, mut rx) = Peer::new("test", 4, Some(shm), 1);
        peer.send_call(
            wire::KIND_REQ,
            0,
            1,
            &json!(["x"]),
            Vec::new(),
            tokio::time::Instant::now() + Duration::from_secs(1),
        )
        .await
        .unwrap();
        let frame = tokio::time::timeout(Duration::from_secs(1), rx.recv())
            .await
            .unwrap()
            .unwrap();
        assert_eq!(frame[4], wire::KIND_REQ);
        let _ = std::fs::remove_file(path);
    }

    #[tokio::test]
    async fn shutdown_wakes_slot_waiter() {
        let path = "/tmp/bb-regress-shutdown-wait.shm";
        let _ = std::fs::remove_file(path);
        let shm = Arc::new(Shm::create(path, 64, 1).unwrap());
        let (peer, _rx) = Peer::new("test", 4, Some(shm.clone()), 1);
        // Hold the only slot so alloc_slots would otherwise wait out the full 30s slot_wait.
        let (slot, _) = shm.alloc_write(b"x").unwrap();
        let p = peer.clone();
        let waiter = tokio::spawn(async move {
            p.alloc_slots(
                &[b"y".to_vec()],
                true,
                tokio::time::Instant::now() + Duration::from_secs(30),
            )
            .await
        });
        tokio::time::sleep(Duration::from_millis(30)).await;
        peer.shutdown("test close");
        let got = tokio::time::timeout(Duration::from_secs(1), waiter)
            .await
            .unwrap()
            .unwrap();
        assert!(got.is_none(), "shutdown must abort slot wait immediately");
        shm.release(slot);
        let _ = std::fs::remove_file(path);
    }

    #[tokio::test]
    async fn send_call_after_shutdown_reclaims_slots() {
        let path = "/tmp/bb-regress-closed-send.shm";
        let _ = std::fs::remove_file(path);
        let shm = Arc::new(Shm::create(path, 64, 2).unwrap());
        let (peer, mut rx) = Peer::new("test", 4, Some(shm.clone()), 1);
        peer.shutdown("test close");
        let r = peer
            .send_call(
                wire::KIND_REQ,
                0,
                1,
                &json!(["x"]),
                Vec::new(),
                tokio::time::Instant::now() + Duration::from_secs(1),
            )
            .await;
        assert!(r.is_err(), "closed peer must not enqueue frames");
        assert_eq!(shm.free_count(), 2, "reserved slots must be reclaimed locally");
        assert!(rx.try_recv().is_err(), "no frame may reach the outgoing queue");
        let _ = std::fs::remove_file(path);
    }

    #[tokio::test]
    async fn decode_args_dedups_repeated_slots() {
        let path = "/tmp/bb-regress-dedup-y.shm";
        let _ = std::fs::remove_file(path);
        let shm = Arc::new(Shm::create(path, 64, 2).unwrap());
        let (peer, _rx) = Peer::new("test", 4, Some(shm), 1);
        let mut vals = vec![0u8; 16];
        vals[0..4].copy_from_slice(&1u32.to_le_bytes());
        vals[8..12].copy_from_slice(&1u32.to_le_bytes());
        let frame = wire::build_call(
            wire::KIND_REQ,
            0,
            1,
            &[wire::AT_Y, wire::AT_Y],
            &vals,
        )
        .unwrap();
        let h = wire::parse_hdr(&frame[4..]).unwrap();
        let mut deferred = Vec::new();
        let v = peer.decode_args(&h, &frame[4..], &mut deferred).unwrap();
        assert_eq!(v, json!([{"blob": [1, 0]}, {"blob": [1, 0]}]));
        assert_eq!(deferred, vec![1], "one slot must be ACKed once");
        let _ = std::fs::remove_file(path);
    }

    #[tokio::test]
    async fn decode_args_rejects_out_of_range_byte_slot() {
        let path = "/tmp/bb-regress-bad-y.shm";
        let _ = std::fs::remove_file(path);
        let shm = Arc::new(Shm::create(path, 64, 2).unwrap());
        let (peer, _rx) = Peer::new("test", 4, Some(shm), 1);
        let mut vals = vec![0u8; 8];
        vals[0..4].copy_from_slice(&9999u32.to_le_bytes());
        vals[4..8].copy_from_slice(&16u32.to_le_bytes());
        let frame = wire::build_call(wire::KIND_REQ, 0, 1, &[wire::AT_Y], &vals).unwrap();
        let h = wire::parse_hdr(&frame[4..]).unwrap();
        let mut deferred = Vec::new();
        let err = peer.decode_args(&h, &frame[4..], &mut deferred).unwrap_err();
        assert!(err.message.contains("bad bytes slot"), "{}", err.message);
        assert_eq!(deferred, vec![9999]);
        let _ = std::fs::remove_file(path);
    }

    #[tokio::test]
    async fn readonly_globals_are_pushed_one_way_in_hi() {
        let (peer, mut rx) = Peer::new("parent", 4, None, 1);
        assert!(peer.set_readonly_global("__proto__", json!(1)).is_err());
        assert!(peer.set_readonly_global("1bad", json!(1)).is_err());
        peer.set_readonly_global("CONFIG", json!({"env": "prod", "n": 3})).unwrap();
        peer.set_readonly_global("$label", json!("中文值")).unwrap();
        assert!(peer.set_readonly_global("CONFIG", json!(2)).is_err());
        peer.start();
        let frame = rx.recv().await.unwrap();
        let (entries, globals) = wire::parse_hi_with_globals(&frame[4..], true).unwrap();
        assert!(entries.is_empty());
        assert_eq!(globals.len(), 2);
        assert_eq!(globals[0].name, "$label");
        assert_eq!(globals[1].name, "CONFIG");
        assert_eq!(globals[1].value, json!({"env": "prod", "n": 3}));
        assert!(globals.iter().all(|g| g.ro == wire::GLOBAL_RO));
        // The parent must reject a child that attempts to push globals (one-way).
        assert!(wire::parse_hi(&frame[4..]).is_none());
        assert!(peer.set_readonly_global("LATE", json!(1)).is_err());
    }
}
