#[derive(Clone, Copy, Debug, Default, PartialEq)]
pub(crate) struct Topology {
    pub(crate) cache_line: usize,
    pub(crate) l2_bytes: usize,
    pub(crate) llc_bytes: usize,
    pub(crate) clock_hz: f64,
    pub(crate) physical_cores: usize,
    pub(crate) logical_cores: usize,
    pub(crate) performance_cores: usize,
    pub(crate) efficiency_cores: usize,
    pub(crate) cores_per_llc_domain: usize,
    pub(crate) numa_nodes: usize,
}

impl Topology {
    pub(crate) fn detect() -> Self {
        let mut raw = RawTopology::default();
        #[cfg(target_arch = "x86_64")]
        x86_topology(&mut raw);
        #[cfg(not(target_arch = "x86_64"))]
        {
            raw.cache_line = Some(arch_cache_line());
        }
        #[cfg(target_os = "linux")]
        linux_topology(&mut raw);
        #[cfg(target_os = "macos")]
        macos_topology(&mut raw);
        #[cfg(windows)]
        windows_topology(&mut raw);

        let fallback_logical = effective_core_count().max(1);
        let raw_logical = raw
            .logical_cores
            .unwrap_or(fallback_logical)
            .max(fallback_logical)
            .clamp(1, 512);
        let raw_physical = raw.physical_cores.unwrap_or(raw_logical).clamp(1, 512);
        #[cfg(target_os = "linux")]
        let (logical_cores, physical_cores) = match cgroup_cpu_count() {
            Some(cap) => (raw_logical.min(cap).max(1), raw_physical.min(cap).max(1)),
            None => (raw_logical, raw_physical),
        };
        #[cfg(not(target_os = "linux"))]
        let (logical_cores, physical_cores) = (raw_logical, raw_physical);
        let performance_cores = raw
            .performance_cores
            .unwrap_or(physical_cores)
            .clamp(1, physical_cores);
        let efficiency_cores = raw
            .efficiency_cores
            .unwrap_or_else(|| physical_cores.saturating_sub(performance_cores))
            .min(physical_cores.saturating_sub(performance_cores));
        let cores_per_llc_domain = raw
            .cores_per_llc_domain
            .unwrap_or(performance_cores)
            .clamp(1, physical_cores);
        Self {
            cache_line: raw.cache_line.unwrap_or(arch_cache_line()).max(1),
            l2_bytes: raw.l2_bytes,
            llc_bytes: raw.llc_bytes,
            clock_hz: raw.clock_hz,
            physical_cores,
            logical_cores,
            performance_cores,
            efficiency_cores,
            cores_per_llc_domain,
            numa_nodes: raw.numa_nodes.unwrap_or(1).max(1),
        }
    }
}

#[derive(Default)]
struct RawTopology {
    cache_line: Option<usize>,
    l2_bytes: usize,
    llc_bytes: usize,
    clock_hz: f64,
    physical_cores: Option<usize>,
    logical_cores: Option<usize>,
    performance_cores: Option<usize>,
    efficiency_cores: Option<usize>,
    cores_per_llc_domain: Option<usize>,
    numa_nodes: Option<usize>,
}

pub(crate) fn effective_core_count() -> usize {
    #[cfg(target_os = "macos")]
    {
        return non_efficiency_core_count();
    }
    #[cfg(not(target_os = "macos"))]
    {
        let base = std::thread::available_parallelism()
            .map(|p| p.get())
            .unwrap_or(4);
        #[cfg(target_os = "linux")]
        if let Some(cap) = cgroup_cpu_count() {
            return base.min(cap).max(1);
        }
        base
    }
}

#[cfg(target_os = "linux")]
pub(crate) fn cgroup_cpu_count() -> Option<usize> {
    let mut cap: Option<usize> = None;
    let tighten = |cap: &mut Option<usize>, n: usize| {
        if n >= 1 {
            *cap = Some(cap.unwrap_or(usize::MAX).min(n));
        }
    };
    let cg = read_proc_self_cgroup();
    for dir in cgroup_ancestor_dirs("/sys/fs/cgroup", cg.v2.as_deref()) {
        if let Ok(raw) = std::fs::read_to_string(dir.join("cpu.max")) {
            let mut it = raw.split_whitespace();
            if let (Some(max), Some(period)) = (it.next(), it.next())
                && max != "max"
                && let (Ok(m), Ok(p)) = (max.parse::<f64>(), period.parse::<f64>())
                && p > 0.0
            {
                tighten(&mut cap, (m / p).ceil() as usize);
            }
        }
        if let Ok(raw) = std::fs::read_to_string(dir.join("cpuset.cpus.effective"))
            && let Some(cpus) = cpuset_cpus_inner(raw.trim())
        {
            tighten(&mut cap, cpus.len());
        }
    }
    for dir in cgroup_ancestor_dirs("/sys/fs/cgroup/cpu", cg.v1_cpu.as_deref()) {
        if let (Ok(q), Ok(p)) = (
            std::fs::read_to_string(dir.join("cpu.cfs_quota_us")),
            std::fs::read_to_string(dir.join("cpu.cfs_period_us")),
        ) && let (Ok(qf), Ok(pf)) = (q.trim().parse::<f64>(), p.trim().parse::<f64>())
            && qf > 0.0
            && pf > 0.0
        {
            tighten(&mut cap, (qf / pf).ceil() as usize);
        }
    }
    for dir in cgroup_ancestor_dirs("/sys/fs/cgroup/cpuset", cg.v1_cpuset.as_deref()) {
        if let Ok(raw) = std::fs::read_to_string(dir.join("cpuset.cpus"))
            && let Some(cpus) = cpuset_cpus_inner(raw.trim())
        {
            tighten(&mut cap, cpus.len());
        }
    }
    cap.filter(|n| *n >= 1)
}

