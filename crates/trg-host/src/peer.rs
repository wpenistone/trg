use std::fs::OpenOptions;
use std::path::{Path, PathBuf};
use std::sync::Mutex;
use std::sync::atomic::{AtomicU64, Ordering, fence};

const SLOTS: usize = 64;
const SLOT_BYTES: usize = 64;
const MESH_BYTES: usize = SLOTS * SLOT_BYTES;
const MAGIC_U32: u32 = 0x5452_4732;
const FLAG_FOCUS: u32 = 1 << 0;
const FLAG_MEM_CRITICAL: u32 = 1 << 1;
const PEER_TTL_MS: u64 = 5_000;

#[repr(C, align(64))]
struct MeshSlot {
    owner: AtomicU64,
    seq: AtomicU64,
    heartbeat_ms: AtomicU64,
    flags_threads: AtomicU64,
    reclaimable_bytes: AtomicU64,
    memory_demand_bytes: AtomicU64,
    _pad: [AtomicU64; 2],
}

const _: () = assert!(std::mem::size_of::<MeshSlot>() == SLOT_BYTES);

/// Snapshot of active peer processes sharing the same coordination namespace.
#[derive(Clone, Copy, Debug, Default, Eq, PartialEq)]
pub struct PeerSummary {
    /// Number of other live peer instances seen within the heartbeat TTL.
    pub active_peers: usize,
    /// `true` if any other live peer currently holds interactive focus.
    pub peer_focus_active: bool,
    /// `true` if any other live peer flagged critical memory pressure.
    pub peer_memory_critical: bool,
    /// Sum of reclaimable cache bytes advertised by live peers.
    pub peer_reclaimable_bytes: u64,
    /// Sum of concurrent worker threads advertised by live peers.
    pub peer_thread_demand: usize,
    /// Sum of working-set memory demand in bytes advertised by live peers.
    pub peer_memory_demand_bytes: u64,
}

/// Zero-daemon cross-process coordination bulletin backed by a 4 KiB memory-mapped atomic table.
#[derive(Debug)]
pub struct PeerMesh {
    ptr: *mut MeshSlot,
    self_id: u32,
    slot_index: usize,
    write_lock: Mutex<()>,
}

unsafe impl Send for PeerMesh {}
unsafe impl Sync for PeerMesh {}

impl PeerMesh {
    /// Join or create a per-user peer mesh in `std::env::temp_dir()` for `namespace`.
    pub fn join(namespace: &str) -> Option<Self> {
        let clean: String = namespace
            .chars()
            .filter(|c| c.is_ascii_alphanumeric() || *c == '_' || *c == '-')
            .collect();
        if clean.is_empty() {
            return None;
        }
        let user_tag = current_user_tag();
        let path = std::env::temp_dir().join(format!("trg-mesh-{user_tag}-{clean}.bin"));
        Self::join_at(path, std::process::id())
    }

    /// Join a peer mesh at an explicit file path with a caller-provided instance ID.
    pub fn join_at(path: impl Into<PathBuf>, instance_id: u32) -> Option<Self> {
        let path = path.into();
        let ptr = map_mesh_file(&path)?;
        let self_id = instance_id.max(1);
        let slots = unsafe { std::slice::from_raw_parts(ptr, SLOTS) };
        let slot_index = choose_slot(slots, self_id);
        let mesh = Self {
            ptr,
            self_id,
            slot_index,
            write_lock: Mutex::new(()),
        };
        mesh.publish_demand(false, false, 0, 0, 0);
        Some(mesh)
    }

    /// Publish this process's live focus, memory-critical flag, and reclaimable byte count.
    pub fn publish(&self, focus_active: bool, memory_critical: bool, reclaimable_bytes: u64) {
        self.publish_demand(focus_active, memory_critical, reclaimable_bytes, 0, 0);
    }

