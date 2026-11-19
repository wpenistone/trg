/// Point-in-time system headroom, power source, and kernel pressure readings.
#[derive(Clone, Copy, Debug, Default, PartialEq)]
pub struct SystemSnap {
    /// Total physical RAM in bytes.
    pub mem_total_bytes: Option<u64>,
    /// Available physical RAM in bytes without swapping.
    pub mem_avail_bytes: Option<u64>,
    /// Total virtual commit limit in bytes (RAM + pagefile on Windows).
    pub commit_total_bytes: Option<u64>,
    /// Available virtual commit bytes before allocations fail.
    pub commit_avail_bytes: Option<u64>,
    /// Container cgroup memory limit in bytes (Linux cgroup v2/v1, includes `memory.high`).
    pub cgroup_mem_limit_bytes: Option<u64>,
    /// Container cgroup current memory usage in bytes (Linux cgroup v2/v1).
    pub cgroup_mem_current_bytes: Option<u64>,
    /// Compressed RAM bytes held by the OS memory compressor (macOS).
    pub mem_compressed_bytes: Option<u64>,
    /// Cumulative OS memory compressor operations (compressions + decompressions, macOS).
    pub mem_compressor_ops: Option<u64>,
    /// Fraction of physical RAM held in dirty/writeback page-cache buffers (Linux).
    pub dirty_writeback_ratio: Option<f64>,
    /// `Some(true)` on AC, `Some(false)` on battery, `None` when unknown.
    pub ac_power: Option<bool>,
    /// Remaining battery charge percentage (`0..=100`), when on a battery-backed host.
    pub battery_percent: Option<u8>,
    /// `Some(true)` when OS power-saver / low-power mode is active.
    pub battery_saver: Option<bool>,
    /// Live battery discharge power draw in watts when discharging.
    pub battery_power_watts: Option<f64>,
    /// Package or CPU temperature in degrees Celsius when readable.
    pub cpu_temp_c: Option<f64>,
    /// Normalized thermal headroom in `[0.0, 1.0]` (`1.0` = cool/nominal, `0.0` = throttling).
    pub thermal_headroom_ratio: Option<f64>,
    /// Live OS-reported DVFS clock ratio `current_hz / max_hz` when available.
    pub live_freq_ratio: Option<f64>,
    /// Linux CPU PSI `some avg10` percentage.
    pub cpu_psi_some_avg10: Option<f64>,
    /// Linux memory PSI `some avg10` percentage.
    pub mem_psi_some_avg10: Option<f64>,
    /// Linux I/O PSI `some avg10` percentage.
    pub io_psi_some_avg10: Option<f64>,
}

#[derive(Default)]
struct SysMemInfo {
    total: Option<u64>,
    avail: Option<u64>,
    commit_total: Option<u64>,
    commit_avail: Option<u64>,
    compressed: Option<u64>,
    compressor_ops: Option<u64>,
    dirty_writeback_ratio: Option<f64>,
}

#[derive(Default)]
struct PowerInfo {
    ac_power: Option<bool>,
    battery_percent: Option<u8>,
    battery_saver: Option<bool>,
    battery_power_watts: Option<f64>,
}

impl SystemSnap {
    /// Capture current host memory, power, thermal, and PSI state.
    pub fn capture() -> Self {
        let mem = sys_mem_bytes();
        let power = power_status();
        let (cpu_temp_c, thermal_headroom_ratio, live_freq_ratio) = thermal_and_freq();
        Self {
            mem_total_bytes: mem.total,
            mem_avail_bytes: mem.avail,
            commit_total_bytes: mem.commit_total,
            commit_avail_bytes: mem.commit_avail,
            cgroup_mem_limit_bytes: crate::topology::cgroup_memory_limit().map(|n| n as u64),
            cgroup_mem_current_bytes: crate::topology::cgroup_memory_current(),
            mem_compressed_bytes: mem.compressed,
            mem_compressor_ops: mem.compressor_ops,
            dirty_writeback_ratio: mem.dirty_writeback_ratio,
            ac_power: power.ac_power,
            battery_percent: power.battery_percent,
            battery_saver: power.battery_saver,
            battery_power_watts: power.battery_power_watts,
            cpu_temp_c,
            thermal_headroom_ratio,
            live_freq_ratio,
            cpu_psi_some_avg10: psi_some_avg10("/proc/pressure/cpu"),
            mem_psi_some_avg10: psi_some_avg10("/proc/pressure/memory"),
            io_psi_some_avg10: psi_some_avg10("/proc/pressure/io"),
        }
    }
}

