//! Rust 采集层（替代 C# sidecar + LHM，见 docs/rust-collector-plan.md）。
//!
//! 第 0+1 阶段：骨架 + Windows API 项（内存/网卡/硬盘/uptime/IP/CPU 负载与频率）。
//! 产出与 sidecar `/api/hardware` 相同的键名/格式/键序（字符串值），
//! 未实现的键按 sidecar 缺失口径填 "0"/"--"/""，帧指标键直接缺失（前端显示 --）。
//! 通过环境变量 HWDASH_RUST_COLLECTOR=1 启用，默认仍走 sidecar。
//!
//! 规范：不写磁盘（报错由上层写 hwdash-error.log 一行）；只读采集。
//! 参考来源：Argus（AGPL，仅借鉴接口用法/结构，不复制代码）、
//! PawnIO.Modules、LHM 寄存器表、LACT 的 NVAPI 电压用法；
//! 成熟 crate 优先（NVML 绑定、后续 ETW 用 ferrisetw），不重复造轮子。

use crate::contract::{now_ms, HardwareSnapshot};
use std::collections::HashMap;
use std::time::Instant;

/// 是否启用 Rust 采集层（环境变量 HWDASH_RUST_COLLECTOR=1）。
pub fn rust_collector_enabled() -> bool {
    std::env::var("HWDASH_RUST_COLLECTOR")
        .map(|v| v == "1")
        .unwrap_or(false)
}

// ---------------------------------------------------------------------------
// 格式化/换算（纯函数，单元测试覆盖；格式严格对齐 sidecar MapSensors）
// ---------------------------------------------------------------------------

/// F0：整数（温度/频率/风扇/内存 MB）。
pub fn fmt_f0(v: f64) -> String {
    format!("{v:.0}")
}
/// F1：一位小数（负载/功耗/硬盘速率 MB/s/累计流量 MB）。
pub fn fmt_f1(v: f64) -> String {
    format!("{v:.1}")
}
/// F2：两位小数（网卡速率 KB/s、PCIe MB/s）。
pub fn fmt_f2(v: f64) -> String {
    format!("{v:.2}")
}
/// F3：三位小数（电压，CPU/GPU 阶段使用）。
#[allow(dead_code)]
pub fn fmt_f3(v: f64) -> String {
    format!("{v:.3}")
}

/// 字节 → MiB（sidecar 内存/显存口径：GB×1024 取整，等价 MiB 取整）。
pub fn bytes_to_mib(bytes: u64) -> f64 {
    bytes as f64 / 1_048_576.0
}

/// 计数器差分速率：(cur-prev)/dt 秒；计数器回绕/重置（cur<prev）返回 0。
pub fn counter_rate(prev: u64, cur: u64, dt_secs: f64) -> f64 {
    if dt_secs <= 0.0 || cur < prev {
        return 0.0;
    }
    (cur - prev) as f64 / dt_secs
}

/// SUPTIME 格式：`{天}d {HH}:{MM}:{SS}`（sidecar 同款）。
pub fn format_uptime(total_secs: u64) -> String {
    let days = total_secs / 86_400;
    let h = (total_secs % 86_400) / 3_600;
    let m = (total_secs % 3_600) / 60;
    let s = total_secs % 60;
    format!("{days}d {h:02}:{m:02}:{s:02}")
}

/// CPU 负载：idle 差分占 total 差分比例 → 使用率%（0..100 钳制）。
pub fn cpu_usage_percent(idle_delta: u64, total_delta: u64) -> f64 {
    if total_delta == 0 {
        return 0.0;
    }
    let idle = idle_delta.min(total_delta) as f64;
    (100.0 * (1.0 - idle / total_delta as f64)).clamp(0.0, 100.0)
}

/// 主 IP 排序等级（与 sidecar GetPrimaryIP 一致，越小越优先）。
pub fn ip_rank(octets: [u8; 4]) -> u8 {
    match octets {
        [192, 168, ..] => 0,
        [10, ..] => 1,
        [172, b, ..] if (16..=31).contains(&b) => 2,
        [100, b, ..] if (64..=127).contains(&b) => 4,
        _ => 3,
    }
}

/// IP 是否应排除（回环/APIPA/代理 TUN 段 198.18.0.0/15）。
pub fn ip_excluded(octets: [u8; 4]) -> bool {
    octets[0] == 127
        || (octets[0] == 169 && octets[1] == 254)
        || (octets[0] == 198 && (octets[1] == 18 || octets[1] == 19))
}