#[cfg(not(target_os = "linux"))]
#[allow(dead_code)]
pub(crate) fn cgroup_cpu_count() -> Option<usize> {
    None
}

#[cfg(target_os = "linux")]
fn cpuset_cpus() -> Option<Vec<usize>> {
    let cg = read_proc_self_cgroup();
    for dir in cgroup_ancestor_dirs("/sys/fs/cgroup", cg.v2.as_deref()) {
        if let Ok(raw) = std::fs::read_to_string(dir.join("cpuset.cpus.effective"))
            && let Some(cpus) = cpuset_cpus_inner(raw.trim())
        {
            return Some(cpus);
        }
    }
    for dir in cgroup_ancestor_dirs("/sys/fs/cgroup/cpuset", cg.v1_cpuset.as_deref()) {
        if let Ok(raw) = std::fs::read_to_string(dir.join("cpuset.cpus"))
            && let Some(cpus) = cpuset_cpus_inner(raw.trim())
        {
            return Some(cpus);
        }
    }
    None
}

#[cfg(target_os = "linux")]
pub(crate) fn physical_perf_cpus() -> Option<Vec<usize>> {
    let allowed = cpuset_cpus();
    let groups = linux_core_groups();
    if groups.is_empty() {
        return allowed;
    }
    let caps: Vec<(u64, usize)> = groups
        .values()
        .filter_map(|(_, c)| c.map(|v| (v, 1)))
        .collect();
    let thresh = hybrid_perf_threshold(&caps, true);
    let mut perf = Vec::new();
    let mut all = Vec::new();
    for (cpus, cap) in groups.values() {
        let rep = cpus
            .iter()
            .copied()
            .find(|c| allowed.as_ref().is_none_or(|a| a.contains(c)));
        let Some(cpu) = rep else { continue };
        all.push(cpu);
        if thresh.is_none_or(|t| cap.is_some_and(|c| c >= t)) {
            perf.push(cpu);
        }
    }
    let out = if perf.is_empty() { all } else { perf };
    (!out.is_empty()).then_some(out)
}

#[cfg(windows)]
pub(crate) fn physical_perf_cpus() -> Option<Vec<usize>> {
    let cores = windows_core_records()?;
    let tiers: Vec<(u64, usize)> = cores.iter().map(|&(cls, _)| (cls as u64, 1)).collect();
    let thresh = hybrid_perf_threshold(&tiers, false);
    let mut perf = Vec::new();
    let mut all = Vec::new();
    for (cls, first_cpu) in cores {
        all.push(first_cpu);
        if thresh.is_none_or(|t| (cls as u64) >= t) {
            perf.push(first_cpu);
        }
    }
    let out = if perf.is_empty() { all } else { perf };
    (!out.is_empty()).then_some(out)
}

#[cfg(all(not(target_os = "linux"), not(windows)))]
pub(crate) fn physical_perf_cpus() -> Option<Vec<usize>> {
    None
}

#[cfg(target_os = "linux")]
pub(crate) fn sample_perf_and_eff_cpus() -> Option<(usize, usize)> {
    let groups = linux_core_groups();
    let mut best_p: Option<(u64, usize)> = None;
    let mut best_e: Option<(u64, usize)> = None;
    for (cpus, cap) in groups.values() {
        let Some(&cpu) = cpus.first() else {
            continue;
        };
        let Some(c) = *cap else {
            continue;
        };
        if best_p.is_none_or(|(bc, _)| c > bc) {
            best_p = Some((c, cpu));
        }
        if best_e.is_none_or(|(bc, _)| c < bc) {
            best_e = Some((c, cpu));
        }
    }
    match (best_p, best_e) {
        (Some((pc, pcpu)), Some((ec, ecpu))) if pc > ec && pcpu != ecpu => Some((pcpu, ecpu)),
        _ => None,
    }
}

#[cfg(windows)]
pub(crate) fn sample_perf_and_eff_cpus() -> Option<(usize, usize)> {
    let cores = windows_core_records()?;
    let max_cls = cores.iter().map(|&(c, _)| c).max()?;
    let min_cls = cores.iter().map(|&(c, _)| c).min()?;
    if max_cls <= min_cls {
        return None;
    }
    let pcpu = cores
        .iter()
        .find(|&&(c, _)| c == max_cls)
        .map(|&(_, id)| id)?;
    let ecpu = cores
        .iter()
        .find(|&&(c, _)| c == min_cls)
        .map(|&(_, id)| id)?;
    (pcpu != ecpu).then_some((pcpu, ecpu))
}

#[cfg(all(not(target_os = "linux"), not(windows)))]
pub(crate) fn sample_perf_and_eff_cpus() -> Option<(usize, usize)> {
    None
}

#[cfg(target_os = "linux")]
pub(crate) fn cgroup_memory_limit() -> Option<usize> {
    let mut limit: Option<u64> = None;
    let mut check_file = |path: std::path::PathBuf| {
        if let Ok(raw) = std::fs::read_to_string(path)
            && let Some(n) = parse_cgroup_mem_limit(raw.trim())
        {
            limit = Some(limit.map_or(n, |cur| cur.min(n)));
        }
    };
    let cg = read_proc_self_cgroup();
    for dir in cgroup_ancestor_dirs("/sys/fs/cgroup", cg.v2.as_deref()) {
        check_file(dir.join("memory.max"));
        check_file(dir.join("memory.high"));
    }
    for dir in cgroup_ancestor_dirs("/sys/fs/cgroup/memory", cg.v1_mem.as_deref()) {
        check_file(dir.join("memory.limit_in_bytes"));
    }
    check_file(std::path::PathBuf::from(
        "/sys/fs/cgroup/memory.limit_in_bytes",
    ));
    limit.and_then(|n| usize::try_from(n).ok())
}

