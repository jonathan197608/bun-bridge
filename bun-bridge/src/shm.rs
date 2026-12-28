//! Shared-memory arena: each side owns one region of fixed slots, shared through a file mapping.
//!
//! Layout (all little-endian):
//!   [0..4)   magic "RSHM"
//!   [4..8)   version u32
//!   [8..12)  slot_size u32
//!   [12..16) slot_count u32
//!   [16..24) region_a_off / region_a_len
//!   [24..32) region_b_off / region_b_len
//!   then region A and region B, each with slot_count slots
//!
//! Key rule: **each side allocates only from its own region and writes only its own region**,
//! so allocation is single-threaded and needs no atomics or cross-process locks.

use std::cell::UnsafeCell;
use std::fs::OpenOptions;
use std::sync::Mutex;

use memmap2::{MmapMut, MmapOptions};

pub const MAGIC: &[u8; 4] = b"RSHM";
pub const VERSION: u32 = 1;
pub const HEADER_LEN: usize = 64;

pub struct Shm {
    /// Own region is writable, peer region is read-only. The mapping stays alive for the pointer's lifetime.
    _map: UnsafeCell<MmapMut>,
    /// Stable mapping base. Byte slices are built only for the disjoint own/peer slot regions.
    base: *mut u8,
    slot_size: usize,
    slot_count: usize,
    own_off: usize,
    peer_off: usize,
    free: Mutex<Vec<u32>>,
    /// Slots currently held by this side (per-side quota)
    /// Held slot -> class (true = request, false = response)
    held: Mutex<std::collections::HashMap<u32, bool>>,
    /// Idempotency ledger: slots already in the free list (double frees do not count twice)
    free_set: Mutex<std::collections::HashSet<u32>>,
    /// Serializes multi-slot allocations so a per-class quota check cannot race with another sender
    alloc_lock: Mutex<()>,
    /// Serializes writes through the safe `put` API, including repeated writes to the same slot.
    write_lock: Mutex<()>,
    /// Identity (dev, ino) of the file this creator created, so cleanup never unlinks a replaced path
    fresh_ident: Option<(u64, u64)>,
}

// Safety: `_map` owns the allocation behind `base` for the lifetime of `Shm`. Safe APIs only form
// byte slices inside the own or peer region, which never overlap. Writes are serialized by
// `write_lock`, and allocation/free metadata is guarded by mutexes.
unsafe impl Send for Shm {}
unsafe impl Sync for Shm {}

const LIMIT: usize = 0xffff_0000; // header offsets are u32; keep some headroom
const MAX_SLOT_SIZE: usize = u32::MAX as usize;
const MAX_SLOTS: usize = 1 << 20;

fn rd_u32(map: &MmapMut, at: usize) -> u32 {
    u32::from_le_bytes(map[at..at + 4].try_into().unwrap())
}

fn bad_shm(msg: impl Into<String>) -> std::io::Error {
    std::io::Error::new(std::io::ErrorKind::InvalidData, msg.into())
}

#[cfg(unix)]
fn file_identity(f: &std::fs::File) -> Option<(u64, u64)> {
    use std::os::unix::fs::MetadataExt;
    let md = f.metadata().ok()?;
    Some((md.dev(), md.ino()))
}

#[cfg(not(unix))]
fn file_identity(_f: &std::fs::File) -> Option<(u64, u64)> {
    Some((0, 0))
}

/// Remove `path` only when it still names the exact file we created. A pre-existing or
/// replaced path (possibly owned by another process) must never be unlinked on cleanup.
pub(crate) fn remove_fresh(path: &std::path::Path, ident: Option<(u64, u64)>) {
    let Some((dev, ino)) = ident else {
        return;
    };
    #[cfg(unix)]
    {
        use std::os::unix::fs::MetadataExt;
        if let Ok(md) = std::fs::metadata(path) {
            if md.dev() == dev && md.ino() == ino {
                let _ = std::fs::remove_file(path);
            }
        }
    }
    #[cfg(not(unix))]
    {
        let _ = (dev, ino);
        let _ = std::fs::remove_file(path);
    }
}

/// RAII cleanup for a freshly created arena file during `Shm::create`.
struct FreshGuard {
    path: std::path::PathBuf,
    ident: Option<(u64, u64)>,
    armed: bool,
}