pub(crate) fn os_live_freq_ratio() -> Option<f64> {
    thermal_and_freq().2
}

#[cfg(windows)]
fn sys_mem_bytes() -> SysMemInfo {
    #[link(name = "kernel32")]
    unsafe extern "system" {
        fn GlobalMemoryStatusEx(info: *mut MemStat) -> i32;
    }
    #[repr(C)]
    struct MemStat {
        len: u32,
        load: u32,
        total_phys: u64,
        avail_phys: u64,
        total_page_file: u64,
        avail_page_file: u64,
        _rest: [u64; 3],
    }
    unsafe {
        let mut m: MemStat = std::mem::zeroed();
        m.len = std::mem::size_of::<MemStat>() as u32;
        if GlobalMemoryStatusEx(&mut m) != 0 {
            SysMemInfo {
                total: Some(m.total_phys),
                avail: Some(m.avail_phys),
                commit_total: Some(m.total_page_file),
                commit_avail: Some(m.avail_page_file),
                ..SysMemInfo::default()
            }
        } else {
            SysMemInfo::default()
        }
    }
}

#[cfg(target_os = "linux")]
fn sys_mem_bytes() -> SysMemInfo {
    let Ok(s) = std::fs::read_to_string("/proc/meminfo") else {
        return SysMemInfo::default();
    };
    parse_proc_meminfo(&s)
}

#[cfg(any(test, target_os = "linux"))]
fn parse_proc_meminfo(s: &str) -> SysMemInfo {
    let mut info = SysMemInfo::default();
    let mut dirty_kb: Option<u64> = None;
    let mut writeback_kb: Option<u64> = None;
    let parse_kb = |v: &str| {
        v.split_whitespace()
            .next()
            .and_then(|n| n.parse::<u64>().ok())
    };
    for line in s.lines() {
        if let Some(v) = line.strip_prefix("MemTotal:") {
            info.total = parse_kb(v).map(|kb| kb.saturating_mul(1024));
        } else if let Some(v) = line.strip_prefix("MemAvailable:") {
            info.avail = parse_kb(v).map(|kb| kb.saturating_mul(1024));
        } else if let Some(v) = line.strip_prefix("Dirty:") {
            dirty_kb = parse_kb(v);
        } else if let Some(v) = line.strip_prefix("Writeback:") {
            writeback_kb = parse_kb(v);
        }
    }
    if let Some(total) = info.total
        && total > 0
        && (dirty_kb.is_some() || writeback_kb.is_some())
    {
        let dw_bytes = dirty_kb
            .unwrap_or(0)
            .saturating_add(writeback_kb.unwrap_or(0))
            .saturating_mul(1024);
        info.dirty_writeback_ratio = Some((dw_bytes as f64 / total as f64).clamp(0.0, 1.0));
    }
    info
}

#[cfg(target_os = "macos")]
fn sys_mem_bytes() -> SysMemInfo {
    let mut value: u64 = 0;
    let mut size = std::mem::size_of_val(&value);
    let rc = unsafe {
        libc::sysctlbyname(
            c"hw.memsize".as_ptr(),
            &mut value as *mut _ as *mut libc::c_void,
            &mut size,
            std::ptr::null_mut(),
            0,
        )
    };
    let total = (rc == 0 && size == std::mem::size_of_val(&value)).then_some(value);
    let page_size = unsafe { libc::sysconf(libc::_SC_PAGESIZE) };
    let mut info = SysMemInfo {
        total,
        ..SysMemInfo::default()
    };
    if page_size > 0 {
        let mut vm: libc::vm_statistics64 = unsafe { std::mem::zeroed() };
        let mut count = libc::HOST_VM_INFO64_COUNT;
        let host = unsafe { libc::mach_host_self() };
        let vm_rc = unsafe {
            libc::host_statistics64(
                host,
                libc::HOST_VM_INFO64,
                (&mut vm as *mut libc::vm_statistics64).cast::<libc::integer_t>(),
                &mut count,
            )
        };
        unsafe {
            libc::mach_port_deallocate(libc::mach_task_self(), host);
        }
        if vm_rc == libc::KERN_SUCCESS {
            let pages = (vm.free_count as u64).saturating_add(vm.inactive_count as u64);
            let bytes = pages.saturating_mul(page_size as u64);
            info.avail = Some(total.map_or(bytes, |t| bytes.min(t)));
            info.compressed =
                Some((vm.compressor_page_count as u64).saturating_mul(page_size as u64));
            info.compressor_ops = Some(vm.compressions.saturating_add(vm.decompressions));
        }
    }
    info
}