#[cfg(not(target_os = "linux"))]
pub(crate) fn cgroup_memory_limit() -> Option<usize> {
    None
}

#[cfg(target_os = "linux")]
pub(crate) fn cgroup_memory_current() -> Option<u64> {
    let cg = read_proc_self_cgroup();
    for dir in cgroup_ancestor_dirs("/sys/fs/cgroup", cg.v2.as_deref()) {
        if let Ok(raw) = std::fs::read_to_string(dir.join("memory.current"))
            && let Ok(n) = raw.trim().parse::<u64>()
        {
            return Some(n);
        }
    }
    for dir in cgroup_ancestor_dirs("/sys/fs/cgroup/memory", cg.v1_mem.as_deref()) {
        if let Ok(raw) = std::fs::read_to_string(dir.join("memory.usage_in_bytes"))
            && let Ok(n) = raw.trim().parse::<u64>()
        {
            return Some(n);
        }
    }
    None
}

#[cfg(not(target_os = "linux"))]
pub(crate) fn cgroup_memory_current() -> Option<u64> {
    None
}

#[cfg(target_os = "linux")]
pub(crate) fn cgroup_cpu_stat_us() -> Option<(u64, u64)> {
    let cg = read_proc_self_cgroup();
    for dir in cgroup_ancestor_dirs("/sys/fs/cgroup", cg.v2.as_deref()) {
        if let Ok(raw) = std::fs::read_to_string(dir.join("cpu.stat"))
            && let Some(stat) = parse_cgroup_cpu_stat(&raw)
        {
            return Some(stat);
        }
    }
    None
}

#[cfg(not(target_os = "linux"))]
pub(crate) fn cgroup_cpu_stat_us() -> Option<(u64, u64)> {
    None
}

#[cfg(any(test, target_os = "linux"))]
#[derive(Default, Debug, PartialEq, Eq)]
struct CgroupPaths {
    v2: Option<String>,
    v1_cpu: Option<String>,
    v1_cpuset: Option<String>,
    v1_mem: Option<String>,
}

#[cfg(target_os = "linux")]
fn read_proc_self_cgroup() -> CgroupPaths {
    std::fs::read_to_string("/proc/self/cgroup")
        .map(|raw| parse_proc_self_cgroup(&raw))
        .unwrap_or_default()
}

#[cfg(any(test, target_os = "linux"))]
fn parse_proc_self_cgroup(raw: &str) -> CgroupPaths {
    let mut out = CgroupPaths::default();
    for line in raw.lines() {
        let mut parts = line.splitn(3, ':');
        let (Some(_id), Some(ctrls), Some(path)) = (parts.next(), parts.next(), parts.next())
        else {
            continue;
        };
        let path = path.trim();
        if ctrls.is_empty() {
            out.v2 = Some(path.to_owned());
            continue;
        }
        for c in ctrls.split(',') {
            match c {
                "cpu" => out.v1_cpu = Some(path.to_owned()),
                "cpuset" => out.v1_cpuset = Some(path.to_owned()),
                "memory" => out.v1_mem = Some(path.to_owned()),
                _ => {}
            }
        }
    }
    out
}

#[cfg(any(test, target_os = "linux"))]
fn cgroup_ancestor_dirs(root: &str, rel: Option<&str>) -> Vec<std::path::PathBuf> {
    let root_path = std::path::PathBuf::from(root);
    let mut dirs = Vec::new();
    if let Some(rel) = rel {
        let clean = rel.trim_start_matches('/');
        if !clean.is_empty() {
            let mut cur = root_path.join(clean);
            while cur != root_path {
                dirs.push(cur.clone());
                if !cur.pop() {
                    break;
                }
            }
        }
    }
    dirs.push(root_path);
    dirs
}

#[cfg(any(test, target_os = "linux"))]
fn parse_cgroup_mem_limit(s: &str) -> Option<u64> {
    if s == "max" || s.is_empty() {
        return None;
    }
    let n = s.parse::<u64>().ok()?;
    (n > 0 && n < (512 << 30)).then_some(n)
}

#[cfg(any(test, target_os = "linux"))]
fn parse_cgroup_cpu_stat(raw: &str) -> Option<(u64, u64)> {
    let mut usage_us = None;
    let mut throttled_us = None;
    for line in raw.lines() {
        let mut parts = line.split_whitespace();
        let Some(key) = parts.next() else { continue };
        let Some(val) = parts.next().and_then(|v| v.parse::<u64>().ok()) else {
            continue;
        };
        match key {
            "usage_usec" => usage_us = Some(val),
            "throttled_usec" => throttled_us = Some(val),
            _ => {}
        }
    }
    Some((throttled_us?, usage_us.unwrap_or(0)))
}

#[cfg(target_arch = "x86_64")]
fn x86_topology(t: &mut RawTopology) {
    use core::arch::x86_64::__cpuid_count;
    // Prefer AMD extended topology leaf when available; leaf 4 can under-report on AMD.
    let ext = __cpuid_count(0x8000_0000, 0).eax;
    if ext >= 0x8000_001D {
        let (l, l2, llc) = cpuid_cache_leaf(0x8000_001D);
        if l != 0 {
            t.cache_line = Some(l);
        }
        if l2 != 0 {
            t.l2_bytes = l2;
        }
        if llc != 0 {
            t.llc_bytes = llc;
        }
    }
    if t.llc_bytes == 0 {
        let (l, l2, llc) = cpuid_cache_leaf(4);
        if l != 0 {
            t.cache_line = Some(l);
        }
        if l2 != 0 {
            t.l2_bytes = l2;
        }
        t.llc_bytes = llc;
    }
    if let Some(mhz) = cpuid_max_freq_mhz() {
        t.clock_hz = mhz * 1e6;
    }
    if let Some(p) = cpuid_physical_cores() {
        t.physical_cores = Some(p);
    }
}