impl FreshGuard {
    fn new(path: &str, ident: Option<(u64, u64)>) -> Self {
        Self { path: std::path::PathBuf::from(path), ident, armed: true }
    }
    fn disarm(&mut self) {
        self.armed = false;
    }
}

impl Drop for FreshGuard {
    fn drop(&mut self) {
        if self.armed {
            remove_fresh(&self.path, self.ident);
        }
    }
}

#[cfg(unix)]
fn pid_alive(pid: u32) -> bool {
    // kill(pid, 0) succeeds for a live process; EPERM also means it exists.
    unsafe {
        libc::kill(pid as libc::pid_t, 0) == 0
            || std::io::Error::last_os_error().raw_os_error() == Some(libc::EPERM)
    }
}

/// Create/reuse the arena file without following symlinks or exposing payloads to other users.
/// Reuse (e.g. a fixed `RPC_SHM` path after a crash) is allowed only for a regular file owned
/// by this uid; permissions are tightened to 0600 before any truncation.
#[cfg(unix)]
fn open_arena(path: &str, len: usize) -> std::io::Result<(std::fs::File, Option<(u64, u64)>)> {
    use std::os::unix::fs::{MetadataExt, OpenOptionsExt, PermissionsExt};
    let opts = |fresh: bool| {
        let mut o = OpenOptions::new();
        o.read(true).write(true).mode(0o600).custom_flags(libc::O_NOFOLLOW);
        if fresh {
            o.create_new(true);
        } else {
            o.create(true);
        }
        o
    };
    let (f, ident) = match opts(true).open(path) {
        Ok(f) => {
            let ident = file_identity(&f);
            (f, ident)
        }
        Err(e) if e.kind() == std::io::ErrorKind::AlreadyExists => {
            use std::io::Read;
            let mut f = opts(false).open(path)?;
            let md = f.metadata()?;
            if !md.file_type().is_file() || md.uid() != unsafe { libc::geteuid() } {
                return Err(std::io::Error::new(
                    std::io::ErrorKind::PermissionDenied,
                    "refusing to reuse shm file not owned by this user",
                ));
            }
            // A fixed RPC_SHM path may be reused after a crash, but never while another
            // process still owns a live arena: truncating it would corrupt in-flight slots.
            // Offset 32..36 stores the creator pid, written last during initialization.
            let mut hdr = [0u8; 36];
            let mut got = 0;
            while got < hdr.len() {
                match f.read(&mut hdr[got..]) {
                    Ok(0) => break,
                    Ok(n) => got += n,
                    Err(e) if e.kind() == std::io::ErrorKind::Interrupted => continue,
                    Err(e) => return Err(e),
                }
            }
            if got == hdr.len() && &hdr[0..4] == MAGIC {
                let pid = u32::from_le_bytes(hdr[32..36].try_into().unwrap());
                if pid != 0 && pid_alive(pid) {
                    return Err(std::io::Error::new(
                        std::io::ErrorKind::ResourceBusy,
                        format!("shm arena at {path} is in use by pid {pid}"),
                    ));
                }
            }
            f.set_permissions(std::fs::Permissions::from_mode(0o600))?;
            f.set_len(0)?;
            (f, None) // reused arena: never unlink on a later failure
        }
        Err(e) => return Err(e),
    };
    if let Err(e) = f.set_len(len as u64) {
        remove_fresh(std::path::Path::new(path), ident);
        return Err(e);
    }
    Ok((f, ident))
}

#[cfg(not(unix))]
fn open_arena(path: &str, len: usize) -> std::io::Result<(std::fs::File, Option<(u64, u64)>)> {
    let f = OpenOptions::new()
        .read(true)
        .write(true)
        .create_new(true)
        .open(path)?;
    let ident = file_identity(&f);
    if let Err(e) = f.set_len(len as u64) {
        remove_fresh(std::path::Path::new(path), ident);
        return Err(e);
    }
    Ok((f, ident))
}

impl Shm {
    fn file_len(slot_size: usize, slot_count: usize) -> Option<usize> {
        let region = slot_size.checked_mul(slot_count)?.checked_mul(2)?;
        HEADER_LEN
            .checked_add(region)?
            .checked_add(4095)
            .map(|n| n / 4096 * 4096)
    }