    /// Publish live focus, memory pressure, reclaimable cache bytes, and active core/memory demand.
    pub fn publish_demand(
        &self,
        focus_active: bool,
        memory_critical: bool,
        reclaimable_bytes: u64,
        thread_demand: u32,
        memory_demand_bytes: u64,
    ) {
        let _guard = self.write_lock.lock().unwrap_or_else(|e| e.into_inner());
        let slot = &self.slots()[self.slot_index];
        let mut flags = 0u32;
        if focus_active {
            flags |= FLAG_FOCUS;
        }
        if memory_critical {
            flags |= FLAG_MEM_CRITICAL;
        }
        let flags_threads = ((thread_demand as u64) << 32) | (flags as u64);
        slot.owner
            .store(encode_owner(self.self_id), Ordering::Release);
        let odd = (slot.seq.load(Ordering::Relaxed) & !1).wrapping_add(1);
        slot.seq.store(odd, Ordering::Release);
        fence(Ordering::Release);
        slot.heartbeat_ms.store(monotonic_ms(), Ordering::Relaxed);
        slot.flags_threads.store(flags_threads, Ordering::Relaxed);
        slot.reclaimable_bytes
            .store(reclaimable_bytes, Ordering::Relaxed);
        slot.memory_demand_bytes
            .store(memory_demand_bytes, Ordering::Relaxed);
        slot.seq.store(odd.wrapping_add(1), Ordering::Release);
    }

    /// Inspect all other live peer instances in this namespace without syscalls or locks.
    pub fn summary(&self) -> PeerSummary {
        let now = monotonic_ms();
        let mut out = PeerSummary::default();
        for slot in self.slots() {
            let Some((id, hb, flags, threads, reclaimable, mem_demand)) = read_slot(slot) else {
                continue;
            };
            if id == self.self_id
                || now.saturating_sub(hb) > PEER_TTL_MS
                || hb > now.saturating_add(60_000)
            {
                continue;
            }
            out.active_peers += 1;
            if flags & FLAG_FOCUS != 0 {
                out.peer_focus_active = true;
            }
            if flags & FLAG_MEM_CRITICAL != 0 {
                out.peer_memory_critical = true;
            }
            out.peer_reclaimable_bytes = out.peer_reclaimable_bytes.saturating_add(reclaimable);
            out.peer_thread_demand = out.peer_thread_demand.saturating_add(threads as usize);
            out.peer_memory_demand_bytes = out.peer_memory_demand_bytes.saturating_add(mem_demand);
        }
        out
    }

    /// Fast lock-free check for whether any other live peer currently holds interactive focus.
    pub fn peer_focus_active(&self) -> bool {
        self.summary().peer_focus_active
    }

    fn slots(&self) -> &[MeshSlot] {
        unsafe { std::slice::from_raw_parts(self.ptr, SLOTS) }
    }

    fn clear_slot(&self) {
        let _guard = self.write_lock.lock().unwrap_or_else(|e| e.into_inner());
        let slot = &self.slots()[self.slot_index];
        let my_owner = encode_owner(self.self_id);
        if slot
            .owner
            .compare_exchange(my_owner, 0, Ordering::AcqRel, Ordering::Relaxed)
            .is_ok()
        {
            slot.heartbeat_ms.store(0, Ordering::Relaxed);
            slot.flags_threads.store(0, Ordering::Relaxed);
            slot.reclaimable_bytes.store(0, Ordering::Relaxed);
            slot.memory_demand_bytes.store(0, Ordering::Relaxed);
        }
    }
}

impl Drop for PeerMesh {
    fn drop(&mut self) {
        self.clear_slot();
        unmap_mesh(self.ptr);
    }
}

fn encode_owner(id: u32) -> u64 {
    ((MAGIC_U32 as u64) << 32) | (id as u64)
}

fn decode_owner(raw: u64) -> Option<u32> {
    if (raw >> 32) as u32 != MAGIC_U32 {
        return None;
    }
    let id = raw as u32;
    (id != 0).then_some(id)
}