/// 网卡是否保留：以太网(6)/Wi-Fi(71) 且链路 Up(1)；虚拟 TUN/蓝牙/热点
/// 类型不同（53/131/23 等）自然剔除，与 sidecar 物理网卡过滤同目的。
pub fn nic_keep(if_type: u32, oper_status: i32) -> bool {
    (if_type == 6 || if_type == 71) && oper_status == 1
}

// ---------------------------------------------------------------------------
// 采集器状态（差分基线；轮询线程独占）
// ---------------------------------------------------------------------------

#[derive(Default)]
pub struct Collector {
    /// 上一轮每逻辑处理器 (idle, kernel, user) 100ns 计数。
    prev_cpu: Vec<(u64, u64, u64)>,
    /// 上一轮网卡累计字节：InterfaceIndex → (in, out, 时刻)。
    prev_nic: HashMap<u32, (u64, u64, Instant)>,
    /// 上一轮硬盘累计字节：物理磁盘号 → (read, write, 时刻)。
    prev_disk: HashMap<u32, (u64, u64, Instant)>,
    /// 盘符映射缓存（物理磁盘号 → "C:"），只查一次。
    disk_letters: Option<HashMap<u32, String>>,
}

impl Collector {
    pub fn new() -> Self {
        Self::default()
    }

    /// 采一轮快照。任何子项失败只让对应键缺失/回退，绝不整体报错。
    pub fn collect(&mut self) -> HardwareSnapshot {
        let mut v: Vec<(String, String)> = Vec::with_capacity(80);
        let mut push = |k: &str, val: String| v.push((k.to_string(), val));

        // ---- CPU（温度/电压/功耗待 PawnIO 阶段，先按缺失口径）----
        push("TCPU", "0".into());
        let (cpu_uti, cpu_max, cpu_clk) = self.cpu_load_and_clock();
        push("SCPUUTI", fmt_f1(cpu_uti));
        push("SCPUMAX", fmt_f1(cpu_max));
        push("SCPUCLK", fmt_f0(cpu_clk));
        // 有效频率 APERF/MPERF 在 PawnIO 阶段；本阶段与当前频率同源。
        push("SCPUCLKEFF", fmt_f0(cpu_clk));
        push("VCPU", "--".into());
        push("PCPUPKG", "0".into());

        // ---- 主板 SuperIO（IT8696E 待补）----
        push("TCHIP", "--".into());
        push("TVRM", "--".into());
        push("FCPU", "--".into());
        push("FCHA1", "--".into());

        // ---- GPU（NVML 阶段；VGPU1 电压走 NVAPI ClientVoltRailsGetStatus，
        // nvapi_QueryInterface 0x465F9BCF，同阶段实现）----
        for k in [
            "TGPU1",
            "TGPU1MEM",
            "SGPU1UTI",
            "SVMEMUSAGE",
            "SGPU1CLK",
            "SGPU1MEMCLK",
            "PGPU1",
            "PGPU1CORE",
        ] {
            push(k, "0".into());
        }
        push("SPCIE1RX", "0.00".into());
        push("SPCIE1TX", "0.00".into());
        for k in ["VGPU1", "DGPU1", "DGPU1GPU2", "SUSEDVMEM", "SFREEVEM"] {
            push(k, "0".into());
        }

        // ---- 内存 ----
        let (used_mb, free_mb) = memory_mb();
        push("SUSEDMEM", fmt_f0(used_mb));
        push("SFREEMEM", fmt_f0(free_mb));
        for i in 1..=4 {
            push(&format!("TDIMM{i}"), String::new());
        }

        // ---- uptime / IP ----
        push("SUPTIME", format_uptime(uptime_secs()));
        push("SPRIIPADDR", primary_ip());

        // 帧指标键（SRTSSFPS/SFRAMETIME/SGPUBUSY/SGPULATENCY/SCPUBUSY）
        // 本阶段缺失，前端按缺失显示 --。

        // ---- 硬盘 / 网卡（动态键）----
        let disks = self.disks();
        let nics = self.nics();
        drop(push);
        v.extend(disks);
        v.extend(nics);
        let mut push = |k: &str, val: String| v.push((k.to_string(), val));

        // ---- 状态灯 ----
        push("__admin", if is_admin() { "true" } else { "false" }.into());
        push("__pawnio_status", pawnio_status().into());

        HardwareSnapshot {
            values: v,
            fetched_at_ms: now_ms(),
        }
    }