    /// Creator side: region A belongs to self
    /// Free bytes on the target directory (0 when unavailable)
    #[cfg(unix)]
    fn avail_bytes(path: &str) -> u64 {
        // A bare relative filename has an empty parent; statvfs("") fails and skips the check.
        let dir = std::path::Path::new(path)
            .parent()
            .and_then(|p| p.to_str())
            .filter(|p| !p.is_empty())
            .unwrap_or(".")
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

    #[cfg(not(unix))]
    fn avail_bytes(_path: &str) -> u64 {
        0
    }

    pub fn create(path: &str, slot_size: usize, mut slot_count: usize) -> std::io::Result<Shm> {
        if slot_size == 0 || slot_count == 0 {
            return Err(bad_shm("slot_size and slot_count must be non-zero"));
        }
        // Header offsets are u32 and free/held vectors are materialized per slot; reject absurd
        // values before any arithmetic so RPC_SHM_SLOT / RPC_SHM_COUNT can never overflow or OOM.
        if slot_size > MAX_SLOT_SIZE || slot_count > MAX_SLOTS {
            return Err(bad_shm("slot_size or slot_count exceeds supported range"));
        }
        // Writing past tmpfs capacity raises SIGBUS, and header offsets are u32. Both caps constrain the slot count up front.
        let len = Self::file_len(slot_size, slot_count)
            .ok_or_else(|| bad_shm("shm size overflow"))?;
        if len > LIMIT {
            slot_count = ((LIMIT - HEADER_LEN) / 2 / slot_size).max(1);
        }
        let avail = Self::avail_bytes(path);
        let len = Self::file_len(slot_size, slot_count)
            .ok_or_else(|| bad_shm("shm size overflow"))?;
        if avail > 0 && len as u64 > avail {
            let fit = ((avail as f64 * 0.9 - HEADER_LEN as f64) / (2.0 * slot_size as f64)) as usize;
            if fit < 1 {
                let one = Self::file_len(slot_size, 1)
                    .ok_or_else(|| bad_shm("shm size overflow"))?;
                return Err(std::io::Error::new(
                    std::io::ErrorKind::Other,
                    format!(
                        "/dev/shm too small: one slot needs {} MiB, {} MiB available",
                        one / 1024 / 1024,
                        avail / 1024 / 1024
                    ),
                ));
            }
            eprintln!(
                "[shm] {} MiB available: slot count {} -> {}",
                avail / 1024 / 1024,
                slot_count,
                fit
            );
            // Re-apply the u32 offset cap: a large `avail` with a large slot_size could otherwise
            // make `fit.min(MAX_SLOTS)` exceed LIMIT and truncate the header offsets written below.
            let by_limit = ((LIMIT - HEADER_LEN) / 2 / slot_size).max(1);
            slot_count = fit.min(MAX_SLOTS).min(by_limit);
        }
        let len = Self::file_len(slot_size, slot_count)
            .ok_or_else(|| bad_shm("shm size overflow"))?;
        if len > LIMIT {
            return Err(bad_shm("shm size exceeds u32 offset limit: shrink RPC_SHM_SLOT"));
        }
        let (f, ident) = open_arena(path, len)?;
        let mut fresh = FreshGuard::new(path, ident);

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
        // Written last: an existing arena with a live creator pid must never be reinitialized.
        map[32..36].copy_from_slice(&std::process::id().to_le_bytes());

        let base = map.as_mut_ptr();
        let shm = Shm {
            _map: UnsafeCell::new(map),
            base,
            slot_size,
            slot_count,
            own_off: a_off,
            peer_off: b_off,
            free: Mutex::new((0..slot_count as u32).collect()),
            held: Mutex::new(Default::default()),
            free_set: Mutex::new((0..slot_count as u32).collect()),
            alloc_lock: Mutex::new(()),
            write_lock: Mutex::new(()),
            fresh_ident: ident,
        };
        fresh.disarm();
        Ok(shm)
    }

    /// Identity of the file created by this side (None for a joiner or reused arena).
    pub(crate) fn fresh_identity(&self) -> Option<(u64, u64)> {
        self.fresh_ident
    }

    /// Joiner side: region B belongs to self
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
        #[cfg(unix)]
        let f = {
            use std::os::unix::fs::OpenOptionsExt;
            OpenOptions::new()
                .read(true)
                .write(true)
                .custom_flags(libc::O_NOFOLLOW)
                .open(path)?
        };
        #[cfg(not(unix))]
        let f = OpenOptions::new().read(true).write(true).open(path)?;
        // Joining must apply the same file-identity rules as reuse: a regular file owned by this uid.
        let md = f.metadata()?;
        if !md.file_type().is_file() {
            return Err(bad_shm("shm path is not a regular file"));
        }
        #[cfg(unix)]
        {
            use std::os::unix::fs::MetadataExt;
            if md.uid() != unsafe { libc::geteuid() } {
                return Err(std::io::Error::new(
                    std::io::ErrorKind::PermissionDenied,
                    "refusing to open shm file not owned by this user",
                ));
            }
        }
        let map = unsafe { MmapOptions::new().map_mut(&f)? };
        if map.len() < HEADER_LEN {
            return Err(bad_shm("short shm header"));
        }
        if &map[0..4] != MAGIC {
            return Err(bad_shm("bad shm magic"));
        }
        if rd_u32(&map, 4) != VERSION {
            return Err(bad_shm("bad shm version"));
        }
        let slot_size = rd_u32(&map, 8) as usize;
        let slot_count = rd_u32(&map, 12) as usize;
        if slot_size > MAX_SLOT_SIZE || slot_count > MAX_SLOTS {
            return Err(bad_shm("bad shm slot bounds"));
        }
        let a_off = rd_u32(&map, 16) as usize;
        let a_len = rd_u32(&map, 20) as usize;
        let b_off = rd_u32(&map, 24) as usize;
        let b_len = rd_u32(&map, 28) as usize;
        let expected_len = slot_size
            .checked_mul(slot_count)
            .ok_or_else(|| bad_shm("shm size overflow"))?;
        if slot_size == 0
            || slot_count == 0
            || a_len != expected_len
            || b_len != expected_len
            || a_off < HEADER_LEN
            || a_off.checked_add(a_len) != Some(b_off)
            || b_off.checked_add(b_len).map_or(true, |end| end > map.len())
        {
            return Err(bad_shm("bad shm region layout"));
        }

        let base = map.as_ptr() as *mut u8;
        Ok(Shm {
            _map: UnsafeCell::new(map),
            base,
            slot_size,
            slot_count,
            own_off: b_off,
            peer_off: a_off,
            free: Mutex::new((0..slot_count as u32).collect()),
            held: Mutex::new(Default::default()),
            free_set: Mutex::new((0..slot_count as u32).collect()),
            alloc_lock: Mutex::new(()),
            write_lock: Mutex::new(()),
            fresh_ident: None,
        })
    }