#[cfg(all(unix, not(any(target_os = "linux", target_os = "macos"))))]
fn sys_mem_bytes() -> SysMemInfo {
    SysMemInfo::default()
}

#[cfg(windows)]
fn power_status() -> PowerInfo {
    #[link(name = "kernel32")]
    unsafe extern "system" {
        fn GetSystemPowerStatus(s: *mut PowerStat) -> i32;
    }
    #[link(name = "powrprof")]
    unsafe extern "system" {
        fn CallNtPowerInformation(
            level: i32,
            input: *const core::ffi::c_void,
            input_len: u32,
            output: *mut core::ffi::c_void,
            output_len: u32,
        ) -> i32;
    }
    #[repr(C)]
    struct PowerStat {
        ac: u8,
        _battery_flag: u8,
        battery_percent: u8,
        status_flag: u8,
        _life: [u32; 2],
    }
    #[repr(C)]
    struct SystemBatteryState {
        ac_on_line: u8,
        battery_present: u8,
        charging: u8,
        discharging: u8,
        spare1: [u8; 3],
        tag: u8,
        max_capacity: u32,
        remaining_capacity: u32,
        rate: i32,
        estimated_time: u32,
        default_alert1: u32,
        default_alert2: u32,
    }
    let mut out = PowerInfo::default();
    unsafe {
        let mut p: PowerStat = std::mem::zeroed();
        if GetSystemPowerStatus(&mut p) != 0 {
            out.ac_power = match p.ac {
                0 => Some(false),
                1 => Some(true),
                _ => None,
            };
            out.battery_percent = (p.battery_percent <= 100).then_some(p.battery_percent);
            out.battery_saver = Some(p.status_flag & 1 != 0);
        }
        let mut bat: SystemBatteryState = std::mem::zeroed();
        const SYSTEM_BATTERY_STATE: i32 = 5;
        let status = CallNtPowerInformation(
            SYSTEM_BATTERY_STATE,
            std::ptr::null(),
            0,
            (&mut bat as *mut SystemBatteryState).cast(),
            std::mem::size_of::<SystemBatteryState>() as u32,
        );
        if status == 0 && bat.battery_present != 0 && bat.discharging != 0 && bat.rate < 0 {
            let mw = bat.rate.unsigned_abs() as f64;
            if mw.is_finite() && mw > 0.0 && mw < 500_000.0 {
                out.battery_power_watts = Some(mw / 1_000.0);
            }
        }
    }
    out
}

#[cfg(target_os = "linux")]
fn power_status() -> PowerInfo {
    let mut out = PowerInfo::default();
    if let Ok(profile) = std::fs::read_to_string("/sys/firmware/acpi/platform_profile") {
        let p = profile.trim();
        if p == "low-power" || p == "quiet" {
            out.battery_saver = Some(true);
        } else if !p.is_empty() {
            out.battery_saver = Some(false);
        }
    }
    let Ok(entries) = std::fs::read_dir("/sys/class/power_supply") else {
        return out;
    };
    for entry in entries.flatten() {
        let dir = entry.path();
        let Ok(kind) = std::fs::read_to_string(dir.join("type")) else {
            continue;
        };
        match kind.trim() {
            "Mains" => {
                if let Ok(online) = std::fs::read_to_string(dir.join("online")) {
                    match online.trim() {
                        "1" => out.ac_power = Some(true),
                        "0" => out.ac_power = Some(false),
                        _ => {}
                    }
                }
            }
            "Battery" => {
                if let Ok(cap) = std::fs::read_to_string(dir.join("capacity"))
                    && let Ok(v) = cap.trim().parse::<u8>()
                    && v <= 100
                {
                    out.battery_percent = Some(v);
                }
                let discharging = std::fs::read_to_string(dir.join("status"))
                    .map(|s| s.trim().eq_ignore_ascii_case("Discharging"))
                    .unwrap_or(false);
                if discharging {
                    let watts = std::fs::read_to_string(dir.join("power_now"))
                        .ok()
                        .and_then(|s| s.trim().parse::<f64>().ok())
                        .map(|uw| uw.abs() * 1e-6)
                        .or_else(|| {
                            let cur = std::fs::read_to_string(dir.join("current_now"))
                                .ok()?
                                .trim()
                                .parse::<f64>()
                                .ok()?;
                            let volt = std::fs::read_to_string(dir.join("voltage_now"))
                                .ok()?
                                .trim()
                                .parse::<f64>()
                                .ok()?;
                            Some((cur.abs() * volt.abs()) * 1e-12)
                        });
                    if let Some(w) = watts.filter(|w| w.is_finite() && *w > 0.0 && *w < 500.0) {
                        out.battery_power_watts = Some(w);
                    }
                }
            }
            _ => {}
        }
    }
    out
}