    fn cpu_load_and_clock(&mut self) -> (f64, f64, f64) {
        let cur = cpu_times();
        let clock = cpu_clock_mhz();
        if cur.is_empty() || self.prev_cpu.len() != cur.len() {
            self.prev_cpu = cur;
            return (0.0, 0.0, clock);
        }
        let mut total_idle = 0u64;
        let mut total_all = 0u64;
        let mut max_uti = 0.0f64;
        for (prev, now) in self.prev_cpu.iter().zip(cur.iter()) {
            let idle = now.0.saturating_sub(prev.0);
            let kernel = now.1.saturating_sub(prev.1);
            let user = now.2.saturating_sub(prev.2);
            // kernel 含 idle（Windows 口径），total = kernel + user。
            let total = kernel + user;
            total_idle += idle;
            total_all += total;
            max_uti = max_uti.max(cpu_usage_percent(idle, total));
        }
        self.prev_cpu = cur;
        (cpu_usage_percent(total_idle, total_all), max_uti, clock)
    }

    fn nics(&mut self) -> Vec<(String, String)> {
        let mut rows = nic_rows();
        rows.sort_by(|a, b| a.name.cmp(&b.name));
        let now = Instant::now();
        let mut out = Vec::new();
        for (i, row) in rows.iter().enumerate() {
            let idx = i + 1;
            let (dl_kbs, ul_kbs) = match self.prev_nic.get(&row.index) {
                Some(&(pin, pout, at)) => {
                    let dt = now.duration_since(at).as_secs_f64();
                    (
                        counter_rate(pin, row.in_octets, dt) / 1024.0,
                        counter_rate(pout, row.out_octets, dt) / 1024.0,
                    )
                }
                None => (0.0, 0.0),
            };
            self.prev_nic
                .insert(row.index, (row.in_octets, row.out_octets, now));
            out.push((format!("SNIC{idx}NAME"), row.name.clone()));
            out.push((format!("SNIC{idx}DLRATE"), fmt_f2(dl_kbs)));
            out.push((format!("SNIC{idx}ULRATE"), fmt_f2(ul_kbs)));
            out.push((
                format!("SNIC{idx}TOTDL"),
                fmt_f1(bytes_to_mib(row.in_octets)),
            ));
        }
        if rows.is_empty() {
            out.push(("SNIC1DLRATE".into(), "0.00".into()));
            out.push(("SNIC1ULRATE".into(), "0.00".into()));
            out.push(("SNIC1TOTDL".into(), "0.0".into()));
        }
        out
    }

    fn disks(&mut self) -> Vec<(String, String)> {
        if self.disk_letters.is_none() {
            self.disk_letters = Some(disk_letters());
        }
        let letters = self.disk_letters.clone().unwrap_or_default();
        let mut disks = disk_rows();
        for d in &mut disks {
            d.letter = letters.get(&d.number).cloned().unwrap_or_default();
        }
        disks.sort_by(|a, b| match (a.letter.is_empty(), b.letter.is_empty()) {
            (false, false) => a.letter.cmp(&b.letter),
            (false, true) => std::cmp::Ordering::Less,
            (true, false) => std::cmp::Ordering::Greater,
            (true, true) => a.model.cmp(&b.model),
        });
        let now = Instant::now();
        let mut out = Vec::new();
        for (i, d) in disks.iter().take(8).enumerate() {
            let idx = i + 1;
            let (r_mbs, w_mbs) = match (d.read_bytes, d.write_bytes, self.prev_disk.get(&d.number))
            {
                (Some(r), Some(w), Some(&(pr, pw, at))) => {
                    let dt = now.duration_since(at).as_secs_f64();
                    (
                        counter_rate(pr, r, dt) / 1_048_576.0,
                        counter_rate(pw, w, dt) / 1_048_576.0,
                    )
                }
                _ => (0.0, 0.0),
            };
            if let (Some(r), Some(w)) = (d.read_bytes, d.write_bytes) {
                self.prev_disk.insert(d.number, (r, w, now));
            }
            out.push((format!("SDISK{idx}NAME"), d.model.clone()));
            out.push((format!("SDISK{idx}LETTER"), d.letter.clone()));
            out.push((
                format!("TDISK{idx}"),
                d.temp_c.map(fmt_f0).unwrap_or_else(|| "--".into()),
            ));
            out.push((format!("SDISK{idx}R"), fmt_f1(r_mbs)));
            out.push((format!("SDISK{idx}W"), fmt_f1(w_mbs)));
        }
        out
    }
}

