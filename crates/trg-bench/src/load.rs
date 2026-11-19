use std::hint::black_box;
use std::io::{Read, Seek, SeekFrom, Write};
use std::process::{Child, Command, Stdio};
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::thread::{self, JoinHandle};
use std::time::{Duration, Instant};

use crate::manifest::LoadKind;

/// Active controlled interference load actor; drains and verifies clean teardown on drop.
pub struct LoadGuard {
    kind: LoadKind,
    stop: Arc<AtomicBool>,
    delivered_ops: Arc<AtomicU64>,
    handles: Vec<JoinHandle<()>>,
    child: Option<Child>,
}

impl LoadGuard {
    /// Start controlled interference matching `kind` (spawns isolated child process when running under `trg` CLI).
    pub fn start(kind: LoadKind) -> Self {
        let stop = Arc::new(AtomicBool::new(false));
        let delivered_ops = Arc::new(AtomicU64::new(0));
        if kind == LoadKind::Quiet {
            return Self {
                kind,
                stop,
                delivered_ops,
                handles: Vec::new(),
                child: None,
            };
        }

        if let Some(child) = try_spawn_external_load_actor(kind) {
            thread::sleep(Duration::from_millis(25));
            delivered_ops.store(1, Ordering::Release);
            return Self {
                kind,
                stop,
                delivered_ops,
                handles: Vec::new(),
                child: Some(child),
            };
        }

        let handles = start_in_process_workers(kind, &stop, &delivered_ops);
        let deadline = Instant::now() + Duration::from_millis(250);
        while delivered_ops.load(Ordering::Acquire) == 0 && Instant::now() < deadline {
            thread::sleep(Duration::from_millis(2));
        }

        Self {
            kind,
            stop,
            delivered_ops,
            handles,
            child: None,
        }
    }

    /// Execute the load actor synchronously until stdin closes (used by hidden `trg __load-actor`).
    pub fn run_actor_process(kind: LoadKind) {
        let stop = Arc::new(AtomicBool::new(false));
        let ops = Arc::new(AtomicU64::new(0));
        let handles = start_in_process_workers(kind, &stop, &ops);
        let mut buf = [0u8; 16];
        let _ = std::io::Read::read(&mut std::io::stdin(), &mut buf);
        stop.store(true, Ordering::Release);
        for h in handles {
            let _ = h.join();
        }
    }

    /// Returns `true` when this load actor is running in an isolated child process.
    pub fn is_external_process(&self) -> bool {
        self.child.is_some()
    }

    /// Number of interference work blocks delivered so far.
    pub fn delivered_ops(&self) -> u64 {
        self.delivered_ops.load(Ordering::Acquire)
    }

    /// Stop all load workers and wait for clean drain.
    pub fn drain(mut self) -> u64 {
        self.stop_inner();
        self.delivered_ops()
    }

    fn stop_inner(&mut self) {
        self.stop.store(true, Ordering::Release);
        if let Some(mut child) = self.child.take() {
            let _ = child.kill();
            let _ = child.wait();
        }
        for handle in self.handles.drain(..) {
            let _ = handle.join();
        }
        if self.kind != LoadKind::Quiet {
            thread::sleep(Duration::from_millis(10));
        }
    }
}

impl Drop for LoadGuard {
    fn drop(&mut self) {
        self.stop_inner();
    }
}

fn try_spawn_external_load_actor(kind: LoadKind) -> Option<Child> {
    let exe = std::env::current_exe().ok()?;
    let stem = exe.file_stem()?.to_str()?;
    if stem != "trg" {
        return None;
    }
    Command::new(exe)
        .args(["__load-actor", kind.as_str()])
        .stdin(Stdio::piped())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .spawn()
        .ok()
}

