//! 共享内存 arena：两侧各占一个 region，槽位固定，用文件映射共享。
//!
//! 布局（全部小端）：
//!   [0..4)   magic "RSHM"
//!   [4..8)   version u32
//!   [8..12)  slot_size u32
//!   [12..16) slot_count u32
//!   [16..24) region_a_off / region_a_len
//!   [24..32) region_b_off / region_b_len
//!   然后 region A、region B 各 slot_count 个 slot
//!
//! 关键约定：**每一侧只从自己的 region 分配，也只写自己的 region**，
//! 所以分配是单线程的，不需要任何原子操作或跨进程锁。

use std::cell::UnsafeCell;
use std::fs::OpenOptions;
use std::sync::Mutex;

use memmap2::{MmapMut, MmapOptions};

pub const MAGIC: &[u8; 4] = b"RSHM";
pub const VERSION: u32 = 1;
pub const HEADER_LEN: usize = 64;

pub struct Shm {
    /// 自己 region 可写、对端 region 只读；用 UnsafeCell 表达「写只发生在自己 region」
    map: UnsafeCell<MmapMut>,
    slot_size: usize,
    slot_count: usize,
    own_off: usize,
    peer_off: usize,
    free: Mutex<Vec<u32>>,
    /// 本端当前持有的槽位（每侧配额用）
    /// 本端持有的槽位 → 类别（true = 请求，false = 响应）
    held: Mutex<std::collections::HashMap<u32, bool>>,
    /// 幂等账本：在空闲表里的槽位集合（重复归还不入账）
    free_set: Mutex<std::collections::HashSet<u32>>,
}

// 安全性：alloc_write 只写 own_off 开始的 region，view 只读 peer_off 开始的 region，
// 两者不重叠；free 由 Mutex 保护。
unsafe impl Send for Shm {}
unsafe impl Sync for Shm {}

fn round_up(n: usize, to: usize) -> usize {
    (n + to - 1) / to * to
}

fn rd_u32(map: &MmapMut, at: usize) -> u32 {
    u32::from_le_bytes(map[at..at + 4].try_into().unwrap())
}

impl Shm {
    fn file_len(slot_size: usize, slot_count: usize) -> usize {
        round_up(HEADER_LEN + 2 * slot_size * slot_count, 4096)
    }

    /// 创建方：region A 归自己
    /// 目标目录可用字节（拿不到返回 0）
    fn avail_bytes(path: &str) -> u64 {
        let dir = std::path::Path::new(path)
            .parent()
            .and_then(|p| p.to_str())
            .unwrap_or("/dev/shm")
            .to_owned();
        let c = match std::ffi::CString::new(dir) {
            Ok(c) => c,
            Err(_) => return 0,
        };
        unsafe {
            let mut st: libc::statvfs = std::mem::zeroed();
            if libc::statvfs(c.as_ptr(), &mut st) != 0 {
                return 0;
            }
            st.f_bavail as u64 * st.f_frsize as u64
        }
    }

    pub fn create(path: &str, slot_size: usize, mut slot_count: usize) -> std::io::Result<Shm> {
        // tmpfs 写超容量会 SIGBUS；另外头部偏移是 u32。两条上限都要先收敛槽数。
        const LIMIT: usize = 0xffff_0000;
        if Self::file_len(slot_size, slot_count) > LIMIT {
            slot_count = ((LIMIT - HEADER_LEN) / (2 * slot_size)).max(1);
        }
        let avail = Self::avail_bytes(path);
        if avail > 0 && Self::file_len(slot_size, slot_count) as u64 > avail {
            let fit = ((avail as f64 * 0.9 - HEADER_LEN as f64) / (2.0 * slot_size as f64)) as usize;
            if fit < 1 {
                return Err(std::io::Error::new(
                    std::io::ErrorKind::Other,
                    format!(
                        "/dev/shm 空间不足：1 槽需 {} MiB，可用 {} MiB",
                        Self::file_len(slot_size, 1) / 1024 / 1024,
                        avail / 1024 / 1024
                    ),
                ));
            }
            eprintln!(
                "[shm] 可用 {} MiB：槽数 {} → {}",
                avail / 1024 / 1024,
                slot_count,
                fit
            );
            slot_count = fit;
        }
        let len = Self::file_len(slot_size, slot_count);
        let f = OpenOptions::new()
            .read(true)
            .write(true)
            .create(true)
            .truncate(true)
            .open(path)?;
        f.set_len(len as u64)?;

        let mut map = unsafe { MmapOptions::new().len(len).map_mut(&f)? };
        map[0..4].copy_from_slice(MAGIC);
        map[4..8].copy_from_slice(&VERSION.to_le_bytes());
        map[8..12].copy_from_slice(&(slot_size as u32).to_le_bytes());
        map[12..16].copy_from_slice(&(slot_count as u32).to_le_bytes());
        let a_off = HEADER_LEN;
        let a_len = slot_size * slot_count;
        let b_off = a_off + a_len;
        map[16..20].copy_from_slice(&(a_off as u32).to_le_bytes());
        map[20..24].copy_from_slice(&(a_len as u32).to_le_bytes());
        map[24..28].copy_from_slice(&(b_off as u32).to_le_bytes());
        map[28..32].copy_from_slice(&(a_len as u32).to_le_bytes());

        Ok(Shm {
            map: UnsafeCell::new(map),
            slot_size,
            slot_count,
            own_off: a_off,
            peer_off: b_off,
            free: Mutex::new((0..slot_count as u32).collect()),
            held: Mutex::new(Default::default()),
            free_set: Mutex::new((0..slot_count as u32).collect()),
        })
    }