struct NicRow {
    index: u32,
    name: String,
    in_octets: u64,
    out_octets: u64,
}

struct DiskRow {
    number: u32,
    model: String,
    letter: String,
    temp_c: Option<f64>,
    read_bytes: Option<u64>,
    write_bytes: Option<u64>,
}

// ---------------------------------------------------------------------------
// Windows 实现
// ---------------------------------------------------------------------------

#[cfg(windows)]
mod win {
    use super::{DiskRow, NicRow};
    use std::collections::HashMap;
    use windows::Win32::NetworkManagement::IpHelper::{
        FreeMibTable, GetAdaptersAddresses, GetIfTable2, GAA_FLAG_SKIP_ANYCAST,
        GAA_FLAG_SKIP_DNS_SERVER, GAA_FLAG_SKIP_MULTICAST, IP_ADAPTER_ADDRESSES_LH,
    };
    use windows::Win32::Networking::WinSock::{AF_INET, SOCKADDR_IN};
    use windows::Win32::System::SystemInformation::{
        GetTickCount64, GlobalMemoryStatusEx, MEMORYSTATUSEX,
    };

    pub fn memory_mb() -> (f64, f64) {
        unsafe {
            let mut st = MEMORYSTATUSEX {
                dwLength: std::mem::size_of::<MEMORYSTATUSEX>() as u32,
                ..Default::default()
            };
            if GlobalMemoryStatusEx(&mut st).is_ok() {
                let used = st.ullTotalPhys.saturating_sub(st.ullAvailPhys);
                (
                    super::bytes_to_mib(used),
                    super::bytes_to_mib(st.ullAvailPhys),
                )
            } else {
                (0.0, 0.0)
            }
        }
    }

    pub fn uptime_secs() -> u64 {
        unsafe { GetTickCount64() / 1000 }
    }

    /// 每逻辑处理器 (idle, kernel, user) 100ns 计数：
    /// NtQuerySystemInformation(SystemProcessorPerformanceInformation=8)。
    pub fn cpu_times() -> Vec<(u64, u64, u64)> {
        #[repr(C)]
        #[derive(Clone, Copy, Default)]
        struct ProcPerf {
            idle: i64,
            kernel: i64,
            user: i64,
            dpc: i64,
            interrupt: i64,
            interrupt_count: u32,
            _pad: u32,
        }
        extern "system" {
            fn NtQuerySystemInformation(
                class: u32,
                info: *mut core::ffi::c_void,
                len: u32,
                ret_len: *mut u32,
            ) -> i32;
        }
        let n = std::thread::available_parallelism()
            .map(|v| v.get())
            .unwrap_or(1)
            .max(1);
        let mut buf = vec![ProcPerf::default(); n * 2];
        let mut ret: u32 = 0;
        let status = unsafe {
            NtQuerySystemInformation(
                8,
                buf.as_mut_ptr() as *mut core::ffi::c_void,
                (buf.len() * std::mem::size_of::<ProcPerf>()) as u32,
                &mut ret,
            )
        };
        if status != 0 {
            return Vec::new();
        }
        let count = (ret as usize / std::mem::size_of::<ProcPerf>()).min(buf.len());
        buf[..count]
            .iter()
            .map(|p| {
                (
                    p.idle.max(0) as u64,
                    p.kernel.max(0) as u64,
                    p.user.max(0) as u64,
                )
            })
            .collect()
    }

    /// 当前频率 MHz（取各处理器最大值）：
    /// CallNtPowerInformation(ProcessorInformation=11) 的 CurrentMhz。
    pub fn cpu_clock_mhz() -> f64 {
        #[repr(C)]
        #[derive(Clone, Copy, Default)]
        struct ProcPower {
            number: u32,
            max_mhz: u32,
            current_mhz: u32,
            mhz_limit: u32,
            max_idle_state: u32,
            current_idle_state: u32,
        }
        extern "system" {
            fn CallNtPowerInformation(
                level: u32,
                input: *const core::ffi::c_void,
                input_len: u32,
                output: *mut core::ffi::c_void,
                output_len: u32,
            ) -> i32;
        }
        let n = std::thread::available_parallelism()
            .map(|v| v.get())
            .unwrap_or(1)
            .max(1);
        let mut buf = vec![ProcPower::default(); n];
        let status = unsafe {
            CallNtPowerInformation(
                11,
                std::ptr::null(),
                0,
                buf.as_mut_ptr() as *mut core::ffi::c_void,
                (buf.len() * std::mem::size_of::<ProcPower>()) as u32,
            )
        };
        if status != 0 {
            return 0.0;
        }
        buf.iter().map(|p| p.current_mhz).max().unwrap_or(0) as f64
    }