    /// Reserve a slot for bytes; returns None when none is free or the payload is too large, and the caller falls back to inline
    /// Reserve without writing (helps retry loops avoid repeated memcpy)
    pub fn alloc(&self, len: usize) -> Option<u32> {
        self.alloc_cls(len, true)
    }

    /// cls=true counts as request, false as response (separate quotas)
    pub fn alloc_cls(&self, len: usize, cls: bool) -> Option<u32> {
        let _guard = self.alloc_lock.lock().unwrap_or_else(|e| e.into_inner());
        self.alloc_cls_inner(len, cls)
    }

    fn alloc_cls_inner(&self, len: usize, cls: bool) -> Option<u32> {
        if len > self.slot_size {
            return None;
        }
        let slot = self.free.lock().unwrap_or_else(|e| e.into_inner()).pop()?;
        self.free_set.lock().unwrap_or_else(|e| e.into_inner()).remove(&slot);
        self.held.lock().unwrap_or_else(|e| e.into_inner()).insert(slot, cls);
        Some(slot)
    }

    /// Reserve every slot of a single frame atomically under `quota` for this class.
    /// Concurrent senders must not collectively exceed the per-class quota and starve responses.
    pub fn alloc_batch(
        &self,
        blobs: &[Vec<u8>],
        cls: bool,
        quota: usize,
    ) -> Option<Vec<(u32, u32)>> {
        let _guard = self.alloc_lock.lock().unwrap_or_else(|e| e.into_inner());
        if blobs.len() > quota.saturating_sub(self.held_count(Some(cls))) {
            return None;
        }
        let mut descs = Vec::with_capacity(blobs.len());
        for b in blobs {
            let Some(slot) = self.alloc_cls_inner(b.len(), cls) else {
                for (s, _) in &descs {
                    self.release_tagged(*s, "alloc_batch.partial");
                }
                return None;
            };
            self.put(slot, b);
            descs.push((slot, b.len() as u32));
        }
        Some(descs)
    }