#[cfg(target_arch = "x86_64")]
fn cpuid_cache_leaf(leaf: u32) -> (usize, usize, usize) {
    use core::arch::x86_64::__cpuid_count;
    let (mut line, mut l2, mut llc) = (0usize, 0usize, 0usize);
    for sub in 0..16u32 {
        let r = __cpuid_count(leaf, sub);
        let ty = r.eax & 0x1f;
        if ty == 0 {
            break;
        }
        let level = (r.eax >> 5) & 0x7;
        let line_size = ((r.ebx & 0xfff) + 1) as usize;
        let partitions = (((r.ebx >> 12) & 0x3ff) + 1) as usize;
        let ways = (((r.ebx >> 22) & 0x3ff) + 1) as usize;
        let sets = (r.ecx + 1) as usize;
        let size = ways * partitions * line_size * sets;
        // Include Data (1) and Unified (3) caches; exclude Instruction (2).
        if ty == 1 || ty == 3 {
            line = line_size;
            if level == 2 {
                l2 = l2.max(size);
            }
            if level == 3 {
                llc = llc.max(size);
            }
        }
    }
    (line, l2, llc)
}

#[cfg(target_arch = "x86_64")]
fn cpuid_max_freq_mhz() -> Option<f64> {
    use core::arch::x86_64::{__cpuid, __cpuid_count};
    if __cpuid(0).eax < 0x16 {
        return None;
    }
    let mhz = __cpuid_count(0x16, 0).eax & 0xffff;
    (mhz != 0).then_some(mhz as f64)
}

#[cfg(target_arch = "x86_64")]
fn cpuid_physical_cores() -> Option<usize> {
    use core::arch::x86_64::{__cpuid, __cpuid_count};
    let max_leaf = __cpuid(0).eax;
    for leaf in [0x1Fu32, 0xBu32] {
        if max_leaf < leaf {
            continue;
        }
        let mut subleaves = [(0u32, 0u32, 0u32); 8];
        let mut n = 0usize;
        for sub in 0..8u32 {
            let r = __cpuid_count(leaf, sub);
            subleaves[n] = (r.eax, r.ebx, r.ecx);
            n += 1;
            if r.ebx & 0xffff == 0 || (r.ecx >> 8) & 0xff == 0 {
                break;
            }
        }
        if let Some(cores) = cores_from_leaf_b(&subleaves[..n]) {
            return Some(cores);
        }
    }
    None
}

#[cfg(any(test, target_arch = "x86_64"))]
fn cores_from_leaf_b(subleaves: &[(u32, u32, u32)]) -> Option<usize> {
    let mut smt_threads: Option<u32> = None;
    let mut smt_shift = 0u32;
    let mut pkg_threads: Option<u32> = None;
    let mut pkg_shift = 0u32;
    for &(eax, ebx, ecx) in subleaves {
        let logical = ebx & 0xffff;
        let level_type = (ecx >> 8) & 0xff;
        if logical == 0 || level_type == 0 {
            break;
        }
        let shift = eax & 0x1f;
        match level_type {
            1 => {
                if smt_threads.is_some() {
                    return None;
                }
                smt_threads = Some(logical);
                smt_shift = shift;
            }
            2 => {
                if pkg_threads.is_some() {
                    return None;
                }
                pkg_threads = Some(logical);
                pkg_shift = shift;
            }
            // V2 leaf 0x1F may list Module/Tile/Die levels above Core; keep the package total.
            3..=5 => {
                pkg_threads = Some(logical);
                pkg_shift = shift;
            }
            _ => return None,
        }
    }
    let pkg = pkg_threads?;
    if pkg == 0 || pkg_shift > 31 || pkg > (1u32 << pkg_shift) {
        return None;
    }
    match smt_threads {
        Some(smt) => {
            if smt == 0 || smt > pkg || !pkg.is_multiple_of(smt) {
                return None;
            }
            if smt_shift >= pkg_shift || smt > (1u32 << smt_shift) {
                return None;
            }
            Some((pkg / smt) as usize)
        }
        None => Some(pkg as usize),
    }
}

#[cfg(windows)]
fn windows_query_relation(relation: u32) -> Option<Vec<u8>> {
    #[link(name = "kernel32")]
    unsafe extern "system" {
        fn GetLogicalProcessorInformationEx(
            relationship: u32,
            buffer: *mut u8,
            len: *mut u32,
        ) -> i32;
    }
    let mut len = 0u32;
    unsafe {
        GetLogicalProcessorInformationEx(relation, std::ptr::null_mut(), &mut len);
    }
    if len == 0 {
        return None;
    }
    let mut buf = vec![0u8; len as usize];
    let ok = unsafe { GetLogicalProcessorInformationEx(relation, buf.as_mut_ptr(), &mut len) != 0 };
    if ok {
        buf.truncate(len as usize);
        Some(buf)
    } else {
        None
    }
}

#[cfg(windows)]
fn windows_walk_records(buf: &[u8], mut f: impl FnMut(u32, &[u8])) {
    #[repr(C)]
    struct SlpiHeader {
        relationship: u32,
        size: u32,
    }
    let mut off = 0usize;
    let hdr_size = std::mem::size_of::<SlpiHeader>();
    while off + hdr_size <= buf.len() {
        let hdr = unsafe { std::ptr::read_unaligned(buf.as_ptr().add(off) as *const SlpiHeader) };
        let rec_size = hdr.size as usize;
        if rec_size < hdr_size || off + rec_size > buf.len() {
            break;
        }
        f(hdr.relationship, &buf[off + hdr_size..off + rec_size]);
        off += rec_size;
    }
}