#[cfg(target_os = "macos")]
fn power_status() -> PowerInfo {
    #[link(name = "IOKit", kind = "framework")]
    unsafe extern "C" {
        fn IOPSCopyPowerSourcesInfo() -> *const core::ffi::c_void;
        fn IOPSCopyPowerSourcesList(blob: *const core::ffi::c_void) -> *const core::ffi::c_void;
        fn IOPSGetPowerSourceDescription(
            blob: *const core::ffi::c_void,
            ps: *const core::ffi::c_void,
        ) -> *const core::ffi::c_void;
        fn IOPSGetProvidingPowerSourceType(
            snapshot: *const core::ffi::c_void,
        ) -> *const core::ffi::c_void;
    }
    #[link(name = "CoreFoundation", kind = "framework")]
    unsafe extern "C" {
        fn CFRelease(cf: *const core::ffi::c_void);
        fn CFArrayGetCount(arr: *const core::ffi::c_void) -> isize;
        fn CFArrayGetValueAtIndex(
            arr: *const core::ffi::c_void,
            idx: isize,
        ) -> *const core::ffi::c_void;
        fn CFDictionaryGetValue(
            dict: *const core::ffi::c_void,
            key: *const core::ffi::c_void,
        ) -> *const core::ffi::c_void;
        fn CFStringCreateWithCString(
            alloc: *const core::ffi::c_void,
            c_str: *const core::ffi::c_char,
            encoding: u32,
        ) -> *const core::ffi::c_void;
        fn CFStringCompare(
            s1: *const core::ffi::c_void,
            s2: *const core::ffi::c_void,
            opts: usize,
        ) -> isize;
        fn CFNumberGetValue(
            num: *const core::ffi::c_void,
            ty: isize,
            out: *mut core::ffi::c_void,
        ) -> u8;
    }
    const UTF8_ENC: u32 = 0x0800_0100;
    const CF_NUM_SINT64: isize = 4;

    unsafe fn dict_i64(dict: *const core::ffi::c_void, key_c: &std::ffi::CStr) -> Option<i64> {
        let key = unsafe { CFStringCreateWithCString(std::ptr::null(), key_c.as_ptr(), UTF8_ENC) };
        if key.is_null() {
            return None;
        }
        let val = unsafe { CFDictionaryGetValue(dict, key) };
        unsafe { CFRelease(key) };
        if val.is_null() {
            return None;
        }
        let mut out: i64 = 0;
        let ok = unsafe { CFNumberGetValue(val, CF_NUM_SINT64, (&mut out as *mut i64).cast()) };
        (ok != 0).then_some(out)
    }

    let mut out = PowerInfo {
        battery_saver: macos_nsprocessinfo().1,
        ..PowerInfo::default()
    };
    unsafe {
        let blob = IOPSCopyPowerSourcesInfo();
        if blob.is_null() {
            return out;
        }
        let ptype = IOPSGetProvidingPowerSourceType(blob);
        if !ptype.is_null() {
            let ac_key =
                CFStringCreateWithCString(std::ptr::null(), c"AC Power".as_ptr(), UTF8_ENC);
            let bat_key =
                CFStringCreateWithCString(std::ptr::null(), c"Battery Power".as_ptr(), UTF8_ENC);
            if !ac_key.is_null() && CFStringCompare(ptype, ac_key, 0) == 0 {
                out.ac_power = Some(true);
            } else if !bat_key.is_null() && CFStringCompare(ptype, bat_key, 0) == 0 {
                out.ac_power = Some(false);
            }
            if !ac_key.is_null() {
                CFRelease(ac_key);
            }
            if !bat_key.is_null() {
                CFRelease(bat_key);
            }
        }
        let list = IOPSCopyPowerSourcesList(blob);
        if !list.is_null() {
            let count = CFArrayGetCount(list);
            for idx in 0..count {
                let item = CFArrayGetValueAtIndex(list, idx);
                let desc = IOPSGetPowerSourceDescription(blob, item);
                if desc.is_null() {
                    continue;
                }
                if let (Some(cur), Some(max)) = (
                    dict_i64(desc, c"Current Capacity"),
                    dict_i64(desc, c"Max Capacity"),
                ) && max > 0
                    && cur >= 0
                {
                    let pct = ((cur.saturating_mul(100)) / max).clamp(0, 100) as u8;
                    out.battery_percent = Some(pct);
                }
                if let (Some(amps_ma), Some(volts_mv)) = (
                    dict_i64(desc, c"InstantAmperage").or_else(|| dict_i64(desc, c"Amperage")),
                    dict_i64(desc, c"Voltage"),
                ) && amps_ma < 0
                    && volts_mv > 0
                {
                    let w = (amps_ma.unsigned_abs() as f64 * volts_mv as f64) * 1e-6;
                    if w.is_finite() && w > 0.0 && w < 500.0 {
                        out.battery_power_watts = Some(w);
                    }
                }
            }
            CFRelease(list);
        }
        CFRelease(blob);
    }
    out
}

