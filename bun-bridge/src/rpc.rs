//! 双向 RPC 核心：Peer 同时承担「发请求」和「被请求」两种角色。
//!
//! 大 payload 走共享内存，小 payload 走管道 —— 这个选择对上层完全透明：
//! handler 拿到的永远是普通的 serde 结构体。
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

/// handler 的返回：普通 JSON 值 / 裸字节（对应 RT_B，零拷贝回程）
pub enum Out {
    Val(Value),
    Bytes(Vec<u8>),
}

impl Out {
    /// 拿出来当 JSON 值。`Bytes` 会展开成数字数组（大字节请改用 `into_bytes`）
    pub fn into_val(self) -> Value {
        match self {
            Out::Val(v) => v,
            Out::Bytes(b) => Value::Array(b.into_iter().map(|x| json!(x)).collect()),
        }
    }

    /// 拿出来当裸字节（`Val` 里的字符串按 UTF-8 取字节）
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

/// 错误只有 message：线上 ERR 帧也只带文本，没有错误码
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

/// 发送侧裸字节占位符：`peer.call_blob(m, json!({"data": blob_ref(0)}), vec![bytes])`
pub fn blob_ref(idx: usize) -> Value {
    json!({ "bsend": idx })
}

/// 参数编码：位置化数组 → (types, 8B 值区, 待外置字节)。
/// 只允许 5 种标量；结构值请先 JSON.stringify 成字符串传。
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
                    "arg {i}: 结构值不支持，先 JSON.stringify 再按字符串传"
                )))
            }
        }
    }
    Ok(e)
}
/// 待归还槽位队列：自己负责把 ack 帧真正写出去（失败重试、有新项再踢一脚）。
/// 不能用「try_send 失败就攒着等下一次出向帧」——本端可能再无出向帧，
/// 对端的请求槽收不回去，对端配额打满后双方互等。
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
                        break; // 已被别人接手
                    }
                    continue;
                }
                let _ = me.tx.send(crate::wire::build_ack(&list)).await;
            }
        });
    }
}

/// 本端注册的一个方法：签名 + 实现。协议层只认名字与签名，不认识业务。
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
    /// 本端声明的方法表（名字 → 签名 + 实现）
    local: Mutex<HashMap<String, LocalMethod>>,
    /// 协商后的并集表：下标即 mi；idx 是名字 → mi
    table: Mutex<Vec<String>>,
    idx: Mutex<HashMap<String, u16>>,
    ready: tokio::sync::watch::Sender<bool>,
    ready_rx: tokio::sync::watch::Receiver<bool>,
    default_timeout_ms: std::sync::atomic::AtomicU64,
    /// 读线程不在 runtime 里，spawn 必须用捕获的 handle
    handle: tokio::runtime::Handle,
    shm: Option<Arc<Shm>>,
    /// 待归还的槽位队列（自带 ack 兜底重试）
    frees: Arc<FreeQ>,
    /// 槽位归还时唤醒等槽的发送方
    slot_notify: tokio::sync::Notify,
    /// 槽位满时最多等多久
    slot_wait: Duration,
    silent: std::sync::atomic::AtomicBool,
}