#[cfg(windows)]
fn windows_core_records() -> Option<Vec<(u8, usize)>> {
    let buf = windows_query_relation(0)?;
    let mut out = Vec::new();
    let ga_size = std::mem::size_of::<usize>() + 8;
    windows_walk_records(&buf, |rel, body| {
        if rel != 0 || body.len() < 24 {
            return;
        }
        let eff_class = body[1];
        let group_count = u16::from_ne_bytes([body[22], body[23]]) as usize;
        for g in 0..group_count {
            let off = 24 + g * ga_size;
            if off + std::mem::size_of::<usize>() + 2 <= body.len() {
                let mask =
                    unsafe { std::ptr::read_unaligned(body.as_ptr().add(off) as *const usize) };
                let group = u16::from_ne_bytes([
                    body[off + std::mem::size_of::<usize>()],
                    body[off + std::mem::size_of::<usize>() + 1],
                ]);
                if group == 0 && mask != 0 {
                    out.push((eff_class, mask.trailing_zeros() as usize));
                    break;
                }
            }
        }
    });
    (!out.is_empty()).then_some(out)
}

#[cfg(windows)]
fn windows_topology(t: &mut RawTopology) {
    #[repr(C)]
    struct CacheRelationship {
        level: u8,
        _associativity: u8,
        line_size: u16,
        cache_size: u32,
        cache_type: u32,
    }

    // RelationProcessorCore = 0: track EfficiencyClass tiers and logical CPUs across groups.
    let mut logical_total = 0usize;
    if let Some(buf) = windows_query_relation(0) {
        let mut class_counts: std::collections::BTreeMap<u64, usize> =
            std::collections::BTreeMap::new();
        let mut cores = 0usize;
        windows_walk_records(&buf, |rel, body| {
            if rel != 0 || body.len() < 24 {
                return;
            }
            cores += 1;
            let eff_class = body[1] as u64;
            *class_counts.entry(eff_class).or_default() += 1;
            let group_count = u16::from_ne_bytes([body[22], body[23]]) as usize;
            let ga_size = std::mem::size_of::<usize>() + 8;
            for g in 0..group_count {
                let off = 24 + g * ga_size;
                if off + std::mem::size_of::<usize>() <= body.len() {
                    let mask =
                        unsafe { std::ptr::read_unaligned(body.as_ptr().add(off) as *const usize) };
                    logical_total = logical_total.saturating_add(mask.count_ones() as usize);
                }
            }
        });
        if cores > 0 {
            t.physical_cores = Some(cores);
            let tiers: Vec<(u64, usize)> = class_counts.into_iter().collect();
            let (p_count, e_count) = classify_hybrid_tiers(&tiers, false);
            t.performance_cores = Some(p_count);
            t.efficiency_cores = Some(e_count);
        }
        if logical_total > 0 {
            t.logical_cores = Some(logical_total);
        }
    }

    // RelationNumaNode = 1: one record per NUMA node.
    if let Some(buf) = windows_query_relation(1) {
        let mut nodes = 0usize;
        windows_walk_records(&buf, |rel, _| {
            if rel == 1 {
                nodes += 1;
            }
        });
        if nodes > 0 {
            t.numa_nodes = Some(nodes);
        }
    }

    // RelationCache = 2: CacheUnified = 0, CacheData = 2; also inspect LLC group mask width.
    if let Some(buf) = windows_query_relation(2) {
        let cache_size_min = std::mem::size_of::<CacheRelationship>();
        let mut max_level = 0u8;
        let mut llc = 0usize;
        let mut llc_logical_width = 0usize;
        let mut l2 = 0usize;
        let mut line = 0usize;
        windows_walk_records(&buf, |rel, body| {
            if rel != 2 || body.len() < cache_size_min {
                return;
            }
            let c = unsafe { std::ptr::read_unaligned(body.as_ptr() as *const CacheRelationship) };
            if c.cache_type != 0 && c.cache_type != 2 {
                return;
            }
            if c.line_size > 0 {
                line = c.line_size as usize;
            }
            let sz = c.cache_size as usize;
            if c.level == 2 && sz > l2 {
                l2 = sz;
            }
            if c.level > max_level || (c.level == max_level && sz > llc) {
                max_level = c.level;
                llc = sz;
                // CACHE_RELATIONSHIP: GroupCount at offset 30, GroupMask at offset 32.
                if body.len() >= 32 + std::mem::size_of::<usize>() {
                    let group_count = u16::from_ne_bytes([body[30], body[31]]).max(1) as usize;
                    let ga_size = std::mem::size_of::<usize>() + 8;
                    let mut width = 0usize;
                    for g in 0..group_count {
                        let off = 32 + g * ga_size;
                        if off + std::mem::size_of::<usize>() <= body.len() {
                            let mask = unsafe {
                                std::ptr::read_unaligned(body.as_ptr().add(off) as *const usize)
                            };
                            width = width.saturating_add(mask.count_ones() as usize);
                        }
                    }
                    if width > 0 {
                        llc_logical_width = width;
                    }
                }
            }
        });
        if line > 0 {
            t.cache_line = Some(line);
        }
        if l2 > 0 {
            t.l2_bytes = l2;
        }
        if llc > 0 {
            t.llc_bytes = llc;
        }
        if llc_logical_width > 0
            && let Some(phys) = t.physical_cores
        {
            let log = logical_total.max(phys);
            let phys_width = ((llc_logical_width * phys) / log).max(1);
            t.cores_per_llc_domain = Some(phys_width);
        }
    }
}