    pub fn nic_rows() -> Vec<NicRow> {
        unsafe {
            let mut table: *mut windows::Win32::NetworkManagement::IpHelper::MIB_IF_TABLE2 =
                std::ptr::null_mut();
            if GetIfTable2(&mut table).0 != 0 || table.is_null() {
                return Vec::new();
            }
            let count = (*table).NumEntries as usize;
            let rows_ptr = std::ptr::addr_of!((*table).Table)
                as *const windows::Win32::NetworkManagement::IpHelper::MIB_IF_ROW2;
            let mut out = Vec::new();
            for i in 0..count {
                let row = &*rows_ptr.add(i);
                if !super::nic_keep(row.Type, row.OperStatus.0) {
                    continue;
                }
                let name = wide_to_string(&row.Alias);
                if name.is_empty() {
                    continue;
                }
                out.push(NicRow {
                    index: row.InterfaceIndex,
                    name,
                    in_octets: row.InOctets,
                    out_octets: row.OutOctets,
                });
            }
            FreeMibTable(table as *const core::ffi::c_void);
            out
        }
    }

    fn wide_to_string(w: &[u16]) -> String {
        let len = w.iter().position(|&c| c == 0).unwrap_or(w.len());
        String::from_utf16_lossy(&w[..len]).trim().to_string()
    }

    pub fn primary_ip() -> String {
        unsafe {
            let flags = GAA_FLAG_SKIP_ANYCAST | GAA_FLAG_SKIP_MULTICAST | GAA_FLAG_SKIP_DNS_SERVER;
            let mut size: u32 = 0;
            let _ = GetAdaptersAddresses(AF_INET.0 as u32, flags, None, None, &mut size);
            if size == 0 {
                return "127.0.0.1".into();
            }
            let mut buf = vec![0u8; size as usize];
            let addrs = buf.as_mut_ptr() as *mut IP_ADAPTER_ADDRESSES_LH;
            if GetAdaptersAddresses(AF_INET.0 as u32, flags, None, Some(addrs), &mut size) != 0 {
                return "127.0.0.1".into();
            }
            let mut candidates: Vec<[u8; 4]> = Vec::new();
            let mut cur = addrs;
            while !cur.is_null() {
                // OperStatus=1(Up)，IfType 排除 loopback(24)/tunnel(131)。
                if (*cur).OperStatus.0 == 1 && (*cur).IfType != 24 && (*cur).IfType != 131 {
                    let mut ua = (*cur).FirstUnicastAddress;
                    while !ua.is_null() {
                        let sa = (*ua).Address.lpSockaddr as *const SOCKADDR_IN;
                        if !sa.is_null() && (*sa).sin_family == AF_INET {
                            let octets = (*sa).sin_addr.S_un.S_addr.to_ne_bytes();
                            if !super::ip_excluded(octets) {
                                candidates.push(octets);
                            }
                        }
                        ua = (*ua).Next;
                    }
                }
                cur = (*cur).Next;
            }
            candidates.sort_by_key(|o| (super::ip_rank(*o), *o));
            candidates
                .first()
                .map(|o| format!("{}.{}.{}.{}", o[0], o[1], o[2], o[3]))
                .unwrap_or_else(|| "127.0.0.1".into())
        }
    }

    // ---- 硬盘：PhysicalDrive 枚举 + 存储 IOCTL ----

    const GENERIC_READ: u32 = 0x8000_0000;
    const FILE_SHARE_ALL: u32 = 0x1 | 0x2 | 0x4;
    const OPEN_EXISTING: u32 = 3;
    const IOCTL_STORAGE_QUERY_PROPERTY: u32 = 0x002D_1400;
    const IOCTL_DISK_PERFORMANCE: u32 = 0x0007_0020;
    const IOCTL_VOLUME_GET_VOLUME_DISK_EXTENTS: u32 = 0x0056_0000;

    extern "system" {
        fn CreateFileW(
            name: *const u16,
            access: u32,
            share: u32,
            sec: *const core::ffi::c_void,
            disposition: u32,
            flags: u32,
            template: isize,
        ) -> isize;
        fn DeviceIoControl(
            handle: isize,
            code: u32,
            input: *const core::ffi::c_void,
            input_len: u32,
            output: *mut core::ffi::c_void,
            output_len: u32,
            returned: *mut u32,
            overlapped: *mut core::ffi::c_void,
        ) -> i32;
        fn CloseHandle(handle: isize) -> i32;
        fn GetLogicalDriveStringsW(len: u32, buf: *mut u16) -> u32;
        fn GetDriveTypeW(root: *const u16) -> u32;
    }