#[cfg(all(unix, not(any(target_os = "linux", target_os = "macos"))))]
fn power_status() -> PowerInfo {
    PowerInfo::default()
}

#[cfg(target_os = "macos")]
fn macos_nsprocessinfo() -> (Option<f64>, Option<bool>) {
    #[link(name = "Foundation", kind = "framework")]
    #[link(name = "objc")]
    unsafe extern "C" {
        fn objc_getClass(name: *const core::ffi::c_char) -> *mut core::ffi::c_void;
        fn sel_registerName(name: *const core::ffi::c_char) -> *mut core::ffi::c_void;
        fn objc_msgSend();
    }
    unsafe {
        let cls = objc_getClass(c"NSProcessInfo".as_ptr());
        if cls.is_null() {
            return (None, None);
        }
        let sel_info = sel_registerName(c"processInfo".as_ptr());
        let sel_resp = sel_registerName(c"respondsToSelector:".as_ptr());
        let sel_thermal = sel_registerName(c"thermalState".as_ptr());
        let sel_lpm = sel_registerName(c"isLowPowerModeEnabled".as_ptr());
        let msg_ptr: unsafe extern "C" fn(
            *mut core::ffi::c_void,
            *mut core::ffi::c_void,
        ) -> *mut core::ffi::c_void = std::mem::transmute(objc_msgSend as *const ());
        let info = msg_ptr(cls, sel_info);
        if info.is_null() {
            return (None, None);
        }
        let msg_resp: unsafe extern "C" fn(
            *mut core::ffi::c_void,
            *mut core::ffi::c_void,
            *mut core::ffi::c_void,
        ) -> u8 = std::mem::transmute(objc_msgSend as *const ());
        let msg_isize: unsafe extern "C" fn(
            *mut core::ffi::c_void,
            *mut core::ffi::c_void,
        ) -> isize = std::mem::transmute(objc_msgSend as *const ());
        let msg_bool: unsafe extern "C" fn(*mut core::ffi::c_void, *mut core::ffi::c_void) -> u8 =
            std::mem::transmute(objc_msgSend as *const ());
        let headroom = if msg_resp(info, sel_resp, sel_thermal) != 0 {
            match msg_isize(info, sel_thermal) {
                0 => Some(1.0),
                1 => Some(0.65),
                2 => Some(0.25),
                3 => Some(0.0),
                _ => None,
            }
        } else {
            None
        };
        let lpm = (msg_resp(info, sel_resp, sel_lpm) != 0).then(|| msg_bool(info, sel_lpm) != 0);
        (headroom, lpm)
    }
}

