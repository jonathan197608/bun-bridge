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

/// Argument encoding: positional array -> (types, 8-byte value area, bytes to send out of band).
/// Only five scalar kinds are allowed; stringify structured values before passing them.
struct EncodedArgs {
    types: Vec<u8>,
    vals: Vec<u8>,
    blobs: Vec<Vec<u8>>,
}

fn encode_args(params: &Value, mut extra: Vec<Vec<u8>>) -> Result<EncodedArgs, RpcErr> {
    let items: Vec<Value> = match params {
        Value::Array(a) => a.clone(),
        Value::Null => Vec::new(),
        v => vec![v.clone()],
    };
    let n = items.len();
    let mut e = EncodedArgs { types: vec![0; n], vals: vec![0; 8 * n], blobs: Vec::new() };
    for (i, v) in items.into_iter().enumerate() {
        let off = 8 * i;
        match v {
            Value::String(s) => {
                e.types[i] = wire::AT_S;
                e.blobs.push(s.into_bytes());
            }
            Value::Object(m) if m.len() == 1 && m.contains_key("bsend") => {
                let k = m.get("bsend").and_then(Value::as_u64).unwrap_or(0) as usize;
                let bytes = extra.get_mut(k).map(|b| std::mem::take(b)).unwrap_or_default();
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
    pending: Mutex<HashMap<u64, oneshot::Sender<Result<Out, RpcErr>>>>,
    next_id: AtomicU64,
    /// Locally declared methods (name -> signature + implementation)
    local: Mutex<HashMap<String, LocalMethod>>,
    /// Negotiated union: index equals mi; idx maps name -> mi
    table: Mutex<Vec<String>>,
    idx: Mutex<HashMap<String, u16>>,
    ready: tokio::sync::watch::Sender<bool>,
    ready_rx: tokio::sync::watch::Receiver<bool>,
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
        let (ready, ready_rx) = tokio::sync::watch::channel(false);
        let peer = Arc::new(Peer {
            name,
            tx,
            pending: Mutex::new(HashMap::new()),
            next_id: AtomicU64::new(id_start),
            local: Mutex::new(HashMap::new()),
            table: Mutex::new(Vec::new()),
            idx: Mutex::new(HashMap::new()),
            ready,
            ready_rx,
            default_timeout_ms: std::sync::atomic::AtomicU64::new(
                std::env::var("BUN_BRIDGE_TIMEOUT_MS")
                    .ok()
                    .and_then(|v| v.parse().ok())
                    .unwrap_or(20_000),
            ),
            handle: tokio::runtime::Handle::current(),
            frees: frees_q,
            slot_notify: tokio::sync::Notify::new(),
            slot_wait: Duration::from_millis(
                std::env::var("RPC_SHM_WAIT_MS")
                    .ok()
                    .and_then(|v| v.parse().ok())
                    .unwrap_or(30_000),
            ),
            shm,
            silent: std::sync::atomic::AtomicBool::new(false),
        });
        (peer, rx)
    }

    // ---------------- method table: registration + startup negotiation ----------------
    /// Register a method. params/ret serve only startup signature checks with the peer; runtime encoding is self-describing
    pub fn register(&self, name: &str, params: &str, ret: &str, handler: Handler) {
        let sig = crate::wire::SigEntry {
            name: name.to_owned(),
            params: params.to_owned(),
            ret: ret.to_owned(),
        };
        self.local
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .insert(name.to_owned(), LocalMethod { sig, handler });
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
        v.sort_by(|a, b| a.name.cmp(&b.name));
        v
    }

    /// Union method table after negotiation (index equals mi)
    /// Default timeout in milliseconds; used by `call`, `notify` and the handshake.
    pub fn set_default_timeout(&self, d: Duration) {
        self.default_timeout_ms
            .store(d.as_millis() as u64, std::sync::atomic::Ordering::Relaxed);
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
        let frame = crate::wire::build_hi(&self.local_table());
        let _ = self.tx.try_send(frame);
    }

    /// Wait for negotiation to finish (every business call passes through here)
    async fn await_ready(&self) -> Result<(), RpcErr> {
        let mut rx = self.ready_rx.clone();
        let wait = async {
            loop {
                if *rx.borrow() {
                    return;
                }
                if rx.changed().await.is_err() {
                    return;
                }
            }
        };
        tokio::time::timeout(self.default_timeout(), wait)
            .await
            .map_err(|_| RpcErr::msg(format!("handshake timeout after {:?}", self.default_timeout())))?;
        if *self.ready_rx.borrow() {
            Ok(())
        } else {
            Err(RpcErr::msg("channel closed"))
        }
    }

    /// Wait for negotiation (the parent may await once after startup to confirm the table)
    pub async fn wait_ready(&self) -> Result<(), RpcErr> {
        self.await_ready().await
    }

    /// Peer method table received: build the union and verify signatures
    fn on_hi(&self, peer: Vec<crate::wire::SigEntry>) {
        let mine = self.local_table();
        // Hard rule: a method name belongs to exactly one side. A duplicate means ambiguous ownership, so fail the link.
        if let Some(dup) = mine.iter().find(|m| peer.iter().any(|e| e.name == m.name)) {
            self.shutdown(&format!(
                "duplicate method: {} implemented on both sides",
                dup.name
            ));
            return;
        }
        let (table, idx) = crate::methods::build_index(&mine, &peer);
        *self.table.lock().unwrap_or_else(|e| e.into_inner()) = table;
        *self.idx.lock().unwrap_or_else(|e| e.into_inner()) = idx;
        let _ = self.ready.send(true);
        eprintln!("[{}] method table negotiated: {} → {:?}", self.name, self.method_table().len(), self.method_table());
    }

    // ---------------- send ----------------
    /// Send a regular frame (length prefix already included)
    async fn send_frame(&self, frame: Vec<u8>) -> bool {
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
    ) -> Result<(), RpcErr> {
        let mut e = encode_args(params, extra)?;
        if !e.blobs.is_empty() {
            let shm = self.shm.as_ref().ok_or_else(|| {
                RpcErr::msg("strings/bytes require shared memory: set RPC_SHM")
            })?;
            let descs = self.alloc_slots(&e.blobs, true).await.ok_or_else(|| {
                eprintln!(
                    "[{}] shm slots exhausted: waited {:?} (free={}/{}, held req={} resp={}, blobs={})",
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
        }
        let frame = wire::build_call(kind, mi, id, &e.types, &e.vals);
        if self.send_frame(frame).await {
            Ok(())
        } else {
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
        let Some(descs) = self.alloc_slots(&[blob], false).await else {
            let m = "shm slots exhausted: response waited too long";
            return self
                .send_frame(wire::build_res(id, wire::RT_ERR, 0, 0, m.as_bytes()))
                .await;
        };
        let (slot, len) = descs[0];
        self.send_frame(wire::build_res(id, rkind, slot, len, &msg)).await
    }

    /// Reserve all slots or none before writing; timing out returns None (never falls back to inline)
    async fn alloc_slots(&self, blobs: &[Vec<u8>], is_req: bool) -> Option<Vec<(u32, u32)>> {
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
        let quota = std::cmp::max(1, shm.slot_count() / 2 - 1);
        let need = blobs.len();
        let deadline = tokio::time::Instant::now() + self.slot_wait;
        loop {
            let ok = shm.free_count() >= need
                && quota.saturating_sub(shm.held_count(Some(is_req))) >= need;
            if ok {
                let mut descs = Vec::with_capacity(need);
                for b in blobs {
                    match shm.alloc_cls(b.len(), is_req) {
                        Some(slot) => {
                            shm.put(slot, b);
                            descs.push((slot, b.len() as u32));
                        }
                        None => break,
                    }
                }
                if descs.len() == need {
                    return Some(descs);
                }
                let slots: Vec<u32> = descs.iter().map(|d| d.0).collect();
                self.frees.push(&slots); // not enough slots: give them all back and wait again
                continue;
            }
            let left = deadline.saturating_duration_since(tokio::time::Instant::now());
            if left.is_zero() {
                return None;
            }
            // Register the waiter before re-checking the condition, otherwise the wakeup is lost
            let fut = self.slot_notify.notified();
            tokio::pin!(fut);
            let now_ok = shm.free_count() >= need
                && quota.saturating_sub(shm.held_count(Some(is_req))) >= need;
            if now_ok {
                continue;
            }
            if tokio::time::timeout_at(deadline, &mut fut).await.is_err() {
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
        self.await_ready().await?;
        let mi = self
            .idx
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .get(method)
            .copied()
            .ok_or_else(|| RpcErr::msg(format!("method not in table: {method}")))?;
        self.call_mi_inner(mi, params, blobs, timeout, method).await
    }

    /// Call by method index (for probing a missing peer `mi` in tests; business code uses `call`)
    pub async fn call_mi(&self, mi: u16, params: Value, timeout: Duration) -> Result<Out, RpcErr> {
        let label = format!("mi={mi}");
        self.call_mi_inner(mi, params, Vec::new(), timeout, &label)
            .await
    }

    async fn call_mi_inner(
        &self,
        mi: u16,
        params: Value,
        blobs: Vec<Vec<u8>>,
        timeout: Duration,
        label: &str,
    ) -> Result<Out, RpcErr> {
        // ids: parent odd (1,3,5...), child even (2,4,6...)
        let id = self.next_id.fetch_add(2, Ordering::Relaxed);
        let (otx, orx) = oneshot::channel();
        self.pending().insert(id as u64, otx);
        if let Err(e) = self
            .send_call(wire::KIND_REQ, mi, id as u32, &params, blobs)
            .await
        {
            self.pending().remove(&(id as u64));
            return Err(e);
        }
        match tokio::time::timeout(timeout, orx).await {
            Ok(Ok(r)) => r,
            Ok(Err(_)) => {
                self.pending().remove(&(id as u64));
                Err(RpcErr::msg("channel closed"))
            }
            Err(_) => {
                self.pending().remove(&(id as u64)); // a late response is silently dropped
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
        self.send_call(wire::KIND_NOTI, mi, 0, &params, Vec::new())
            .await
            .is_ok()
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
                let Some(peer_table) = wire::parse_hi(&body) else {
                    self.shutdown("bad hi frame");
                    return;
                };
                self.on_hi(peer_table);
            }
            wire::KIND_ACK => {
                let slots = wire::parse_ack(&body);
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
    fn decode_args(
        &self,
        h: &wire::Hdr,
        body: &[u8],
        deferred: &mut Vec<u32>,
    ) -> Result<Value, RpcErr> {
        let n = h.nargs as usize;
        let vals = wire::HEAD;
        let types_at = vals + 8 * n;
        if body.len() < types_at + n {
            return Err(RpcErr::msg("short args"));
        }
        let types = &body[types_at..types_at + n];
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
                    self.free_slots_blocking(&[slot]); // return it as soon as decoding is done
                    out.push(Value::String(text));
                }
                wire::AT_Y => {
                    out.push(json!({ "blob": [slot, len] }));
                    deferred.push(slot); // returned after the handler finishes
                }
                wire::AT_N => {
                    // JS has only numbers: restore integral values as i64, keep the rest as f64.
                    // Otherwise `as_i64()` sees 3.0 as a float and rejects it with bad params.
                    let bits = u64::from_le_bytes(body[off..off + 8].try_into().unwrap());
                    let f = f64::from_bits(bits);
                    let n = if f.is_finite() && f.fract() == 0.0 && f.abs() < 9.007_199_254_740_992e15
                    {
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
        let slot = a.first()?.as_u64()? as u32;
        let len = a.get(1)?.as_u64()? as u32;
        self.shm.as_ref()?.view(slot, len)
    }

    fn on_response(&self, id: u64, r: &wire::Res) {
        let Some(tx) = self.pending().remove(&id) else {
            // Response arriving after a timeout: its slots live in the peer region, so ACK them back
            if r.slot != 0 {
                self.free_slots_blocking(&[r.slot]);
                self.kick_frees();
            }
            return;
        };
        if r.rkind == wire::RT_ERR {
            let _ = tx.send(Err(RpcErr::msg(String::from_utf8_lossy(r.msg).into_owned())));
            return;
        }
        if r.rkind == wire::RT_NONE {
            let _ = tx.send(Ok(Out::Val(Value::Null)));
            return;
        }
        let Some(shm) = self.shm.clone() else {
            let _ = tx.send(Err(RpcErr::msg("response but no shm")));
            return;
        };
        let Some(view) = shm.view(r.slot, r.len) else {
            let _ = tx.send(Err(RpcErr::msg("bad response slot")));
            return;
        };
        let out = match r.rkind {
            wire::RT_S => match std::str::from_utf8(view) {
                Ok(s) => Ok(Out::Val(Value::String(s.to_owned()))),
                Err(e) => Err(RpcErr::msg(format!("res not utf-8: {e}"))),
            },
            wire::RT_J => serde_json::from_slice::<Value>(view)
                .map(Out::Val)
                .map_err(|e| RpcErr::msg(format!("res not json: {e}"))),
            // Raw byte response: one copy across regions; size is bounded by the slot limit (no extra threshold)
            wire::RT_B => Ok(Out::Bytes(view.to_vec())),
            other => Err(RpcErr::msg(format!("unknown rkind {other}"))),
        };
        self.free_slots_blocking(&[r.slot]); // peer-region slot: reclaim via ACK
        self.kick_frees();
        let _ = tx.send(out);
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
            Some(h) => h(params, self.clone()).await,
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
            let _ = h(params, self.clone()).await;
        }
        self.free_slots_blocking(&deferred);
    }

    /// Wake every pending call when the channel closes
    /// Silence further `fatal:` logs (used on the normal teardown path)
    pub fn silence(&self) {
        self.silent.store(true, std::sync::atomic::Ordering::Relaxed);
    }

    /// Close quietly (normal teardown: no `fatal:` log)
    pub fn shutdown_quiet(&self, reason: &str) {
        let _ = reason;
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
        for (_, tx) in self.pending().drain() {
            let _ = tx.send(Err(err.clone()));
        }
    }

    /// The critical section only touches maps and never awaits while holding the lock
    fn pending(&self) -> MutexGuard<'_, HashMap<u64, oneshot::Sender<Result<Out, RpcErr>>>> {
        self.pending.lock().unwrap_or_else(|e| e.into_inner())
    }
}