fn read_slot(slot: &MeshSlot) -> Option<(u32, u64, u32, u32, u64, u64)> {
    let raw_owner = slot.owner.load(Ordering::Acquire);
    let id = decode_owner(raw_owner)?;
    for _ in 0..8 {
        let s1 = slot.seq.load(Ordering::Acquire);
        if s1 & 1 != 0 {
            std::hint::spin_loop();
            continue;
        }
        let hb = slot.heartbeat_ms.load(Ordering::Relaxed);
        let ft = slot.flags_threads.load(Ordering::Relaxed);
        let rec = slot.reclaimable_bytes.load(Ordering::Relaxed);
        let mem = slot.memory_demand_bytes.load(Ordering::Relaxed);
        fence(Ordering::Acquire);
        let s2 = slot.seq.load(Ordering::Relaxed);
        if s1 == s2 && slot.owner.load(Ordering::Acquire) == raw_owner {
            let flags = ft as u32;
            let threads = (ft >> 32) as u32;
            return Some((id, hb, flags, threads, rec, mem));
        }
    }
    None
}

fn choose_slot(slots: &[MeshSlot], self_id: u32) -> usize {
    let start = slot_hash(self_id);
    let my_owner = encode_owner(self_id);
    let now = monotonic_ms();
    for step in 0..SLOTS {
        let idx = (start + step) % SLOTS;
        let slot = &slots[idx];
        let cur = slot.owner.load(Ordering::Acquire);
        if cur == my_owner {
            return idx;
        }
        let claimable = if cur == 0 || decode_owner(cur).is_none() {
            true
        } else {
            let hb = slot.heartbeat_ms.load(Ordering::Acquire);
            now.saturating_sub(hb) > PEER_TTL_MS || hb > now.saturating_add(60_000)
        };
        if claimable
            && slot
                .owner
                .compare_exchange(cur, my_owner, Ordering::AcqRel, Ordering::Acquire)
                .is_ok()
        {
            return idx;
        }
    }
    slots[start].owner.store(my_owner, Ordering::Release);
    start
}

fn slot_hash(id: u32) -> usize {
    let mut x = id.wrapping_mul(0x9e37_79b1);
    x ^= x >> 16;
    x = x.wrapping_mul(0x85eb_ca6b);
    x ^= x >> 13;
    (x as usize) % SLOTS
}

fn current_user_tag() -> String {
    #[cfg(unix)]
    {
        format!("u{}", unsafe { libc::geteuid() })
    }
    #[cfg(not(unix))]
    {
        let raw = std::env::var("USERNAME")
            .or_else(|_| std::env::var("USER"))
            .unwrap_or_else(|_| "user".into());
        let mut h = 0x811c_9dc5u32;
        for b in raw.as_bytes() {
            h ^= *b as u32;
            h = h.wrapping_mul(0x0100_0193);
        }
        format!("u{h:08x}")
    }
}

#[cfg(windows)]
fn monotonic_ms() -> u64 {
    #[link(name = "kernel32")]
    unsafe extern "system" {
        fn GetTickCount64() -> u64;
    }
    unsafe { GetTickCount64() }
}

#[cfg(unix)]
fn monotonic_ms() -> u64 {
    let mut ts = libc::timespec {
        tv_sec: 0,
        tv_nsec: 0,
    };
    let rc = unsafe { libc::clock_gettime(libc::CLOCK_MONOTONIC, &mut ts) };
    if rc == 0 && ts.tv_sec >= 0 && ts.tv_nsec >= 0 {
        (ts.tv_sec as u64)
            .saturating_mul(1_000)
            .saturating_add((ts.tv_nsec as u64) / 1_000_000)
    } else {
        0
    }
}

#[cfg(unix)]
fn map_mesh_file(path: &Path) -> Option<*mut MeshSlot> {
    use std::os::unix::io::AsRawFd;

    let file = OpenOptions::new()
        .read(true)
        .write(true)
        .create(true)
        .truncate(false)
        .open(path)
        .ok()?;
    let len = file.metadata().map(|m| m.len()).unwrap_or(0);
    if len < MESH_BYTES as u64 {
        let _ = file.set_len(MESH_BYTES as u64);
        if file.metadata().map(|m| m.len()).unwrap_or(0) < MESH_BYTES as u64 {
            return None;
        }
    }
    let ptr = unsafe {
        libc::mmap(
            std::ptr::null_mut(),
            MESH_BYTES,
            libc::PROT_READ | libc::PROT_WRITE,
            libc::MAP_SHARED,
            file.as_raw_fd(),
            0,
        )
    };
    if ptr.is_null() || ptr == libc::MAP_FAILED {
        None
    } else {
        Some(ptr.cast::<MeshSlot>())
    }
}