#[cfg(target_os = "linux")]
fn linux_core_groups() -> std::collections::BTreeMap<String, (Vec<usize>, Option<u64>)> {
    let mut groups: std::collections::BTreeMap<String, (Vec<usize>, Option<u64>)> =
        std::collections::BTreeMap::new();
    let Ok(entries) = std::fs::read_dir("/sys/devices/system/cpu") else {
        return groups;
    };
    for entry in entries.flatten() {
        let name = entry.file_name();
        let Some(name) = name.to_str() else { continue };
        let Some(num) = name.strip_prefix("cpu") else {
            continue;
        };
        if num.is_empty() || !num.bytes().all(|b| b.is_ascii_digit()) {
            continue;
        }
        let Ok(cpu_id) = num.parse::<usize>() else {
            continue;
        };
        let dir = entry.path();
        let Ok(list) = std::fs::read_to_string(dir.join("topology/thread_siblings_list")) else {
            continue;
        };
        let list = list.trim().to_string();
        if list.is_empty() {
            continue;
        }
        let cap = std::fs::read_to_string(dir.join("cpu_capacity"))
            .ok()
            .and_then(|s| s.trim().parse::<u64>().ok())
            .or_else(|| {
                std::fs::read_to_string(dir.join("cpufreq/cpuinfo_max_freq"))
                    .ok()
                    .and_then(|s| s.trim().parse::<u64>().ok())
            });
        groups
            .entry(list)
            .and_modify(|(cpus, cur)| {
                if !cpus.contains(&cpu_id) {
                    cpus.push(cpu_id);
                }
                if let Some(c) = cap {
                    *cur = Some(cur.map_or(c, |prev| prev.max(c)));
                }
            })
            .or_insert_with(|| (vec![cpu_id], cap));
    }
    for (cpus, _) in groups.values_mut() {
        cpus.sort_unstable();
    }
    groups
}

#[cfg(target_os = "linux")]
fn linux_topology(t: &mut RawTopology) {
    let mut best_level = 0usize;
    let mut llc_shared_cpus: Option<Vec<usize>> = None;
    for dir in 0..16 {
        let base = format!("/sys/devices/system/cpu/cpu0/cache/index{dir}/");
        let Ok(level) = std::fs::read_to_string(format!("{base}level")) else {
            break;
        };
        let Ok(level) = level.trim().parse::<usize>() else {
            break;
        };
        let Ok(size) = std::fs::read_to_string(format!("{base}size")) else {
            continue;
        };
        let Some(size) = parse_cache_size(size.trim()) else {
            continue;
        };
        let Ok(line) = std::fs::read_to_string(format!("{base}coherency_line_size")) else {
            continue;
        };
        let Ok(line) = line.trim().parse::<usize>() else {
            continue;
        };
        let Ok(kind) = std::fs::read_to_string(format!("{base}type")) else {
            continue;
        };
        let kind = kind.trim();
        if kind != "Unified" && kind != "Data" {
            continue;
        }
        t.cache_line = Some(line);
        if level == 2 && size > t.l2_bytes {
            t.l2_bytes = size;
        }
        if level >= best_level {
            best_level = level;
            t.llc_bytes = size;
            if let Ok(shared) = std::fs::read_to_string(format!("{base}shared_cpu_list"))
                && let Some(cpus) = cpuset_cpus_inner(shared.trim())
            {
                llc_shared_cpus = Some(cpus);
            }
        }
    }

    let groups = linux_core_groups();
    if !groups.is_empty() {
        let phys = groups.len();
        t.physical_cores = Some(phys);
        let tiers: Vec<(u64, usize)> = groups
            .values()
            .filter_map(|(_, c)| c.map(|v| (v, 1)))
            .collect();
        if tiers.len() == phys {
            let (p_count, e_count) = classify_hybrid_tiers(&tiers, true);
            t.performance_cores = Some(p_count);
            t.efficiency_cores = Some(e_count);
        } else {
            t.performance_cores = Some(phys);
            t.efficiency_cores = Some(0);
        }
        if let Some(ref shared) = llc_shared_cpus {
            let phys_in_llc = groups
                .values()
                .filter(|(cpus, _)| cpus.iter().any(|c| shared.contains(c)))
                .count();
            if phys_in_llc > 0 {
                t.cores_per_llc_domain = Some(phys_in_llc);
            }
        }
    } else if let Some(shared) = llc_shared_cpus {
        let logical = std::thread::available_parallelism()
            .map(|p| p.get())
            .unwrap_or(shared.len())
            .max(1);
        let phys = t.physical_cores.unwrap_or(logical).max(1);
        let phys_width = ((shared.len() * phys) / logical.max(phys)).max(1);
        t.cores_per_llc_domain = Some(phys_width);
    }

    let mut nodes: Vec<String> = Vec::new();
    if let Ok(entries) = std::fs::read_dir("/sys/devices/system/node") {
        for entry in entries.flatten() {
            let name = entry.file_name();
            let Some(name) = name.to_str() else { continue };
            let Some(num) = name.strip_prefix("node") else {
                continue;
            };
            if num.is_empty() || !num.bytes().all(|b| b.is_ascii_digit()) {
                continue;
            }
            let Ok(list) = std::fs::read_to_string(entry.path().join("cpulist")) else {
                continue;
            };
            let list = list.trim().to_string();
            if !list.is_empty() && !nodes.contains(&list) {
                nodes.push(list);
            }
        }
    }
    if !nodes.is_empty() {
        t.numa_nodes = Some(nodes.len());
    }
    if t.clock_hz == 0.0
        && let Ok(s) =
            std::fs::read_to_string("/sys/devices/system/cpu/cpu0/cpufreq/cpuinfo_max_freq")
        && let Ok(khz) = s.trim().parse::<f64>()
    {
        t.clock_hz = khz * 1e3;
    }
}