    /// Slots held by this side (cls: Some(true)=requests, Some(false)=responses, None=all)
    pub fn held_count(&self, cls: Option<bool>) -> usize {
        let h = self.held.lock().unwrap_or_else(|e| e.into_inner());
        match cls {
            None => h.len(),
            Some(c) => h.values().filter(|v| **v == c).count(),
        }
    }

    /// Copy bytes into an already reserved slot; returns false (instead of panicking) on bad bounds
    pub fn put(&self, slot: u32, bytes: &[u8]) -> bool {
        if (slot as usize) >= self.slot_count || bytes.len() > self.slot_size {
            return false;
        }
        let off = self.own_off + slot as usize * self.slot_size;
        let _guard = self.write_lock.lock().unwrap_or_else(|e| e.into_inner());
        // Safety: the mapping outlives `self`; this range is in `self`'s own region. The write
        // lock excludes every other `put` touching that region.
        let dst = unsafe { std::slice::from_raw_parts_mut(self.base.add(off), bytes.len()) };
        dst.copy_from_slice(bytes);
        true
    }

    pub fn alloc_write(&self, bytes: &[u8]) -> Option<(u32, u32)> {
        let slot = self.alloc(bytes.len())?;
        self.put(slot, bytes);
        Some((slot, bytes.len() as u32))
    }

    /// Free slots the peer has finished with (called after its ack arrives)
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

    /// View one slot in the peer region
    pub fn view(&self, slot: u32, len: u32) -> Option<&[u8]> {
        if (slot as usize) >= self.slot_count || len as usize > self.slot_size {
            return None;
        }
        let off = self.peer_off + slot as usize * self.slot_size;
        // Safety: the mapping outlives `self`; this range is in the peer region, which safe writes
        // never touch. The returned borrow therefore cannot alias an active `put` write.
        Some(unsafe { std::slice::from_raw_parts(self.base.add(off), len as usize) })
    }
}

#[cfg(all(test, unix))]
mod tests {
    use super::*;

    #[test]
    fn concurrent_put_and_peer_view_use_disjoint_byte_borrows() {
        let p = "/tmp/bb-shm-disjoint-borrows.shm";
        let _ = std::fs::remove_file(p);
        let shm = Shm::create(p, 64, 2).unwrap();
        let peer = shm.view(0, 4).unwrap();
        assert_eq!(peer, &[0, 0, 0, 0]);
        std::thread::scope(|scope| {
            for writer in 0..4u8 {
                let shm = &shm;
                scope.spawn(move || {
                    for i in 0..1_000u32 {
                        assert!(shm.put(0, &[writer; 4]));
                        assert!(shm.put(1, &i.to_le_bytes()));
                    }
                });
            }
            for _ in 0..1_000 {
                assert_eq!(peer, &[0, 0, 0, 0]);
            }
        });
        let _ = std::fs::remove_file(p);
    }

    #[test]
    fn remove_fresh_only_unlinks_its_own_inode() {
        let p = "/tmp/bb-remove-fresh-inode.shm";
        let bak = "/tmp/bb-remove-fresh-inode.bak";
        let _ = std::fs::remove_file(p);
        let _ = std::fs::remove_file(bak);
        std::fs::write(p, b"original").unwrap();
        let ident = file_identity(&std::fs::File::open(p).unwrap());
        // Rename the original away (keeping its inode alive) before creating the replacement:
        // tmpfs can immediately reuse a just-unlinked inode, which would make the two ids equal.
        std::fs::rename(p, bak).unwrap();
        std::fs::write(p, b"replacement").unwrap();
        let other = file_identity(&std::fs::File::open(p).unwrap());
        assert_ne!(ident, other);
        remove_fresh(std::path::Path::new(p), ident);
        assert_eq!(std::fs::read(p).unwrap(), b"replacement", "replaced path must survive cleanup");
        remove_fresh(std::path::Path::new(p), other);
        assert!(std::fs::metadata(p).is_err(), "matching inode must be removed");
        let _ = std::fs::remove_file(bak);
    }
}