    fn wide(s: &str) -> Vec<u16> {
        s.encode_utf16().chain(std::iter::once(0)).collect()
    }

    fn open_device(path: &str) -> Option<isize> {
        let w = wide(path);
        let h = unsafe {
            CreateFileW(
                w.as_ptr(),
                GENERIC_READ,
                FILE_SHARE_ALL,
                std::ptr::null(),
                OPEN_EXISTING,
                0,
                0,
            )
        };
        if h == -1 || h == 0 {
            None
        } else {
            Some(h)
        }
    }

    fn ioctl(handle: isize, code: u32, input: &[u8], output: &mut [u8]) -> Option<usize> {
        let mut returned: u32 = 0;
        let ok = unsafe {
            DeviceIoControl(
                handle,
                code,
                input.as_ptr() as *const core::ffi::c_void,
                input.len() as u32,
                output.as_mut_ptr() as *mut core::ffi::c_void,
                output.len() as u32,
                &mut returned,
                std::ptr::null_mut(),
            )
        };
        if ok != 0 {
            Some(returned as usize)
        } else {
            None
        }
    }

    fn u32_at(buf: &[u8], off: usize) -> u32 {
        buf.get(off..off + 4)
            .map(|b| u32::from_le_bytes(b.try_into().unwrap()))
            .unwrap_or(0)
    }
    fn i64_at(buf: &[u8], off: usize) -> i64 {
        buf.get(off..off + 8)
            .map(|b| i64::from_le_bytes(b.try_into().unwrap()))
            .unwrap_or(0)
    }
    fn i16_at(buf: &[u8], off: usize) -> i16 {
        buf.get(off..off + 2)
            .map(|b| i16::from_le_bytes(b.try_into().unwrap()))
            .unwrap_or(0)
    }

    /// 物理磁盘号 → 盘符：枚举卷，IOCTL_VOLUME_GET_VOLUME_DISK_EXTENTS。
    pub fn disk_letters() -> HashMap<u32, String> {
        let mut map = HashMap::new();
        let mut buf = vec![0u16; 512];
        let len = unsafe { GetLogicalDriveStringsW(buf.len() as u32, buf.as_mut_ptr()) };
        if len == 0 || len as usize > buf.len() {
            return map;
        }
        let text = String::from_utf16_lossy(&buf[..len as usize]);
        for root in text.split('\0').filter(|s| s.len() >= 2) {
            let letter = &root[..2]; // "C:"
            let root_w = wide(root);
            // DRIVE_FIXED=3 / DRIVE_REMOVABLE=2 都尝试。
            let drive_type = unsafe { GetDriveTypeW(root_w.as_ptr()) };
            if drive_type != 3 && drive_type != 2 {
                continue;
            }
            let Some(h) = open_device(&format!("\\\\.\\{letter}")) else {
                continue;
            };
            let mut out = vec![0u8; 1024];
            if let Some(n) = ioctl(h, IOCTL_VOLUME_GET_VOLUME_DISK_EXTENTS, &[], &mut out) {
                if n >= 8 {
                    let count = u32_at(&out, 0);
                    // VOLUME_DISK_EXTENTS: NumberOfDiskExtents u32 + 对齐填充，
                    // DISK_EXTENT{ DiskNumber u32, 填充, StartingOffset i64, ExtentLength i64 } 24B。
                    for i in 0..count as usize {
                        let off = 8 + i * 24;
                        if off + 4 <= n {
                            map.entry(u32_at(&out, off))
                                .or_insert_with(|| letter.to_string());
                        }
                    }
                }
            }
            unsafe { CloseHandle(h) };
        }
        map
    }

    pub fn disk_rows() -> Vec<DiskRow> {
        let mut out = Vec::new();
        for number in 0..16u32 {
            let Some(h) = open_device(&format!("\\\\.\\PhysicalDrive{number}")) else {
                continue;
            };
            let model = disk_model(h);
            let temp_c = disk_temperature(h);
            let (read_bytes, write_bytes) = disk_perf(h);
            unsafe { CloseHandle(h) };
            if model.is_empty() && read_bytes.is_none() {
                continue;
            }
            out.push(DiskRow {
                number,
                model,
                letter: String::new(),
                temp_c,
                read_bytes,
                write_bytes,
            });
        }
        out
    }