#[cfg(target_os = "macos")]
fn macos_topology(t: &mut RawTopology) {
    if let Some(line) = sysctl_u64(c"hw.cachelinesize")
        && line > 0
    {
        t.cache_line = Some(line as usize);
    }
    if let Some(l2) = sysctl_u64(c"hw.l2cachesize")
        .filter(|&v| v > 0)
        .or_else(|| sysctl_u64(c"hw.perflevel0.l2cachesize").filter(|&v| v > 0))
    {
        t.l2_bytes = l2 as usize;
    }
    // Apple Silicon omits hw.l3cachesize; cluster-shared perflevel0 L2 acts as LLC domain.
    if let Some(llc) = sysctl_u64(c"hw.l3cachesize")
        .filter(|&v| v > 0)
        .or_else(|| sysctl_u64(c"hw.perflevel0.l2cachesize").filter(|&v| v > 0))
    {
        t.llc_bytes = llc as usize;
    }
    if let Some(freq) = sysctl_u64(c"hw.cpufrequency_max")
        && freq > 0
    {
        t.clock_hz = freq as f64;
    } else if cfg!(target_arch = "aarch64") {
        t.clock_hz = apple_silicon_nominal_hz();
    }
    let p_cores = non_efficiency_core_count();
    let e_cores = efficiency_core_count();
    let total_phys = p_cores.saturating_add(e_cores).max(p_cores);
    t.performance_cores = Some(p_cores);
    t.efficiency_cores = Some(e_cores);
    t.physical_cores = Some(total_phys);
    if let Some(logical) = sysctl_count(c"hw.logicalcpu").filter(|&n| n > 0) {
        t.logical_cores = Some(logical);
    }
    if let Some(per_l2) = sysctl_count(c"hw.perflevel0.cpusperl2").filter(|&n| n > 0) {
        t.cores_per_llc_domain = Some(per_l2.min(p_cores));
    }
}

#[cfg(target_os = "macos")]
fn apple_silicon_nominal_hz() -> f64 {
    let brand = sysctl_name(c"machdep.cpu.brand_string").unwrap_or_default();
    if brand.contains("M4") {
        4.4e9
    } else if brand.contains("M3") {
        4.05e9
    } else if brand.contains("M2") {
        3.49e9
    } else if brand.contains("M1") {
        3.228e9
    } else {
        3.5e9
    }
}

#[cfg(target_os = "macos")]
fn efficiency_core_count() -> usize {
    sysctl_count(c"hw.nperflevels")
        .map(|levels| {
            (0..levels)
                .filter_map(|level| {
                    let name = std::ffi::CString::new(format!("hw.perflevel{level}.name")).ok()?;
                    let count =
                        std::ffi::CString::new(format!("hw.perflevel{level}.physicalcpu")).ok()?;
                    let n = sysctl_name(&name)?;
                    n.eq_ignore_ascii_case("Efficiency")
                        .then(|| sysctl_count(&count))
                        .flatten()
                })
                .sum()
        })
        .unwrap_or(0)
}

#[cfg(target_os = "macos")]
fn non_efficiency_core_count() -> usize {
    let detected = sysctl_count(c"hw.nperflevels").and_then(|levels| {
        count_non_efficiency_cores((0..levels).map(|level| {
            let name = std::ffi::CString::new(format!("hw.perflevel{level}.name")).ok()?;
            let count = std::ffi::CString::new(format!("hw.perflevel{level}.physicalcpu")).ok()?;
            Some((sysctl_name(&name)?, sysctl_count(&count)?))
        }))
    });
    detected
        .or_else(|| sysctl_count(c"hw.perflevel0.physicalcpu").filter(|&count| count > 0))
        .unwrap_or_else(|| {
            std::thread::available_parallelism()
                .map(|p| p.get())
                .unwrap_or(4)
        })
}

#[cfg(any(target_os = "macos", test))]
fn count_non_efficiency_cores(
    levels: impl IntoIterator<Item = Option<(String, usize)>>,
) -> Option<usize> {
    let count = levels.into_iter().try_fold(0usize, |total, level| {
        let (name, count) = level?;
        if name.eq_ignore_ascii_case("Efficiency") {
            Some(total)
        } else if ["Super", "Performance", "Standard"]
            .iter()
            .any(|known| name.eq_ignore_ascii_case(known))
        {
            total.checked_add(count)
        } else {
            None
        }
    })?;
    (count > 0).then_some(count)
}

#[cfg(target_os = "macos")]
fn sysctl_count(name: &std::ffi::CStr) -> Option<usize> {
    let mut value: libc::c_int = 0;
    let mut size = std::mem::size_of_val(&value);
    let status = unsafe {
        libc::sysctlbyname(
            name.as_ptr(),
            &mut value as *mut _ as *mut libc::c_void,
            &mut size,
            std::ptr::null_mut(),
            0,
        )
    };
    if status != 0 || size != std::mem::size_of_val(&value) {
        return None;
    }
    usize::try_from(value).ok()
}

#[cfg(target_os = "macos")]
fn sysctl_u64(name: &std::ffi::CStr) -> Option<u64> {
    let mut value: u64 = 0;
    let mut size = std::mem::size_of_val(&value);
    let status = unsafe {
        libc::sysctlbyname(
            name.as_ptr(),
            &mut value as *mut _ as *mut libc::c_void,
            &mut size,
            std::ptr::null_mut(),
            0,
        )
    };
    (status == 0 && size == std::mem::size_of_val(&value)).then_some(value)
}

#[cfg(target_os = "macos")]
fn sysctl_name(name: &std::ffi::CStr) -> Option<String> {
    let mut value = [0u8; 64];
    let mut size = value.len();
    let status = unsafe {
        libc::sysctlbyname(
            name.as_ptr(),
            value.as_mut_ptr().cast(),
            &mut size,
            std::ptr::null_mut(),
            0,
        )
    };
    if status != 0 || size > value.len() {
        return None;
    }
    std::ffi::CStr::from_bytes_with_nul(&value[..size])
        .ok()?
        .to_str()
        .ok()
        .filter(|name| !name.is_empty())
        .map(str::to_owned)
}