#[cfg(unix)]
fn unmap_mesh(ptr: *mut MeshSlot) {
    if !ptr.is_null() {
        unsafe {
            let _ = libc::munmap(ptr.cast::<libc::c_void>(), MESH_BYTES);
        }
    }
}

#[cfg(windows)]
fn map_mesh_file(path: &Path) -> Option<*mut MeshSlot> {
    use std::os::windows::io::AsRawHandle;

    #[link(name = "kernel32")]
    unsafe extern "system" {
        fn CreateFileMappingW(
            file: *mut core::ffi::c_void,
            attrs: *const core::ffi::c_void,
            protect: u32,
            max_high: u32,
            max_low: u32,
            name: *const u16,
        ) -> *mut core::ffi::c_void;
        fn MapViewOfFile(
            mapping: *mut core::ffi::c_void,
            access: u32,
            off_high: u32,
            off_low: u32,
            bytes: usize,
        ) -> *mut core::ffi::c_void;
        fn CloseHandle(h: *mut core::ffi::c_void) -> i32;
    }
    const PAGE_READWRITE: u32 = 0x04;
    const FILE_MAP_READ_WRITE: u32 = 0x0006;

    let file = OpenOptions::new()
        .read(true)
        .write(true)
        .create(true)
        .truncate(false)
        .open(path)
        .ok()?;
    let len = file.metadata().map(|m| m.len()).unwrap_or(0);
    if len < MESH_BYTES as u64 {
        let _ = file.set_len(MESH_BYTES as u64);
    }
    let mapping = unsafe {
        CreateFileMappingW(
            file.as_raw_handle(),
            std::ptr::null(),
            PAGE_READWRITE,
            0,
            MESH_BYTES as u32,
            std::ptr::null(),
        )
    };
    if mapping.is_null() {
        return None;
    }
    let view = unsafe { MapViewOfFile(mapping, FILE_MAP_READ_WRITE, 0, 0, MESH_BYTES) };
    unsafe {
        let _ = CloseHandle(mapping);
    }
    if view.is_null() {
        None
    } else {
        Some(view.cast::<MeshSlot>())
    }
}

#[cfg(windows)]
fn unmap_mesh(ptr: *mut MeshSlot) {
    #[link(name = "kernel32")]
    unsafe extern "system" {
        fn UnmapViewOfFile(base: *const core::ffi::c_void) -> i32;
    }
    if !ptr.is_null() {
        unsafe {
            let _ = UnmapViewOfFile(ptr.cast::<core::ffi::c_void>());
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn mmap_peer_mesh_propagates_demand_and_handles_concurrent_joins() {
        let path = std::env::temp_dir().join(format!("trg-mmap-peer-{}.bin", std::process::id()));
        let _ = std::fs::remove_file(&path);

        let peers: Vec<PeerMesh> = std::thread::scope(|s| {
            let handles: Vec<_> = (1u32..=8)
                .map(|id| {
                    let p = path.clone();
                    s.spawn(move || PeerMesh::join_at(p, 1000 + id).expect("join peer"))
                })
                .collect();
            handles.into_iter().map(|h| h.join().unwrap()).collect()
        });

        peers[0].publish_demand(true, false, 8192, 4, 1_048_576);
        peers[1].publish_demand(false, true, 4096, 2, 2_097_152);

        let sum = peers[2].summary();
        assert_eq!(sum.active_peers, 7);
        assert!(sum.peer_focus_active);
        assert!(sum.peer_memory_critical);
        assert_eq!(sum.peer_reclaimable_bytes, 12_288);
        assert_eq!(sum.peer_thread_demand, 6);
        assert_eq!(sum.peer_memory_demand_bytes, 3_145_728);

        drop(peers);
        let _ = std::fs::remove_file(&path);
    }
}