    fn disk_model(handle: isize) -> String {
        // STORAGE_PROPERTY_QUERY{ PropertyId=0(Device), QueryType=0(Standard) }
        let query = [0u8; 12];
        let mut out = vec![0u8; 1024];
        let Some(n) = ioctl(handle, IOCTL_STORAGE_QUERY_PROPERTY, &query, &mut out) else {
            return String::new();
        };
        if n < 36 {
            return String::new();
        }
        // STORAGE_DEVICE_DESCRIPTOR: ProductIdOffset 在 +16。
        let off = u32_at(&out, 16) as usize;
        if off == 0 || off >= n {
            return String::new();
        }
        let end = out[off..n]
            .iter()
            .position(|&b| b == 0)
            .map(|p| off + p)
            .unwrap_or(n);
        String::from_utf8_lossy(&out[off..end]).trim().to_string()
    }

    fn disk_temperature(handle: isize) -> Option<f64> {
        // StorageDeviceTemperatureProperty=52，STORAGE_TEMPERATURE_DATA_DESCRIPTOR：
        // Version u32, Size u32, CriticalTemperature i16, WarningTemperature i16,
        // InfoCount u16, 填充, TemperatureInfo[]{ Index u16, Temperature i16, ... }
        let mut query = [0u8; 12];
        query[0..4].copy_from_slice(&52u32.to_le_bytes());
        let mut out = vec![0u8; 256];
        let n = ioctl(handle, IOCTL_STORAGE_QUERY_PROPERTY, &query, &mut out)?;
        if n < 24 {
            return None;
        }
        let count = u16::from_le_bytes(out[12..14].try_into().ok()?) as usize;
        for i in 0..count {
            let off = 16 + i * 8;
            if off + 4 > n {
                break;
            }
            let temp = i16_at(&out, off + 2);
            if temp > 0 && temp < 150 {
                return Some(temp as f64);
            }
        }
        None
    }

    fn disk_perf(handle: isize) -> (Option<u64>, Option<u64>) {
        // DISK_PERFORMANCE: BytesRead i64, BytesWritten i64, ReadTime, WriteTime, ...
        let mut out = vec![0u8; 256];
        match ioctl(handle, IOCTL_DISK_PERFORMANCE, &[], &mut out) {
            Some(n) if n >= 16 => (
                Some(i64_at(&out, 0).max(0) as u64),
                Some(i64_at(&out, 8).max(0) as u64),
            ),
            _ => (None, None),
        }
    }

    pub fn is_admin() -> bool {
        extern "system" {
            fn OpenProcessToken(process: isize, access: u32, token: *mut isize) -> i32;
            fn GetCurrentProcess() -> isize;
            fn GetTokenInformation(
                token: isize,
                class: u32,
                info: *mut core::ffi::c_void,
                len: u32,
                ret: *mut u32,
            ) -> i32;
            fn CloseHandle(handle: isize) -> i32;
        }
        unsafe {
            let mut token: isize = 0;
            if OpenProcessToken(GetCurrentProcess(), 0x0008, &mut token) == 0 {
                return false;
            }
            // TokenElevation=20，TOKEN_ELEVATION{ TokenIsElevated u32 }
            let mut elevated: u32 = 0;
            let mut ret: u32 = 0;
            let ok = GetTokenInformation(
                token,
                20,
                &mut elevated as *mut u32 as *mut core::ffi::c_void,
                4,
                &mut ret,
            );
            CloseHandle(token);
            ok != 0 && elevated != 0
        }
    }

    /// PawnIO 驱动可用性：打开设备成功 = installed，失败 = missing。
    pub fn pawnio_status() -> &'static str {
        match open_device("\\\\?\\GLOBALROOT\\Device\\PawnIO") {
            Some(h) => {
                unsafe { CloseHandle(h) };
                "installed"
            }
            None => "missing",
        }
    }
}