    /// 加入方：region B 归自己
    pub fn slot_size(&self) -> usize {
        self.slot_size
    }

    pub fn slot_count(&self) -> usize {
        self.slot_count
    }

    pub fn free_count(&self) -> usize {
        self.free.lock().unwrap_or_else(|e| e.into_inner()).len()
    }

    pub fn open(path: &str) -> std::io::Result<Shm> {
        let f = OpenOptions::new().read(true).write(true).open(path)?;
        let map = unsafe { MmapOptions::new().map_mut(&f)? };
        if &map[0..4] != MAGIC {
            return Err(std::io::Error::new(std::io::ErrorKind::InvalidData, "bad shm magic"));
        }
        let slot_size = rd_u32(&map, 8) as usize;
        let slot_count = rd_u32(&map, 12) as usize;
        let a_off = rd_u32(&map, 16) as usize;
        let b_off = rd_u32(&map, 24) as usize;

        Ok(Shm {
            map: UnsafeCell::new(map),
            slot_size,
            slot_count,
            own_off: b_off,
            peer_off: a_off,
            free: Mutex::new((0..slot_count as u32).collect()),
            held: Mutex::new(Default::default()),
            free_set: Mutex::new((0..slot_count as u32).collect()),
        })
    }

    /// 拿一个槽位写字节；没有空槽 / 太大就返回 None，调用方退化为内联发送
    /// 只占槽不写（等槽时可能重试，避免重复 memcpy）
    pub fn alloc(&self, len: usize) -> Option<u32> {
        self.alloc_cls(len, true)
    }

    /// cls=true 记为请求，false 记为响应（两类分开计额）
    pub fn alloc_cls(&self, len: usize, cls: bool) -> Option<u32> {
        if len > self.slot_size {
            return None;
        }
        let slot = self.free.lock().unwrap_or_else(|e| e.into_inner()).pop()?;
        self.free_set.lock().unwrap_or_else(|e| e.into_inner()).remove(&slot);
        self.held.lock().unwrap_or_else(|e| e.into_inner()).insert(slot, cls);
        Some(slot)
    }

    /// 本端持有的槽位数（cls: Some(true)=请求, Some(false)=响应, None=全部）
    pub fn held_count(&self, cls: Option<bool>) -> usize {
        let h = self.held.lock().unwrap_or_else(|e| e.into_inner());
        match cls {
            None => h.len(),
            Some(c) => h.values().filter(|v| **v == c).count(),
        }
    }

    /// 把字节写进已占的槽
    pub fn put(&self, slot: u32, bytes: &[u8]) {
        let off = self.own_off + slot as usize * self.slot_size;
        let map = unsafe { &mut *self.map.get() };
        map[off..off + bytes.len()].copy_from_slice(bytes);
    }

    pub fn alloc_write(&self, bytes: &[u8]) -> Option<(u32, u32)> {
        let slot = self.alloc(bytes.len())?;
        self.put(slot, bytes);
        Some((slot, bytes.len() as u32))
    }

    /// 回收对端用完的槽位（收到对端 ack 后调用）
    pub fn release(&self, slot: u32) {
        self.release_tagged(slot, "?")}

    pub fn release_tagged(&self, slot: u32, tag: &str) {
        if (slot as usize) >= self.slot_count {
            return;
        }
        let trace = std::env::var_os("RPC_TRACE_SLOT").is_some();
        {
            let mut h = self.held.lock().unwrap_or_else(|e| e.into_inner());
            if h.remove(&slot).is_none() && trace {
                eprintln!("[slot] RELEASE-NOT-HELD {slot} tag={tag}");
            }
        }
        {
            let mut fs = self.free_set.lock().unwrap_or_else(|e| e.into_inner());
            if !fs.insert(slot) {
                if trace {
                    eprintln!("[slot] DUP-RELEASE {slot} tag={tag} free={}", self.free_count());
                }
                return;
            }
        }
        self.free
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .push(slot);
    }

    /// 看对端 region 里某个槽位
    pub fn view(&self, slot: u32, len: u32) -> Option<&[u8]> {
        if (slot as usize) >= self.slot_count || len as usize > self.slot_size {
            return None;
        }
        let off = self.peer_off + slot as usize * self.slot_size;
        let map = unsafe { &*self.map.get() };
        Some(&map[off..off + len as usize])
    }
}