#[cfg(target_os = "linux")]
fn thermal_and_freq() -> (Option<f64>, Option<f64>, Option<f64>) {
    let mut pkg_sample: Option<(f64, Option<f64>)> = None;
    let mut any_sample: Option<(f64, Option<f64>)> = None;
    let update = |slot: &mut Option<(f64, Option<f64>)>, c: f64, limit: Option<f64>| {
        if slot.is_none_or(|(prev, _)| c > prev) {
            *slot = Some((c, limit));
        }
    };

    if let Ok(entries) = std::fs::read_dir("/sys/class/hwmon") {
        for entry in entries.flatten() {
            let dir = entry.path();
            let name = std::fs::read_to_string(dir.join("name"))
                .map(|s| s.trim().to_ascii_lowercase())
                .unwrap_or_default();
            let is_cpu = name.contains("k10temp")
                || name.contains("coretemp")
                || name.contains("zenpower")
                || name.contains("cpu")
                || name.contains("soc_thermal");
            for idx in 1..=8 {
                let Ok(raw) = std::fs::read_to_string(dir.join(format!("temp{idx}_input"))) else {
                    continue;
                };
                let Ok(milli) = raw.trim().parse::<f64>() else {
                    continue;
                };
                let c = milli / 1000.0;
                if !(10.0..=120.0).contains(&c) {
                    continue;
                }
                let limit = std::fs::read_to_string(dir.join(format!("temp{idx}_max")))
                    .or_else(|_| std::fs::read_to_string(dir.join(format!("temp{idx}_crit"))))
                    .ok()
                    .and_then(|s| s.trim().parse::<f64>().ok())
                    .map(|m| m / 1000.0)
                    .filter(|t| (50.0..=125.0).contains(t));
                update(&mut any_sample, c, limit);
                if is_cpu {
                    update(&mut pkg_sample, c, limit);
                }
            }
        }
    }

    if let Ok(entries) = std::fs::read_dir("/sys/class/thermal") {
        for entry in entries.flatten() {
            let dir = entry.path();
            let Ok(raw) = std::fs::read_to_string(dir.join("temp")) else {
                continue;
            };
            let Ok(milli) = raw.trim().parse::<f64>() else {
                continue;
            };
            let c = milli / 1000.0;
            if !(10.0..=120.0).contains(&c) {
                continue;
            }
            let mut limit: Option<f64> = None;
            for tp in 0..=4 {
                if let Ok(traw) = std::fs::read_to_string(dir.join(format!("trip_point_{tp}_temp")))
                    && let Ok(tm) = traw.trim().parse::<f64>()
                {
                    let tc = tm / 1000.0;
                    if (50.0..=125.0).contains(&tc) {
                        limit = Some(limit.map_or(tc, |cur| cur.min(tc)));
                    }
                }
            }
            update(&mut any_sample, c, limit);
            if let Ok(kind) = std::fs::read_to_string(dir.join("type")) {
                let k = kind.trim();
                if k.contains("x86_pkg_temp") || k.contains("cpu") || k.contains("Tctl") {
                    update(&mut pkg_sample, c, limit);
                }
            }
        }
    }

    let chosen = pkg_sample.or(any_sample);
    let temp = chosen.map(|(c, _)| c);
    let headroom = chosen.map(|(c, lim)| thermal_headroom_from_temp(c, lim));

    let freq_ratio = (|| {
        let cur = std::fs::read_to_string("/sys/devices/system/cpu/cpu0/cpufreq/scaling_cur_freq")
            .ok()?
            .trim()
            .parse::<f64>()
            .ok()?;
        let max = std::fs::read_to_string("/sys/devices/system/cpu/cpu0/cpufreq/cpuinfo_max_freq")
            .ok()?
            .trim()
            .parse::<f64>()
            .ok()?;
        (cur > 0.0 && max > 0.0).then_some((cur / max).clamp(0.1, 2.0))
    })();

    (temp, headroom, freq_ratio)
}