#[cfg(not(windows))]
mod win {
    use super::{DiskRow, NicRow};
    use std::collections::HashMap;
    pub fn memory_mb() -> (f64, f64) {
        (0.0, 0.0)
    }
    pub fn uptime_secs() -> u64 {
        0
    }
    pub fn cpu_times() -> Vec<(u64, u64, u64)> {
        Vec::new()
    }
    pub fn cpu_clock_mhz() -> f64 {
        0.0
    }
    pub fn nic_rows() -> Vec<NicRow> {
        Vec::new()
    }
    pub fn primary_ip() -> String {
        "127.0.0.1".into()
    }
    pub fn disk_letters() -> HashMap<u32, String> {
        HashMap::new()
    }
    pub fn disk_rows() -> Vec<DiskRow> {
        Vec::new()
    }
    pub fn is_admin() -> bool {
        false
    }
    pub fn pawnio_status() -> &'static str {
        "unknown"
    }
}

use win::{
    cpu_clock_mhz, cpu_times, disk_letters, disk_rows, is_admin, memory_mb, nic_rows,
    pawnio_status, primary_ip, uptime_secs,
};

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn formats_match_sidecar() {
        assert_eq!(fmt_f0(42.4), "42");
        assert_eq!(fmt_f0(42.5), "42"); // Rust 四舍五入到偶数，与 C# F0 一致
        assert_eq!(fmt_f1(23.25), "23.2");
        assert_eq!(fmt_f2(0.0), "0.00");
        assert_eq!(fmt_f3(1.02), "1.020");
        assert_eq!(format_uptime(0), "0d 00:00:00");
        assert_eq!(format_uptime(90_061), "1d 01:01:01");
        assert_eq!(
            format_uptime(3 * 86_400 + 4 * 3600 + 5 * 60 + 6),
            "3d 04:05:06"
        );
    }

    #[test]
    fn conversions() {
        assert_eq!(bytes_to_mib(1_048_576), 1.0);
        assert_eq!(bytes_to_mib(0), 0.0);
        assert_eq!(counter_rate(100, 300, 2.0), 100.0);
        assert_eq!(counter_rate(300, 100, 2.0), 0.0); // 回绕
        assert_eq!(counter_rate(100, 300, 0.0), 0.0);
        assert_eq!(cpu_usage_percent(50, 100), 50.0);
        assert_eq!(cpu_usage_percent(0, 100), 100.0);
        assert_eq!(cpu_usage_percent(150, 100), 0.0);
        assert_eq!(cpu_usage_percent(0, 0), 0.0);
    }

    #[test]
    fn ip_rules() {
        assert_eq!(ip_rank([192, 168, 1, 2]), 0);
        assert_eq!(ip_rank([10, 0, 0, 2]), 1);
        assert_eq!(ip_rank([172, 20, 0, 2]), 2);
        assert_eq!(ip_rank([8, 8, 8, 8]), 3);
        assert_eq!(ip_rank([100, 100, 0, 2]), 4);
        assert!(ip_excluded([127, 0, 0, 1]));
        assert!(ip_excluded([169, 254, 1, 1]));
        assert!(ip_excluded([198, 18, 0, 1]));
        assert!(!ip_excluded([192, 168, 1, 2]));
    }

    #[test]
    fn nic_filter() {
        assert!(nic_keep(6, 1));
        assert!(nic_keep(71, 1));
        assert!(!nic_keep(6, 2)); // Down
        assert!(!nic_keep(24, 1)); // loopback
        assert!(!nic_keep(131, 1)); // tunnel/TUN
        assert!(!nic_keep(23, 1)); // PPP
    }

    #[test]
    fn snapshot_keys_and_order() {
        let mut c = Collector::new();
        let snap = c.collect();
        let keys: Vec<&str> = snap.values.iter().map(|(k, _)| k.as_str()).collect();
        // 固定键序与 sidecar MapSensors 一致（帧键缺失、动态键在状态键之前）。
        assert_eq!(
            &keys[..6],
            [
                "TCPU",
                "SCPUUTI",
                "SCPUMAX",
                "SCPUCLK",
                "SCPUCLKEFF",
                "VCPU"
            ]
        );
        assert!(keys.contains(&"SUSEDMEM"));
        assert!(keys.contains(&"SUPTIME"));
        assert!(keys.contains(&"SPRIIPADDR"));
        assert!(!keys.contains(&"SRTSSFPS"));
        assert!(!keys.contains(&"SFRAMETIME"));
        assert_eq!(keys[keys.len() - 2], "__admin");
        assert_eq!(keys[keys.len() - 1], "__pawnio_status");
        // 缺失口径
        assert_eq!(snap.get("VCPU"), Some("--"));
        assert_eq!(snap.get("TCHIP"), Some("--"));
        assert_eq!(snap.get("TDIMM1"), Some(""));
        assert_eq!(snap.get("SPCIE1RX"), Some("0.00"));
    }
}