#[cfg(any(test, target_os = "linux", windows))]
fn hybrid_perf_threshold(tiers: &[(u64, usize)], require_spread: bool) -> Option<u64> {
    let (mut min_v, mut max_v) = (u64::MAX, 0u64);
    for &(val, cnt) in tiers {
        if cnt > 0 {
            min_v = min_v.min(val);
            max_v = max_v.max(val);
        }
    }
    if min_v >= max_v {
        return None;
    }
    if require_spread && (max_v - min_v).saturating_mul(10) < max_v {
        return None;
    }
    Some(min_v + (max_v - min_v).div_ceil(2))
}

#[cfg(any(test, target_os = "linux", windows))]
fn classify_hybrid_tiers(tiers: &[(u64, usize)], require_spread: bool) -> (usize, usize) {
    let total: usize = tiers.iter().map(|&(_, c)| c).sum();
    let Some(thresh) = hybrid_perf_threshold(tiers, require_spread) else {
        return (total.max(1), 0);
    };
    let perf = tiers
        .iter()
        .filter(|&&(v, _)| v >= thresh)
        .map(|&(_, c)| c)
        .sum::<usize>()
        .max(1);
    (perf, total.saturating_sub(perf))
}

#[cfg(any(test, target_os = "linux"))]
fn cpuset_cpus_inner(s: &str) -> Option<Vec<usize>> {
    if s.is_empty() {
        return None;
    }
    let mut out = Vec::new();
    for part in s.split(',') {
        let part = part.trim();
        if part.is_empty() {
            continue;
        }
        if let Some((a, b)) = part.split_once('-') {
            let a: usize = a.trim().parse().ok()?;
            let b: usize = b.trim().parse().ok()?;
            if b < a {
                return None;
            }
            out.extend(a..=b);
        } else {
            out.push(part.parse::<usize>().ok()?);
        }
    }
    (!out.is_empty()).then_some(out)
}

#[cfg(any(test, target_os = "linux"))]
fn parse_cache_size(s: &str) -> Option<usize> {
    let s = s.trim();
    let (num, mult) = match s.chars().last() {
        Some('K' | 'k') => (&s[..s.len() - 1], 1024usize),
        Some('M' | 'm') => (&s[..s.len() - 1], 1024 * 1024),
        Some('G' | 'g') => (&s[..s.len() - 1], 1024 * 1024 * 1024),
        _ => (s, 1usize),
    };
    num.trim().parse::<usize>().ok().map(|n| n * mult)
}

#[cfg(target_arch = "aarch64")]
fn arch_cache_line() -> usize {
    #[cfg(target_os = "macos")]
    if let Some(line) = sysctl_u64(c"hw.cachelinesize")
        && line > 0
    {
        return line as usize;
    }
    #[cfg(all(target_os = "linux", target_env = "gnu"))]
    {
        let line = unsafe { libc::sysconf(libc::_SC_LEVEL1_DCACHE_LINESIZE) };
        if line > 0 {
            return line as usize;
        }
    }
    // Fallback to DminLine bits [19:16] of CTR_EL0 (not IminLine [3:0]).
    #[cfg(not(any(target_os = "macos", target_os = "linux")))]
    {
        let ctr: usize;
        unsafe {
            std::arch::asm!("mrs {}, CTR_EL0", out(reg) ctr, options(nostack));
        }
        let dmin = (ctr >> 16) & 0xf;
        return (4usize << dmin).clamp(16, 256);
    }
    #[cfg(any(target_os = "macos", target_os = "linux"))]
    64
}

#[cfg(not(target_arch = "aarch64"))]
fn arch_cache_line() -> usize {
    64
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_cpuset_cache_sizes_and_cgroup_paths() {
        assert_eq!(cpuset_cpus_inner("0-2,5"), Some(vec![0, 1, 2, 5]));
        assert_eq!(cpuset_cpus_inner("3-1"), None);
        assert_eq!(parse_cache_size("512K"), Some(512 * 1024));
        assert_eq!(parse_cache_size("16M"), Some(16 * 1024 * 1024));
        assert_eq!(
            count_non_efficiency_cores([
                Some(("Performance".into(), 6)),
                Some(("Efficiency".into(), 4)),
            ]),
            Some(6)
        );
        assert_eq!(
            parse_cgroup_cpu_stat("usage_usec 500000\nthrottled_usec 125000\n"),
            Some((125000, 500000))
        );
        let cg = parse_proc_self_cgroup(
            "0::/user.slice/app.service\n4:cpu,cpuacct:/kubepods/pod1\n6:memory:/kubepods/pod1\n",
        );
        assert_eq!(cg.v2.as_deref(), Some("/user.slice/app.service"));
        assert_eq!(cg.v1_cpu.as_deref(), Some("/kubepods/pod1"));
        assert_eq!(cg.v1_mem.as_deref(), Some("/kubepods/pod1"));
        let dirs = cgroup_ancestor_dirs("/sys/fs/cgroup", cg.v2.as_deref());
        assert_eq!(dirs.len(), 3);
        assert_eq!(parse_cgroup_mem_limit("max"), None);
        assert_eq!(parse_cgroup_mem_limit("1048576"), Some(1_048_576));
    }

    #[test]
    fn classifies_two_and_three_tier_hybrid_clusters() {
        assert_eq!(classify_hybrid_tiers(&[(1, 6), (0, 8)], false), (6, 8));
        assert_eq!(
            classify_hybrid_tiers(&[(2, 2), (1, 4), (0, 2)], false),
            (6, 2)
        );
        assert_eq!(
            classify_hybrid_tiers(&[(1024, 1), (780, 3), (350, 4)], true),
            (4, 4)
        );
        assert_eq!(classify_hybrid_tiers(&[(3500, 8)], true), (8, 0));
    }

    #[cfg(target_arch = "x86_64")]
    #[test]
    fn parses_x86_leaf_b() {
        let leaf = [(1, 2, 0x0100), (4, 16, 0x0201)];
        assert_eq!(cores_from_leaf_b(&leaf), Some(8));
    }
}