#[cfg(windows)]
fn thermal_and_freq() -> (Option<f64>, Option<f64>, Option<f64>) {
    #[link(name = "kernel32")]
    unsafe extern "system" {
        fn GetActiveProcessorCount(group: u16) -> u32;
    }
    #[link(name = "powrprof")]
    unsafe extern "system" {
        fn CallNtPowerInformation(
            level: i32,
            input: *const core::ffi::c_void,
            input_len: u32,
            output: *mut core::ffi::c_void,
            output_len: u32,
        ) -> i32;
    }
    #[repr(C)]
    #[derive(Clone, Copy, Default)]
    struct ProcessorPowerInfo {
        number: u32,
        max_mhz: u32,
        current_mhz: u32,
        mhz_limit: u32,
        max_idle_state: u32,
        current_idle_state: u32,
    }
    const PROCESSOR_INFORMATION: i32 = 11;
    const ALL_PROCESSOR_GROUPS: u16 = 0xFFFF;

    let n = unsafe { GetActiveProcessorCount(ALL_PROCESSOR_GROUPS) } as usize;
    let n = n.clamp(1, 512);
    let mut infos = vec![ProcessorPowerInfo::default(); n];
    let bytes = (infos.len() * std::mem::size_of::<ProcessorPowerInfo>()) as u32;
    let status = unsafe {
        CallNtPowerInformation(
            PROCESSOR_INFORMATION,
            std::ptr::null(),
            0,
            infos.as_mut_ptr().cast(),
            bytes,
        )
    };
    if status != 0 {
        return (None, None, None);
    }
    let mut min_limit_ratio: Option<f64> = None;
    let mut max_cur_ratio: Option<f64> = None;
    for info in &infos {
        if info.max_mhz == 0 {
            continue;
        }
        let max_f = info.max_mhz as f64;
        if info.mhz_limit > 0 {
            let lr = (info.mhz_limit as f64 / max_f).clamp(0.0, 1.0);
            min_limit_ratio = Some(min_limit_ratio.map_or(lr, |cur| cur.min(lr)));
        }
        if info.current_mhz > 0 {
            let cr = (info.current_mhz as f64 / max_f).clamp(0.1, 2.0);
            max_cur_ratio = Some(max_cur_ratio.map_or(cr, |cur| cur.max(cr)));
        }
    }
    (None, min_limit_ratio, max_cur_ratio)
}

#[cfg(target_os = "macos")]
fn thermal_and_freq() -> (Option<f64>, Option<f64>, Option<f64>) {
    let (headroom, _) = macos_nsprocessinfo();
    (None, headroom, None)
}

#[cfg(not(any(target_os = "linux", windows, target_os = "macos")))]
fn thermal_and_freq() -> (Option<f64>, Option<f64>, Option<f64>) {
    (None, None, None)
}

#[cfg(any(test, target_os = "linux"))]
fn thermal_headroom_from_temp(temp_c: f64, limit_c: Option<f64>) -> f64 {
    let t_max = limit_c.unwrap_or(95.0).max(55.0);
    let span = (t_max - 40.0).max(15.0);
    ((t_max - temp_c) / span).clamp(0.0, 1.0)
}

#[cfg(target_os = "linux")]
fn psi_some_avg10(path: &str) -> Option<f64> {
    let raw = std::fs::read_to_string(path).ok()?;
    parse_psi_some_avg10(&raw)
}

#[cfg(not(target_os = "linux"))]
fn psi_some_avg10(_path: &str) -> Option<f64> {
    None
}

#[cfg(any(test, target_os = "linux"))]
fn parse_psi_some_avg10(raw: &str) -> Option<f64> {
    for line in raw.lines() {
        if !line.starts_with("some ") {
            continue;
        }
        for tok in line.split_whitespace() {
            if let Some(val) = tok.strip_prefix("avg10=") {
                return val
                    .parse::<f64>()
                    .ok()
                    .filter(|v| v.is_finite() && *v >= 0.0);
            }
        }
    }
    None
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_psi_meminfo_dirty_and_thermal_headroom() {
        let raw = "some avg10=12.50 avg60=5.00 avg300=1.20 total=999\nfull avg10=0.00\n";
        assert_eq!(parse_psi_some_avg10(raw), Some(12.5));
        assert_eq!(parse_psi_some_avg10("full avg10=1.00\n"), None);

        let mem = parse_proc_meminfo(
            "MemTotal:       10000 kB\nMemAvailable:    5000 kB\nDirty:            500 kB\nWriteback:        500 kB\n",
        );
        assert_eq!(mem.total, Some(10_000 * 1024));
        assert_eq!(mem.avail, Some(5_000 * 1024));
        assert!((mem.dirty_writeback_ratio.unwrap() - 0.1).abs() < 1e-9);

        assert!((thermal_headroom_from_temp(40.0, Some(95.0)) - 1.0).abs() < 1e-9);
        assert_eq!(thermal_headroom_from_temp(95.0, Some(95.0)), 0.0);
        assert!(thermal_headroom_from_temp(85.0, Some(105.0)) > 0.25);
    }
}