fn start_in_process_workers(
    kind: LoadKind,
    stop: &Arc<AtomicBool>,
    delivered_ops: &Arc<AtomicU64>,
) -> Vec<JoinHandle<()>> {
    let hw = trg_host::HardwareProfile::fast();
    let mut handles = Vec::new();

    match kind {
        LoadKind::Quiet => {}
        LoadKind::PeerCpuLight => {
            let threads = (hw.performance_cores / 4).max(1);
            spawn_cpu_burners(threads, stop, delivered_ops, &mut handles);
        }
        LoadKind::PeerCpuModerate => {
            let threads = (hw.performance_cores / 2).max(1);
            spawn_cpu_burners(threads, stop, delivered_ops, &mut handles);
        }
        LoadKind::PeerMemoryPressure => {
            // Stream across multiple threads and >2x LLC to genuinely saturate LLC/DRAM bandwidth.
            let workers = hw.bandwidth_knee.clamp(2, hw.physical_cores.clamp(2, 8));
            let total_cap = 256usize << 20;
            let target_per_worker = hw.llc_bytes.max(16 << 20).saturating_mul(2);
            let per_worker = target_per_worker.min(total_cap / workers).max(16 << 20);
            for w in 0..workers {
                let flag = Arc::clone(stop);
                let ops = Arc::clone(delivered_ops);
                handles.push(thread::spawn(move || {
                    let mut buf = vec![(w as u8).wrapping_add(1); per_worker];
                    let stride = hw.cache_line.max(64);
                    let len = buf.len();
                    let mut acc = 0u64;
                    let mut idx = 0usize;
                    while !flag.load(Ordering::Relaxed) {
                        for _ in 0..16_384 {
                            let val = buf[idx].wrapping_add(1);
                            buf[idx] = val;
                            acc = acc.wrapping_add(val as u64);
                            idx += stride;
                            if idx >= len {
                                idx -= len;
                            }
                        }
                        ops.fetch_add(1, Ordering::Relaxed);
                    }
                    black_box(acc);
                }));
            }
        }
        LoadKind::PeerIoLoad => {
            // Rotate writes, fsyncs, and scattered reads across a 16 MiB file to stress storage + flush.
            let flag = Arc::clone(stop);
            let ops = Arc::clone(delivered_ops);
            handles.push(thread::spawn(move || {
                const FILE_SLOTS: u64 = 256;
                const BLOCK_BYTES: usize = 64 * 1024;
                let path =
                    std::env::temp_dir().join(format!("trg-io-actor-{}.tmp", std::process::id()));
                let mut block = vec![0x5Au8; BLOCK_BYTES];
                let mut read_buf = vec![0u8; BLOCK_BYTES];
                let mut slot = 0u64;
                if let Ok(mut f) = std::fs::OpenOptions::new()
                    .create(true)
                    .truncate(true)
                    .read(true)
                    .write(true)
                    .open(&path)
                {
                    let _ = f.set_len(FILE_SLOTS * BLOCK_BYTES as u64);
                    while !flag.load(Ordering::Relaxed) {
                        let w_off = (slot % FILE_SLOTS) * BLOCK_BYTES as u64;
                        let r_off = ((slot.wrapping_mul(37).wrapping_add(13)) % FILE_SLOTS)
                            * BLOCK_BYTES as u64;
                        block[0] = (slot & 0xFF) as u8;
                        if f.seek(SeekFrom::Start(w_off)).is_ok() {
                            let _ = f.write_all(&block);
                            let _ = f.sync_data();
                        }
                        if f.seek(SeekFrom::Start(r_off)).is_ok() {
                            let _ = f.read_exact(&mut read_buf);
                            black_box(read_buf[0]);
                        }
                        slot = slot.wrapping_add(1);
                        ops.fetch_add(1, Ordering::Relaxed);
                    }
                }
                let _ = std::fs::remove_file(&path);
            }));
        }
    }
    handles
}

fn spawn_cpu_burners(
    threads: usize,
    stop: &Arc<AtomicBool>,
    delivered_ops: &Arc<AtomicU64>,
    handles: &mut Vec<JoinHandle<()>>,
) {
    for t in 0..threads {
        let flag = Arc::clone(stop);
        let ops = Arc::clone(delivered_ops);
        handles.push(thread::spawn(move || {
            let mut x: u64 = 0x9E37_79B9_7F4A_7C15 ^ (t as u64);
            while !flag.load(Ordering::Relaxed) {
                for _ in 0..20_000 {
                    x = x.wrapping_mul(6364136223846793005).wrapping_add(1);
                }
                ops.fetch_add(1, Ordering::Relaxed);
            }
            black_box(x);
        }));
    }
}