impl Peer {
    pub fn new(
        name: &'static str,
        cap: usize,
        shm: Option<Arc<Shm>>,
        // id 起点：父端 1（奇数）、子端 2（偶数），之后各自 +2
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

    // ---------------- 方法表：注册 + 启动协商 ----------------
    /// 注册一个方法。params/ret 只用于启动期与对端校验签名，运行期编码是自描述的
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

    /// 本端声明的方法表（HI 帧的内容）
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

    /// 协商完成后的并集方法表（下标即 mi）
    /// 默认超时（毫秒）。`call` / `notify` / 握手等待都用它。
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

    /// 发 HI。父端 spawn 后、子端起读循环前各调一次
    pub fn start(&self) {
        let frame = crate::wire::build_hi(&self.local_table());
        let _ = self.tx.try_send(frame);
    }

    /// 等协商完成（业务调用前必须过这一关）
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

    /// 等协商完成（父端启动后可显式等一次，确认表已就位）
    pub async fn wait_ready(&self) -> Result<(), RpcErr> {
        self.await_ready().await
    }

    /// 收到对端方法表：并集编号 + 签名校验
    fn on_hi(&self, peer: Vec<crate::wire::SigEntry>) {
        let mine = self.local_table();
        // 铁律：一个方法名只能有一侧实现。同名 = 所有权不明确，直接断链。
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

    // ---------------- 发 ----------------
    /// 发送正则帧（已含 len 前缀）
    async fn send_frame(&self, frame: Vec<u8>) -> bool {
        self.tx.send(frame).await.is_ok()
    }

    /// 请求 / 通知：参数编码成 (types, 8B 值区, 待外置字节)，占槽后回填 slot+len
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
                RpcErr::msg("字符串/字节需要共享内存：设置 RPC_SHM")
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

    /// 响应：字符串走 RS、其它走 RJ（JSON 文本）、错误内联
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
            let m = "字符串/字节响应需要共享内存";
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

    /// 全有或全无地占够槽位再写；等到超时返回 None（绝不回落内联）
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
        // 每侧、每类配额：请求 / 响应各 ≤ count/2-1，总占用 ≤ count-2，
        // 于是「请求打满仍可发响应」，嵌套调用不会互等。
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
                self.frees.push(&slots); // 拿不全就全部退回再等
                continue;
            }
            let left = deadline.saturating_duration_since(tokio::time::Instant::now());
            if left.is_zero() {
                return None;
            }
            // 先登记等待者再复查条件，否则会丢唤醒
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

    /// 按方法序号直呼（测试「对端表里没有这个 mi」用；业务代码用 `call`）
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
        // id：父端奇数（1,3,5…）、子端偶数（2,4,6…）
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
                self.pending().remove(&(id as u64)); // 迟到响应会被静默丢弃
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

    /// 每个帧处理完就把待归还槽位踢出去：不能等「下一条出向帧」，
    /// 否则双方都在等槽位时归还帧永远发不出（对端 12 槽全占、本端 free=0 互等）。
    fn kick_frees(&self) {
        self.frees.kick();
    }

    /// 归还槽位。跑在读线程上，用 blocking_send：队列满了宁可等一下，也不能丢（丢了就是槽位永久泄漏）
    fn free_slots_blocking(&self, slots: &[u32]) {
        if slots.is_empty() {
            return;
        }
        self.frees.push(slots);
    }

    /// 读线程入口：一帧（已去掉 4 字节长度前缀）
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
                // 对端归还槽位后必须唤醒本地等槽方，否则一直睡到超时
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

    /// 定长头 + 定长值区 → 参数数组。字节参数只留 {"blob":[slot,len]} 视图，并在 deferred 记账。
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
                    self.free_slots_blocking(&[slot]); // 解码完立刻归还
                    out.push(Value::String(text));
                }
                wire::AT_Y => {
                    out.push(json!({ "blob": [slot, len] }));
                    deferred.push(slot); // handler 返回后归还
                }
                wire::AT_N => {
                    // JS 侧只有 number：整数值还原成 i64，否则保持 f64。
                    // 否则 handler 里 `as_i64()` 会因 3.0 判成浮点而报 bad params。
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
            // 超时后迟到的响应：槽位在对端 region，必须发 ACK 还给它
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
            // 裸字节回程：跨 region 拷一次，大小由槽位上限约束（无额外阈值）
            wire::RT_B => Ok(Out::Bytes(view.to_vec())),
            other => Err(RpcErr::msg(format!("unknown rkind {other}"))),
        };
        self.free_slots_blocking(&[r.slot]); // 对端 region 的槽：ACK 归还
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
        self.free_slots_blocking(&deferred); // handler 已返回，y 参数视图不再被引用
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

    /// 通道关闭时唤醒所有未决调用
    /// 之后的 `fatal:` 日志全部静音（正常销毁路径用）
    pub fn silence(&self) {
        self.silent.store(true, std::sync::atomic::Ordering::Relaxed);
    }

    /// 静默关闭（正常销毁路径用，不打 `fatal:` 日志）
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

    /// 调整长字符串外置阈值（0 = 关闭外置）
    pub fn pending_len(&self) -> usize {
        self.pending().len()
    }

    fn fail_all(&self, err: RpcErr) {
        for (_, tx) in self.pending().drain() {
            let _ = tx.send(Err(err.clone()));
        }
    }

    /// 临界区只有 map 操作，绝不在持锁期间 await
    fn pending(&self) -> MutexGuard<'_, HashMap<u64, oneshot::Sender<Result<Out, RpcErr>>>> {
        self.pending.lock().unwrap_or_else(|e| e.into_inner())
    }
}
