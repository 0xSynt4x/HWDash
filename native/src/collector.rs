//! Rust 采集层（默认唯一数据源，替代旧 C# sidecar + LHM；契约见 docs/contracts.md）。
//!
//! 第 0+1 阶段：骨架 + Windows API 项（内存/网卡/硬盘/uptime/IP/CPU 负载与频率）。
//! 第 2 阶段：GPU（NVAPI 为主；整卡功耗与 PCIe 吞吐走 NVML——
//! NVAPI PowerTopology Board 域实测 17.7W vs NVML 30W+ 口径不对，
//! PCIe NVAPI 无源，2026-12-23 退回 NVML，接受其 ~20MB 私有驻留）。
//! 第 3 阶段：CPU（PawnIO 签名模块：SMN 温度/能量功耗/APERF 有效频率/
//! SMU PM 表电压；Intel 留骨架）。
//! 第 4 阶段：主板 SuperIO IT8696E（LpcIO 模块；VCPU 切回 SuperIO
//! Vcore 口径，SMU 电压为回退）。
//! 对照修复：GPU 显存温度走 NVAPI 热传感器（NVML field 82 在消费级
//! Blackwell 上不报）、硬盘温度补 NVMe 健康日志与 ATA SMART 回退、
//! 内存条温度走 SMBus SPD5118/TSOD（SmbusPIIX4/SmbusI801 模块）。
//! 产出与旧 sidecar 相同的键名/格式/键序（字符串值，见 docs/contracts.md），
//! 未实现的键按 sidecar 缺失口径填 "0"/"--"/""。
//! 最后阶段：帧指标走 ETW 自研采集（frames.rs，替代 PresentMon）。
//!
//! 规范：不写磁盘（报错由上层写 hwdash-error.log 一行）；只读采集。
//! 参考来源：Argus（AGPL，仅借鉴接口用法/结构，不复制代码）、
//! PawnIO.Modules、LHM 寄存器表、LACT 的 NVAPI 电压用法；
//! 成熟 crate 优先，不重复造轮子（ETW 手写见 frames.rs）。

use crate::contract::{now_ms, HardwareSnapshot};
use std::collections::HashMap;
use std::time::Instant;

/// 环境变量开关解析：仅 "1" 为开（其余/缺失为关）。
pub fn env_flag(value: Option<&str>) -> bool {
    value == Some("1")
}

/// 并行对照模式（HWDASH_PARALLEL=1）：与正式版同时运行逐键对比。
/// 单实例互斥/窗口类/激活消息/ETW 会话名加后缀、标题/托盘加
/// "对照版"标识；配置文件名加 -parallel 后缀与正式版隔离
/// （见 config.rs）。无此变量时行为与正式版完全一致。
pub fn parallel_enabled() -> bool {
    env_flag(std::env::var("HWDASH_PARALLEL").ok().as_deref())
}

/// 窗口标题/托盘提示名（并行模式加"对照版"便于区分）。
/// 内核传感器（PawnIO）开关状态：设置里打开才启用并触发静默安装；
/// 未设置（None）时驱动已装默认开、未装默认关，不自动安装。
static KERNEL_SENSORS: std::sync::atomic::AtomicBool = std::sync::atomic::AtomicBool::new(false);

pub fn kernel_sensors_enabled() -> bool {
    KERNEL_SENSORS.load(std::sync::atomic::Ordering::SeqCst)
}

/// 应用设置开关：Some(true) 启用（驱动缺失时后台静默安装嵌入的
/// 官方安装器）；Some(false) 停用采集（不卸载驱动）；
/// None 按驱动存在性定默认。启动/预览/保存/取消时调用。
pub fn set_kernel_sensors(setting: Option<bool>) {
    let enabled = match setting {
        Some(v) => v,
        None => win::pawnio_driver_present(),
    };
    KERNEL_SENSORS.store(enabled, std::sync::atomic::Ordering::SeqCst);
    if enabled && setting == Some(true) {
        win::install_pawnio_if_missing();
    }
}

pub fn app_display_name() -> &'static str {
    if parallel_enabled() {
        "HWDash 对照版"
    } else {
        "HWDash"
    }
}

/// --diag-disks 诊断报告（用户主动运行才写 diag-disks.txt，
/// 不违反平时不写磁盘规范）。
pub fn diag_disks_report() -> String {
    win::diag_disks()
}

/// --diag 诊断报告：SuperIO 探测（DMI 字符串/芯片/读数）+ ETW
/// 帧会话状态，用户主动运行才写 diag.txt。
pub fn diag_report() -> String {
    let mut out = String::from("== board (SuperIO IT8696E) ==\n");
    out.push_str(&win::diag_board());
    out.push_str("\n== gpu (NVAPI) ==\n");
    out.push_str(&win::diag_gpu());
    out.push_str("\n== frames (ETW) ==\n");
    out.push_str(&crate::frames::diag_frames(parallel_enabled()));
    out.push_str("\n== cpu (self-test) ==\n");
    out.push_str(&diag_cpu());
    out.push_str("\n");
    out.push_str(&crate::memdiag::diag_memory());
    out
}

/// --diag CPU 自测段：本进程连采 20 轮（首轮预热不计），报单轮
/// 耗时 avg/p95/max 与进程 CPU 时间增量，复测优化前后可直接对比。
/// 采样节奏不变（500ms），单轮耗时即每轮 CPU 成本的近似上限
/// （含 NVML PCIe 驱动内观察窗等待）。
fn diag_cpu() -> String {
    let mut collector = Collector::new();
    let _ = collector.collect();
    let cpu0 = win::process_cpu_ms();
    let wall0 = Instant::now();
    let mut ticks: Vec<f64> = Vec::new();
    for _ in 0..20 {
        let t0 = Instant::now();
        let _ = collector.collect();
        ticks.push(t0.elapsed().as_secs_f64() * 1000.0);
    }
    let wall_ms = wall0.elapsed().as_secs_f64() * 1000.0;
    let cpu_ms = match (cpu0, win::process_cpu_ms()) {
        (Some(a), Some(b)) => Some(b.saturating_sub(a) as f64),
        _ => None,
    };
    ticks.sort_by(|a, b| a.partial_cmp(b).unwrap_or(std::cmp::Ordering::Equal));
    let avg = ticks.iter().sum::<f64>() / ticks.len() as f64;
    let p95 = ticks[(ticks.len() * 95 / 100).min(ticks.len() - 1)];
    let max = ticks[ticks.len() - 1];
    format!(
        "collect_ticks=20 avg_ms={avg:.2} p95_ms={p95:.2} max_ms={max:.2} wall_ms={wall_ms:.0} process_cpu_ms={cpu_ms:?} est_cpu_pct_one_core_at_2hz={:.2}\n",
        avg * 2.0 / 10.0
    )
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
/// F3：三位小数（电压）。
pub fn fmt_f3(v: f64) -> String {
    format!("{v:.3}")
}

/// 字节 → MiB（sidecar 内存/显存口径：GB×1024 取整，等价 MiB 取整）。
pub fn bytes_to_mib(bytes: u64) -> f64 {
    bytes as f64 / 1_048_576.0
}

/// 差分窗口（秒）：轮询暂停/睡眠恢复后 dt 过长，差分是长时平均而非
/// 当前速率；dt 过短则噪声放大。超窗返回 0，调用方只更新基线。
pub const RATE_DT_MIN_SECS: f64 = 0.05;
pub const RATE_DT_MAX_SECS: f64 = 5.0;

/// dt 是否在差分窗口内。
pub fn rate_dt_ok(dt_secs: f64) -> bool {
    (RATE_DT_MIN_SECS..=RATE_DT_MAX_SECS).contains(&dt_secs)
}

/// 计数器差分速率：(cur-prev)/dt 秒；计数器回绕/重置（cur<prev）或
/// dt 超出窗口（见 rate_dt_ok）返回 0。
pub fn counter_rate(prev: u64, cur: u64, dt_secs: f64) -> f64 {
    if !rate_dt_ok(dt_secs) || cur < prev {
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

/// 主 IP 选择：先按等级，再按 IP 字符串序（与 sidecar
/// OrderBy(rank).ThenBy(ip.ToString(), Ordinal) 一致——字符串序而非
/// 数值序，如 192.168.1.10 排在 192.168.1.2 前）。
pub fn pick_primary_ip(candidates: &[[u8; 4]]) -> Option<[u8; 4]> {
    candidates
        .iter()
        .min_by(|a, b| {
            ip_rank(**a).cmp(&ip_rank(**b)).then_with(|| {
                format!("{}.{}.{}.{}", a[0], a[1], a[2], a[3])
                    .cmp(&format!("{}.{}.{}.{}", b[0], b[1], b[2], b[3]))
            })
        })
        .copied()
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
// GPU 读数与格式化（第 2 阶段；口径对齐 sidecar GPU 段）
// ---------------------------------------------------------------------------

/// 一轮 GPU 读数。None = 该项读不到，按 sidecar 缺失口径填 "0"/"0.00"。
#[derive(Default, Clone)]
pub struct GpuReading {
    /// GPU 名称（无对应快照键，仅用于多卡选择/诊断）。
    #[allow(dead_code)]
    pub name: String,
    pub temp_c: Option<f64>,
    pub mem_temp_c: Option<f64>,
    pub util_pct: Option<f64>,
    /// 显存占用率 %（sidecar SVMEMUSAGE = used/total，非显存控制器负载）。
    pub vram_pct: Option<f64>,
    pub clock_mhz: Option<f64>,
    pub mem_clock_mhz: Option<f64>,
    /// 整卡功耗 W（NVML PowerUsage；NVML 缺失时 NVAPI Board 域回退）。
    pub power_w: Option<f64>,
    /// 核心功耗 W（NVAPI PowerTopology Gpu 域，与整卡是两个口径）。
    pub core_power_w: Option<f64>,
    /// PCIe 收/发 KB/s（NVML PcieThroughput）。
    pub pcie_rx_kbs: Option<f64>,
    pub pcie_tx_kbs: Option<f64>,
    /// 核心电压 V（NVAPI ClientVoltRailsGetStatus）。
    pub voltage_v: Option<f64>,
    pub fan1_rpm: Option<f64>,
    pub fan2_rpm: Option<f64>,
    pub vram_used_mib: Option<f64>,
    pub vram_free_mib: Option<f64>,
}

/// sidecar 规则：值 >0 才格式化，否则 "0"（PCIe 为 "0.00"）。
fn gpu_fmt(v: Option<f64>, f: fn(f64) -> String) -> String {
    match v {
        Some(x) if x > 0.0 => f(x),
        _ => "0".into(),
    }
}

/// GPU 15 键（键序与 sidecar 一致）。无 GPU 时 15 键全 "0"（sidecar
/// else 分支 TryAdd "0"，含 SPCIE1RX/TX）；有 GPU 但 PCIe 无数据/为 0
/// 时才是 "0.00"（F2 口径）。
pub fn gpu_values(r: Option<&GpuReading>) -> Vec<(&'static str, String)> {
    let g = |pick: fn(&GpuReading) -> Option<f64>| r.and_then(pick);
    let pcie_fmt = |v: Option<f64>| match (r, v) {
        (None, _) => "0".into(),
        (_, Some(kbs)) if kbs > 0.0 => fmt_f2(kbs / 1024.0),
        _ => "0.00".into(),
    };
    vec![
        ("TGPU1", gpu_fmt(g(|r| r.temp_c), fmt_f0)),
        (
            "TGPU1MEM",
            gpu_fmt(g(|r| r.mem_temp_c).filter(|t| *t < 250.0), fmt_f0),
        ),
        ("SGPU1UTI", gpu_fmt(g(|r| r.util_pct), fmt_f1)),
        ("SVMEMUSAGE", gpu_fmt(g(|r| r.vram_pct), fmt_f1)),
        ("SGPU1CLK", gpu_fmt(g(|r| r.clock_mhz), fmt_f0)),
        ("SGPU1MEMCLK", gpu_fmt(g(|r| r.mem_clock_mhz), fmt_f0)),
        ("PGPU1", gpu_fmt(g(|r| r.power_w), fmt_f1)),
        ("PGPU1CORE", gpu_fmt(g(|r| r.core_power_w), fmt_f1)),
        ("SPCIE1RX", pcie_fmt(g(|r| r.pcie_rx_kbs))),
        ("SPCIE1TX", pcie_fmt(g(|r| r.pcie_tx_kbs))),
        ("VGPU1", gpu_fmt(g(|r| r.voltage_v), fmt_f3)),
        ("DGPU1", gpu_fmt(g(|r| r.fan1_rpm), fmt_f0)),
        ("DGPU1GPU2", gpu_fmt(g(|r| r.fan2_rpm), fmt_f0)),
        // 显存 MB：sidecar Math.Round 为银行家舍入（ToEven），
        // 不能用 f64::round（半值远离零）。
        (
            "SUSEDVMEM",
            gpu_fmt(g(|r| r.vram_used_mib).map(|m| m.round_ties_even()), fmt_f0),
        ),
        (
            "SFREEVEM",
            gpu_fmt(g(|r| r.vram_free_mib).map(|m| m.round_ties_even()), fmt_f0),
        ),
    ]
}

/// NVAPI 结构体版本字段：(version<<16)|size（LACT/LHM 同款事实）。
pub fn nvapi_version(size: usize, version: u32) -> u32 {
    (version << 16) | size as u32
}

/// VoltRails 电压：偏移 0x28 低 32 位 µV + 0x2C 高 32 位 → V。
pub fn volt_rails_volts(low_uv: u32, high_uv: u32) -> Option<f64> {
    let uv = ((high_uv as u64) << 32) | low_uv as u64;
    (uv > 0 && uv < 3_000_000).then(|| uv as f64 / 1_000_000.0)
}

/// PowerTopology 双域解析：返回 (Board 域 W, Gpu 域 W)。
/// PGPU1CORE 取 Gpu 域；Board 域实测明显低于 NVML 整卡功耗
/// （17.7W vs 30W+），只作 NVML 缺失时 PGPU1 回退。域枚举
/// Gpu=0/Board=1（LHM 接口事实）。
pub fn power_topology_watts(words: &[u32]) -> (Option<f64>, Option<f64>) {
    let count = words.get(1).copied().unwrap_or(0).min(4) as usize;
    let (mut board, mut gpu) = (None, None);
    for i in 0..count {
        let base = 2 + i * 4;
        let (Some(&domain), Some(&mw)) = (words.get(base), words.get(base + 2)) else {
            continue;
        };
        if mw == 0 || mw > 2_000_000 {
            continue;
        }
        match domain {
            0 => gpu = Some(mw as f64 / 1000.0),
            1 => board = Some(mw as f64 / 1000.0),
            _ => {}
        }
    }
    (board, gpu)
}

/// ThermalSettings 解析：words[1]=count，每传感器 5 word
/// (controller,min,max,current,target)；取 target=Gpu(1) 的当前温度。
/// 无 Gpu target 时取第一个有效传感器（LHM 同口径近似）。
pub fn thermal_settings_core_temp(words: &[u32]) -> Option<f64> {
    let count = words.get(1).copied().unwrap_or(0).min(3) as usize;
    let mut first = None;
    for i in 0..count {
        let base = 2 + i * 5;
        let (Some(&current), Some(&target)) = (words.get(base + 3), words.get(base + 4)) else {
            continue;
        };
        if !(1..250).contains(&current) {
            continue;
        }
        if target == 1 {
            return Some(current as f64);
        }
        first = first.or(Some(current as f64));
    }
    first
}

/// AllClockFrequencies 解析：words[0]=version,[1]=reserved，每域
/// 2 word (isPresent 位0, frequency kHz)；域 Graphics=0/Memory=4。
pub fn clock_domain_mhz(words: &[u32], domain: usize) -> Option<f64> {
    let base = 2 + domain * 2;
    let present = words.get(base)?;
    let khz = *words.get(base + 1)?;
    (present & 1 != 0 && khz > 0).then(|| khz as f64 / 1000.0)
}

/// DynamicPstatesInfoEx 解析：words[1]=flags，每域 2 word
/// (isPresent, percentage)；域 Gpu=0。
pub fn dynamic_pstate_util(words: &[u32], domain: usize) -> Option<f64> {
    let base = 2 + domain * 2;
    let present = words.get(base)?;
    let pct = *words.get(base + 1)?;
    (*present != 0 && pct <= 100).then_some(pct as f64)
}

/// GetUsages 解析（旧驱动回退）：每域 4 word (isPresent, percentage,
/// reserved, reserved)；域 Gpu=0。
pub fn usages_util(words: &[u32], domain: usize) -> Option<f64> {
    let base = 2 + domain * 4;
    let present = words.get(base)?;
    let pct = *words.get(base + 1)?;
    (*present != 0 && pct <= 100).then_some(pct as f64)
}

/// ClientFanCoolersGetStatus 解析：words[1]=count，其后 8 word
/// reserved，每项 13 word (coolerId, currentRpm, minLevel, maxLevel,
/// currentLevel, reserved[8])；返回前两个风扇 RPM（停转 0 保留，
/// 与 NVML 口径一致由格式化层显示 "0"）。
pub fn fan_coolers_rpm(words: &[u32]) -> (Option<f64>, Option<f64>) {
    let count = words.get(1).copied().unwrap_or(0).min(32) as usize;
    let rpm = |i: usize| {
        if i >= count {
            return None;
        }
        words
            .get(10 + i * 13 + 1)
            .copied()
            .filter(|v| *v < 20_000)
            .map(|v| v as f64)
    };
    (rpm(0), rpm(1))
}

/// MemoryInfoEx 解析：u64 数组 [version|pad, dedicated, available,
/// system, shared, currentAvailable, ...]，单位字节（LHM 事实）。
/// 返回 (已用 MiB, 空闲 MiB, 占用率%)，已用=总量-当前可用。
pub fn memory_info_ex(words: &[u64]) -> Option<(f64, f64, f64)> {
    let total = *words.get(1)?;
    let free = *words.get(5)?;
    if total == 0 || free > total {
        return None;
    }
    let used = total - free;
    Some((
        bytes_to_mib(used),
        bytes_to_mib(free),
        (used as f64 / total as f64 * 100.0).clamp(0.0, 100.0),
    ))
}

/// NVAPI 热传感器数组（Q8.8，/256 = °C）→ TGPU1MEM 口径，与 sidecar
/// 优先级一致：Hot Spot 优先，其次 Memory Junction。索引按代际
/// （LHM 实测事实）：Blackwell 无 Hot Spot（恒 0）、显存结温在 [2]；
/// RTX 40 显存结温 [7]；更早 [9]；Hot Spot 均在 [1]。
pub fn thermal_sensors_mem_temp(name: &str, temps: &[i32]) -> Option<f64> {
    let at = |i: usize| {
        temps
            .get(i)
            .map(|v| *v as f64 / 256.0)
            .filter(|t| (1.0..250.0).contains(t))
    };
    let blackwell = name.contains("RTX 50") || name.contains("Blackwell");
    if blackwell {
        return at(2);
    }
    let junction = if name.contains("RTX 40") { 7 } else { 9 };
    at(1).or_else(|| at(junction))
}

/// NVMe SMART/Health 日志（512B）复合温度：偏移 1 的 u16 Kelvin。
pub fn nvme_health_temp_c(data: &[u8]) -> Option<f64> {
    let page = data.get(..512)?;
    if page.iter().all(|b| *b == 0) || page.iter().all(|b| *b == 0xff) {
        return None;
    }
    let kelvin = u16::from_le_bytes([page[1], page[2]]);
    if kelvin == 0 || kelvin == u16::MAX {
        return None;
    }
    valid_range(kelvin as f64 - 273.15, 1.0, 120.0)
}

/// ATA SMART 属性扇区（512B）→ 温度 °C：属性 194（Temperature_Celsius）
/// 优先，其次 190（Airflow_Temperature_Cel），取 raw 首字节。
pub fn ata_smart_temp_c(data: &[u8]) -> Option<f64> {
    let sector = data.get(..512)?;
    // SMART READ DATA 扇区校验和：512 字节和 ≡ 0 (mod 256)，末字节
    // 为校验字节。校验不过说明不是完整 SMART 扇区（桥/驱动回填
    // 垃圾），不解析。
    if sector.iter().fold(0u8, |acc, b| acc.wrapping_add(*b)) != 0 {
        return None;
    }
    let mut fallback = None;
    for i in 0..30 {
        let off = 2 + i * 12;
        let Some(entry) = sector.get(off..off + 12) else {
            break;
        };
        let raw = entry[5] as f64;
        if !(1.0..=120.0).contains(&raw) {
            continue;
        }
        match entry[0] {
            194 => return Some(raw),
            190 => fallback = fallback.or(Some(raw)),
            _ => {}
        }
    }
    fallback
}

/// SMART 属性扇区 194/190 raw 首字节（诊断用，不做范围过滤）。
pub fn ata_smart_raw(data: &[u8]) -> (Option<u8>, Option<u8>) {
    let (mut a, mut b) = (None, None);
    if let Some(sector) = data.get(..512) {
        for i in 0..30 {
            let off = 2 + i * 12;
            if let Some(e) = sector.get(off..off + 12) {
                match e[0] {
                    194 => a = Some(e[5]),
                    190 => b = Some(e[5]),
                    _ => {}
                }
            }
        }
    }
    (a, b)
}

/// DDR5 SPD5118 温度：MR49/MR50，11 位有符号、0.25°C 步进
/// （JESD300-5 事实，参考 Argus/LHM 解码口径）。
pub fn spd5118_temp_c(lsb: u8, msb: u8) -> Option<f64> {
    if lsb == 0xff && msb == 0xff {
        return None;
    }
    let word = u16::from_le_bytes([lsb, msb]);
    if word & 0xe003 != 0 {
        return None;
    }
    let quarters = ((word as i16) << 3) >> 5;
    valid_range(quarters as f64 * 0.25, -40.0, 150.0)
}

/// DDR4 TSOD（JC42.4）温度寄存器（大端逻辑值）→ °C，0.0625°C 步进，
/// 高 3 位为 trip 标志。
pub fn tsod_temp_c(register: u16) -> Option<f64> {
    if register == 0xffff {
        return None;
    }
    let raw = ((register as i16) << 3) >> 3;
    valid_range(raw as f64 * 0.0625, -40.0, 150.0)
}

// ---------------------------------------------------------------------------
// CPU 读数与换算（第 3 阶段；寄存器事实参考 AMD OSRR/k10temp/LHM/Argus）
// ---------------------------------------------------------------------------

/// 一轮 CPU 读数（PawnIO）。None = 读不到，按 sidecar 缺失口径填。
#[derive(Default, Clone)]
pub struct CpuReading {
    pub temp_c: Option<f64>,
    pub voltage_v: Option<f64>,
    pub power_w: Option<f64>,
    /// 最高请求频率 MHz（MSR 0xc0010293 逐核取最大，对齐 sidecar SCPUCLK）。
    pub clock_mhz: Option<f64>,
    /// 最高有效频率 MHz（APERF 差分逐逻辑核取最大，对齐 SCPUCLKEFF）。
    pub effective_mhz: Option<f64>,
}

fn valid_range(v: f64, low: f64, high: f64) -> Option<f64> {
    (v.is_finite() && (low..=high).contains(&v)).then_some(v)
}

/// SMN Tctl 寄存器（0x59800）→ °C。Zen 无 Tctl 偏移（偏移仅老 X 型号），
/// 与 LHM "Core (Tctl/Tdie)" 同口径；bit19/range 位表示 -49°C 偏移档。
pub fn amd_tctl_c(raw: u32) -> Option<f64> {
    if raw == 0 || raw == u32::MAX {
        return None;
    }
    let offset = if raw & (1 << 19) != 0 || raw & 0x3_0000 == 0x3_0000 {
        49.0
    } else {
        0.0
    };
    valid_range((raw >> 21) as f64 * 0.125 - offset, -20.0, 150.0)
}

/// AMD 能量单位：MSR 0xc0010299 的 ESU 字段（bits 12:8）→ 焦耳/计数。
pub fn amd_energy_unit(unit_msr: u64) -> f64 {
    let exponent = ((unit_msr >> 8) & 31) as u32;
    1.0 / (1u64 << exponent) as f64
}

/// 封装能量计数器（32 位回绕）差分 → W。间隔异常（睡眠/太短）返回 None。
pub fn energy_watts(prev: u32, cur: u32, dt_secs: f64, unit_j: f64) -> Option<f64> {
    if !(0.05..=120.0).contains(&dt_secs) || unit_j <= 0.0 {
        return None;
    }
    valid_range(
        cur.wrapping_sub(prev) as f64 * unit_j / dt_secs,
        0.0,
        2000.0,
    )
}

/// APERF 差分 → 有效频率 MHz（APERF 以实际周期计数，差分/秒即 Hz）。
pub fn aperf_mhz(prev: u64, cur: u64, dt_secs: f64) -> Option<f64> {
    if !(0.05..=120.0).contains(&dt_secs) || cur < prev {
        return None;
    }
    valid_range((cur - prev) as f64 / dt_secs / 1e6, 0.0, 12000.0)
}

/// AMD 请求频率：MSR 0xc0010293（CurCpuPstateStatus）倍频 × 总线频率。
/// Zen 5（family 0x1a）为 12 位 FID×0.05；Zen 1-4 为 FID/DID 公式。
pub fn amd_clock_mhz(family: u32, status: u64, bus_mhz: f64) -> Option<f64> {
    let ratio = if family == 0x1a {
        (status & 0xfff) as f64 * 0.05
    } else {
        let divisor = (status >> 8) & 0x3f;
        if divisor == 0 {
            return None;
        }
        2.0 * (status & 0xff) as f64 / divisor as f64
    };
    valid_range(ratio * bus_mhz, 100.0, 12000.0)
}

/// 已知 SMU PM 表版本 → 表字节数（精确匹配，未知版本不读表）。
/// 布局事实源：LHM/RyzenAdj/Argus 实测表（寄存器事实，非代码）。
pub fn smu_table_bytes(version: u32) -> Option<usize> {
    match version {
        0x0062_1202 => Some(2452), // Zen 5 双 CCD（SVI3 块已验证）
        0x0062_0205 => Some(2452), // Zen 5 双 CCD
        0x0062_0105 => Some(1828), // Zen 5 单 CCD（9800X3D）
        0x0054_0104 => Some(1704), // Zen 4 单 CCD
        _ => None,
    }
}

/// SMU PM 表 → 核心电压 V。表为 f32 数组。
/// - SVI3 块已验证的版本：rail0 实测电压（块偏移+4 字节）。
/// - Zen 5 单/双 CCD（0x620105/0x620205）：SVI3 块未确立，改用每核
///   电压通道均值（熔断通道为 0 被过滤；有效通道不足半数视为不可信）。
/// 未知版本返回 None，绝不套相邻布局。
pub fn smu_core_voltage(version: u32, table: &[f32]) -> Option<f64> {
    let at = |byte_off: usize| -> Option<f64> {
        table
            .get(byte_off / 4)
            .and_then(|v| valid_range(*v as f64, 0.1, 2.5))
    };
    match version {
        0x0062_1202 => at(192 + 4),
        0x0054_0104 => at(184 + 4),
        0x0062_0105 => lane_average(table, 309, 8),
        0x0062_0205 => lane_average(table, 317, 16),
        _ => None,
    }
}

fn lane_average(table: &[f32], base: usize, lanes: usize) -> Option<f64> {
    let volts: Vec<f64> = (0..lanes)
        .filter_map(|i| table.get(base + i))
        .filter_map(|v| valid_range(*v as f64, 0.1, 2.0))
        .collect();
    if volts.len() * 2 < lanes {
        return None;
    }
    valid_range(volts.iter().sum::<f64>() / volts.len() as f64, 0.1, 2.0)
}

// ---------------------------------------------------------------------------
// 主板读数与换算（第 4 阶段；IT8696E，寄存器/分压事实参考 LHM IT87XX 与
// Gigabyte X870 AORUS ELITE WIFI7 板级配置，通道编号与 sidecar 已验证
// 布局一致：Voltage#1=Vcore、Temperature#2=PCH、Temperature#5=VRM、
// Fan#1=CPU 风扇、Fan#2=System Fan #1）
// ---------------------------------------------------------------------------

/// 一轮主板读数。None = 读不到，按 sidecar 缺失口径填 "--"。
#[derive(Default, Clone)]
pub struct BoardReading {
    pub vcore_v: Option<f64>,
    pub chip_c: Option<f64>,
    pub vrm_c: Option<f64>,
    pub cpu_fan_rpm: Option<f64>,
    pub chassis_fan_rpm: Option<f64>,
    /// 全部电压通道 V（contracts 无主板电压键，仅内部校准/扩展用）：
    /// Vcore/+3.3V/+12V/+5V/CPU NB-SoC/CPU Misc/CPU VDDIO/DRAM VDD/DRAM VDDQ。
    #[allow(dead_code)]
    pub voltages: [Option<f64>; 9],
}

/// IT8696E 电压增益 0.012 V/LSB；板级分压 Voltage = value + value*Ri/Rf
/// （Vf=0）。Ri/Rf 为技嘉 X870 板级系数（LHM 板级配置事实）。
pub fn ite_voltage(raw: u8, ri: f64, rf: f64) -> Option<f64> {
    if raw == 0 || rf == 0.0 {
        return None;
    }
    let value = raw as f64 * 0.012;
    valid_range(value + value * ri / rf, 0.01, 20.0)
}

/// X870 AORUS ELITE WIFI7 电压通道 (Ri, Rf)，索引 0..8。
pub const IT8696E_X870_DIVIDERS: [(f64, f64); 9] = [
    (0.0, 1.0),   // Vcore
    (6.49, 10.0), // +3.3V
    (5.0, 1.0),   // +12V
    (1.5, 1.0),   // +5V
    (0.0, 1.0),   // CPU NB/SoC
    (0.0, 1.0),   // CPU Misc
    (0.0, 1.0),   // CPU VDDIO
    (0.0, 1.0),   // DRAM VDD
    (0.0, 1.0),   // DRAM VDDQ
];

/// IT87xx 温度寄存器：有符号 °C，0/127 为无效（LHM 同口径）。
pub fn ite_temperature(raw: u8) -> Option<f64> {
    let value = raw as i8 as f64;
    (value > 0.0 && value < 127.0).then_some(value)
}

/// IT87xx 16 位风扇计数 → RPM：1.35e6/(count*2)；0xffff=停转(0)，
/// ≤0x3f 为噪声/未接（LHM/Argus 同口径）。
pub fn ite_fan_rpm(count: u16) -> Option<f64> {
    match count {
        0xffff => Some(0.0),
        0..=0x3f => None,
        _ => valid_range(1_350_000.0 / (count as f64 * 2.0), 0.0, 20_000.0),
    }
}

/// PawnIO 函数名白名单：现用入口全集。PawnModule::call 只允许这些
/// 只读/选择类入口，白名单外一律拒绝（防误调用写类入口）。
pub const PAWN_FUNCTIONS: &[&[u8]] = &[
    b"ioctl_find_bars",
    b"ioctl_identity",
    b"ioctl_piix4_port_sel",
    b"ioctl_pio_inb",
    b"ioctl_pio_outb",
    b"ioctl_read_msr",
    b"ioctl_read_pm_table",
    b"ioctl_read_smn",
    b"ioctl_resolve_pm_table",
    b"ioctl_select_slot",
    b"ioctl_smbus_xfer",
    b"ioctl_superio_inb",
    b"ioctl_superio_inw",
    b"ioctl_superio_outb",
    b"ioctl_update_pm_table",
];

pub fn pawn_function_allowed(function: &[u8]) -> bool {
    PAWN_FUNCTIONS.contains(&function)
}

/// DMI 主板型号是否像已验证通道语义的 X870(E) AORUS ELITE 系列。
/// 仅供 --diag 报告参考，**不作门槛**：通道语义放行只看
/// SuperIO 芯片 ID 确认为 IT8696E（对照版无门槛时实机正常；
/// DMI 字符串与写死型号稍有出入——如 X870E 后缀——就会误杀
/// CHIP/VRM/FAN）。匹配宽松：去非字母数字后子串判定。
pub fn dmi_board_matches(product: &str) -> bool {
    let norm: String = product
        .chars()
        .filter(|c| c.is_ascii_alphanumeric())
        .map(|c| c.to_ascii_uppercase())
        .collect();
    norm.contains("X870AORUSELITE") || norm.contains("X870EAORUSELITE")
}

/// 硬盘温度读取路径（按盘缓存成功路径，手动刷新时优先复用）。
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
#[cfg_attr(not(windows), allow(dead_code))]
pub enum DiskTempPath {
    /// StorageDeviceTemperatureProperty 属性查询。
    Property,
    /// NVMe SMART/Health 日志。
    NvmeHealth,
    /// IOCTL_STORAGE_PREDICT_FAILURE。
    PredictFailure,
    /// ATA pass-through EX。
    AtaPassThrough,
    /// SMART_RCV_DRIVE_DATA。
    SmartRcv,
    /// SAT 16（SCSI pass-through ATA CDB）。
    Sat16,
    /// SAT 12。
    Sat12,
}

/// 该总线是否允许发 ATA pass-through 类命令（ATA/SAT/SMART_RCV）。
/// 未知(0)/USB(7) 不发——桥芯片对 ATA 命令反应不可控；只走标准
/// 存储 IOCTL（属性查询/PREDICT_FAILURE）。NVMe(17) 走健康日志。
pub fn bus_allows_ata_passthrough(bus: u32) -> bool {
    // 1=SCSI 2=ATAPI 3=ATA 8=RAID 10=SAS 11=SATA
    matches!(bus, 1 | 2 | 3 | 8 | 10 | 11)
}

// ---------------------------------------------------------------------------
// 采集器状态（差分基线；轮询线程独占）
// ---------------------------------------------------------------------------

/// 硬盘温度缓存项：值（None=失败负缓存）+ 成功路径 + 刷新时刻。
struct DiskTempCache {
    temp_c: Option<f64>,
    path: Option<DiskTempPath>,
    at: Instant,
}

#[derive(Default)]
pub struct Collector {
    /// 上一轮每逻辑处理器 (idle, kernel, user) 100ns 计数 + 时刻。
    prev_cpu: Vec<(u64, u64, u64)>,
    prev_cpu_at: Option<Instant>,
    /// 上一轮网卡累计字节：InterfaceIndex → (in, out, 时刻)。
    prev_nic: HashMap<u32, (u64, u64, Instant)>,
    /// 上一轮硬盘累计字节：物理磁盘号 → (read, write, 时刻)。
    prev_disk: HashMap<u32, (u64, u64, Instant)>,
    /// 盘符映射缓存（物理磁盘号 → "C:"）。只在启动首采与双击
    /// 手动刷新时查，平时不碰卷/物理盘（保护老 SATA/机械盘）。
    disk_letters: Option<HashMap<u32, String>>,
    /// 硬盘温度缓存（物理磁盘号 → 项）：机械盘启动读一次、之后
    /// 仅双击存储卡片刷新（绝不周期发 SMART 激活/阻止休眠）；
    /// SSD/NVMe 周期刷新（5s，旧版口径）。
    disk_temps: HashMap<u32, DiskTempCache>,
    /// 硬盘静态信息（枚举/型号/盘符/温度）是否已首读。
    disks_loaded: bool,
    /// 双击请求的一次硬盘刷新，下一轮 collect 消费。
    disk_refresh_pending: bool,
    /// 机械盘冻结速率（物理磁盘号 → (读, 写) MB/s）：只在启动/
    /// 双击时更新，平时不发 perf IOCTL（旧版 HDD 永不自动读）。
    disk_frozen_rate: HashMap<u32, (f64, f64)>,
    /// GPU 数据源（NVAPI，懒加载；加载失败/核心全失败退避重试）。
    gpu: Option<win::GpuSource>,
    gpu_attempt: Option<Instant>,
    gpu_retry_after: std::time::Duration,
    /// CPU 数据源（PawnIO，懒加载；失败 30s 后重试）。
    cpu: Option<win::CpuSource>,
    cpu_attempt: Option<Instant>,
    /// 主板数据源（PawnIO LpcIO/IT8696E，懒加载；失败退避重试，
    /// 非目标芯片拉长到 5 分钟）。
    board: Option<win::BoardSource>,
    board_attempt: Option<Instant>,
    board_retry_after: std::time::Duration,
    /// 内存条温度数据源（SMBus SPD5118/TSOD，懒加载；失败 30s 后重试）。
    dimm: Option<win::DimmSource>,
    dimm_attempt: Option<Instant>,
    /// 上次实际 SMBus 读取时刻（读取降频 2s，缓存沿用）。
    dimm_read_at: Option<Instant>,
    /// 每槽位上次成功温度 + 时刻（定长占位不左移；10s 过期）。
    dimm_last: Vec<Option<f64>>,
    dimm_last_at: Vec<Option<Instant>>,
    /// PawnIO 状态灯三路证据（CPU/主板/DIMM 取或，不互相覆盖）：
    /// CPU 路 Some(true)=已装、Some(false)=缺失、None=未知；
    /// 主板/DIMM 路 true=已装（失败原因不明，不作缺失证据）。
    pawnio_cpu: Option<bool>,
    pawnio_board: bool,
    pawnio_dimm: bool,
    /// 帧指标 ETW 数据源（替代 PresentMon，懒启动；Drop 停会话）。
    frames: Option<crate::frames::FrameSource>,
}

impl Collector {
    pub fn new() -> Self {
        Self {
            gpu_retry_after: std::time::Duration::from_secs(30),
            board_retry_after: std::time::Duration::from_secs(30),
            ..Self::default()
        }
    }

    /// PawnIO 状态灯：任一路证明已装即 "installed"；无已装证据且
    /// CPU 路明确缺失才 "missing"；其余 "unknown"。
    fn pawnio_status(&self) -> &'static str {
        if !kernel_sensors_enabled() {
            "disabled"
        } else if self.pawnio_cpu == Some(true) || self.pawnio_board || self.pawnio_dimm {
            "installed"
        } else if self.pawnio_cpu == Some(false) {
            "missing"
        } else {
            "unknown"
        }
    }

    /// 双击存储卡片：下一轮 collect 强制重读硬盘静态信息与温度。
    pub fn request_disk_refresh(&mut self) {
        self.disk_refresh_pending = true;
    }

    /// 采一轮快照。任何子项失败只让对应键缺失/回退，绝不整体报错。
    pub fn collect(&mut self) -> HardwareSnapshot {
        let mut v: Vec<(String, String)> = Vec::with_capacity(80);
        let mut push = |k: &str, val: String| v.push((k.to_string(), val));

        // ---- 主板 SuperIO 先读：Vcore 在位时 CPU 路不必再读 SMU
        // 电压表（VCPU 口径本就是 SuperIO 优先，SMU 仅回退）----
        let board = self.board_reading();
        let need_smu_voltage = !matches!(
            board.as_ref().and_then(|r| r.vcore_v),
            Some(v) if v > 0.0
        );
        // ---- CPU（PawnIO：温度/电压/功耗/请求与有效频率）----
        let cpu = self.cpu_reading(need_smu_voltage);
        let bpick = |f: fn(&BoardReading) -> Option<f64>| board.as_ref().and_then(f);
        let pick = |f: fn(&CpuReading) -> Option<f64>| cpu.as_ref().and_then(f);
        push(
            "TCPU",
            pick(|r| r.temp_c).map(fmt_f0).unwrap_or_else(|| "0".into()),
        );
        let need_win_clock = !matches!(
            cpu.as_ref().and_then(|r| r.clock_mhz),
            Some(v) if v > 0.0
        ) || !matches!(
            cpu.as_ref().and_then(|r| r.effective_mhz),
            Some(v) if v > 0.0
        );
        let (cpu_load, cpu_clk) = self.cpu_load_and_clock(need_win_clock);
        // 无数据（首轮/超窗/读不到）填 "0"，与 sidecar 缺失口径一致；
        // 有数据时哪怕为 0 也按 F1 格式化。
        push(
            "SCPUUTI",
            cpu_load
                .map(|(uti, _)| fmt_f1(uti))
                .unwrap_or_else(|| "0".into()),
        );
        push(
            "SCPUMAX",
            cpu_load
                .map(|(_, max)| fmt_f1(max))
                .unwrap_or_else(|| "0".into()),
        );
        // 请求频率优先 PawnIO 逐核最大；无驱动时回退 Windows 当前频率。
        push(
            "SCPUCLK",
            fmt_f0(
                pick(|r| r.clock_mhz)
                    .filter(|v| *v > 0.0)
                    .unwrap_or(cpu_clk),
            ),
        );
        push(
            "SCPUCLKEFF",
            fmt_f0(
                pick(|r| r.effective_mhz)
                    .filter(|v| *v > 0.0)
                    .unwrap_or(cpu_clk),
            ),
        );
        // VCPU 口径与 sidecar 一致：SuperIO Vcore 优先，SMU 电压回退。
        push(
            "VCPU",
            bpick(|r| r.vcore_v)
                .filter(|v| *v > 0.0)
                .or_else(|| pick(|r| r.voltage_v))
                .map(fmt_f3)
                .unwrap_or_else(|| "--".into()),
        );
        push(
            "PCPUPKG",
            pick(|r| r.power_w)
                .map(fmt_f1)
                .unwrap_or_else(|| "0".into()),
        );

        // 主板键：sidecar 规则值 >0 才格式化（停转风扇 0 显示 "--"）。
        let board_fmt = |v: Option<f64>| {
            v.filter(|x| *x > 0.0)
                .map(fmt_f0)
                .unwrap_or_else(|| "--".into())
        };
        push("TCHIP", board_fmt(bpick(|r| r.chip_c)));
        push("TVRM", board_fmt(bpick(|r| r.vrm_c)));
        push("FCPU", board_fmt(bpick(|r| r.cpu_fan_rpm)));
        push("FCHA1", board_fmt(bpick(|r| r.chassis_fan_rpm)));

        // ---- GPU（NVAPI 全量；无 NVIDIA 卡时全 "0"）----
        let gpu = self.gpu_reading();
        for (k, val) in gpu_values(gpu.as_ref()) {
            push(k, val);
        }

        // ---- 内存 ----
        let (used_mb, free_mb) = memory_mb();
        push("SUSEDMEM", fmt_f0(used_mb));
        push("SFREEMEM", fmt_f0(free_mb));
        let dimm = self.dimm_temps();
        for i in 1..=4 {
            push(
                &format!("TDIMM{i}"),
                dimm.get(i - 1)
                    .copied()
                    .flatten()
                    .filter(|t| *t > 0.0)
                    .map(fmt_f1)
                    .unwrap_or_default(),
            );
        }

        // ---- uptime / IP ----
        push("SUPTIME", format_uptime(uptime_secs()));
        push("SPRIIPADDR", primary_ip());

        // ---- 帧指标（ETW 替代 PresentMon；无帧回落 "0"，sidecar 口径）----
        if self.frames.is_none() {
            self.frames = Some(crate::frames::FrameSource::new(parallel_enabled()));
        }
        let frame_values = self
            .frames
            .as_mut()
            .map(|f| f.query())
            .unwrap_or_else(crate::frames::FrameValues::zero);
        for (k, val) in frame_values.pairs() {
            push(k, val);
        }

        // ---- 硬盘 / 网卡（动态键）----
        let disks = self.disks(); // 内部按首读/双击决定是否真读盘
        let nics = self.nics();
        drop(push);
        v.extend(disks);
        v.extend(nics);
        let mut push = |k: &str, val: String| v.push((k.to_string(), val));

        // ---- 状态灯 ----
        push("__admin", if is_admin() { "true" } else { "false" }.into());
        push("__pawnio_status", self.pawnio_status().into());

        HardwareSnapshot {
            values: v,
            fetched_at_ms: now_ms(),
        }
    }

    fn cpu_reading(&mut self, need_voltage: bool) -> Option<CpuReading> {
        if self.cpu.is_none()
            && self
                .cpu_attempt
                .is_none_or(|at| at.elapsed() >= std::time::Duration::from_secs(30))
        {
            self.cpu_attempt = Some(Instant::now());
            let (source, status) = win::CpuSource::load();
            self.cpu = source;
            self.pawnio_cpu = match status {
                "installed" => Some(true),
                "missing" => Some(false),
                _ => None,
            };
        }
        self.cpu.as_mut().and_then(|c| c.read(need_voltage))
    }

    fn board_reading(&mut self) -> Option<BoardReading> {
        // 放行只看芯片 ID：BoardSource::load 探测确认 IT8696E
        // 才建数据源，未知芯片不读。DMI 型号不作门槛（见
        // dmi_board_matches 注释，审查阶段的硬门槛误杀过实机）。
        if self.board.is_none()
            && self
                .board_attempt
                .is_none_or(|at| at.elapsed() >= self.board_retry_after)
        {
            self.board_attempt = Some(Instant::now());
            let (source, non_target) = win::BoardSource::load();
            self.board = source;
            // 非目标芯片（在位但不是 IT8696E）短时间内不会变，
            // 退避拉长到 5 分钟，避免每 30s 反复解锁探测。
            self.board_retry_after =
                std::time::Duration::from_secs(if non_target { 300 } else { 30 });
            if self.board.is_some() {
                self.pawnio_board = true;
            }
        }
        self.board.as_mut().and_then(|b| b.read())
    }

    fn dimm_temps(&mut self) -> Vec<Option<f64>> {
        if self.dimm.is_none()
            && self
                .dimm_attempt
                .is_none_or(|at| at.elapsed() >= std::time::Duration::from_secs(30))
        {
            self.dimm_attempt = Some(Instant::now());
            self.dimm = win::DimmSource::load();
            if self.dimm.is_some() {
                self.pawnio_dimm = true;
                // 新数据源槽位布局可能不同，旧缓存作废。
                self.dimm_last.clear();
                self.dimm_last_at.clear();
                self.dimm_read_at = None;
            }
        }
        // SMBus 读取降频到 2s 一次，间隔内沿用缓存。
        let due = self
            .dimm_read_at
            .is_none_or(|at| at.elapsed() >= std::time::Duration::from_secs(2));
        if due {
            if let Some(d) = self.dimm.as_mut() {
                self.dimm_read_at = Some(Instant::now());
                let temps = d.read();
                if !temps.is_empty() {
                    // 定长槽位占位：逐槽更新，失败槽保留旧值（10s 过期）。
                    if self.dimm_last.len() != temps.len() {
                        self.dimm_last = vec![None; temps.len()];
                        self.dimm_last_at = vec![None; temps.len()];
                    }
                    let now = Instant::now();
                    for (i, t) in temps.iter().enumerate() {
                        if t.is_some() {
                            self.dimm_last[i] = *t;
                            self.dimm_last_at[i] = Some(now);
                        }
                    }
                }
            }
        }
        // 10s 未成功更新的槽位过期为空，不无限沿用旧温度。
        self.dimm_last
            .iter()
            .zip(self.dimm_last_at.iter())
            .map(|(t, at)| {
                at.filter(|at| at.elapsed() < std::time::Duration::from_secs(10))
                    .and(*t)
            })
            .collect()
    }

    fn gpu_reading(&mut self) -> Option<GpuReading> {
        if self.gpu.is_none()
            && self
                .gpu_attempt
                .is_none_or(|at| at.elapsed() >= self.gpu_retry_after)
        {
            self.gpu_attempt = Some(Instant::now());
            self.gpu = win::GpuSource::load();
            // 加载失败（无 NVIDIA 卡/驱动未就绪）30s 后重试，
            // 不每轮重载 DLL 枚举。
            self.gpu_retry_after = std::time::Duration::from_secs(30);
        }
        let reading = self.gpu.as_mut().and_then(|g| g.read());
        if reading.is_none() && self.gpu.is_some() {
            // 核心项全失败（驱动重置/GPU 丢失）：丢弃数据源，
            // 5s 退避后重新加载枚举，不每轮重载。
            self.gpu = None;
            self.gpu_attempt = Some(Instant::now());
            self.gpu_retry_after = std::time::Duration::from_secs(5);
        }
        reading
    }

    /// CPU 负载 (总, 单核最高) + Windows 当前频率。首轮/计数器变化/
    /// dt 超窗（暂停恢复的长时平均）返回 None 负载，只更新基线。
    fn cpu_load_and_clock(&mut self, need_clock: bool) -> (Option<(f64, f64)>, f64) {
        let cur = cpu_times();
        // Windows 频率仅作 PawnIO 缺失回退，在位时不调 CallNtPowerInformation。
        let clock = if need_clock { cpu_clock_mhz() } else { 0.0 };
        let now = Instant::now();
        let dt_ok = self
            .prev_cpu_at
            .is_some_and(|at| rate_dt_ok(now.duration_since(at).as_secs_f64()));
        if cur.is_empty() || self.prev_cpu.len() != cur.len() || !dt_ok {
            self.prev_cpu = cur;
            self.prev_cpu_at = Some(now);
            return (None, clock);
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
        self.prev_cpu_at = Some(now);
        if total_all == 0 {
            return (None, clock);
        }
        (
            Some((cpu_usage_percent(total_idle, total_all), max_uti)),
            clock,
        )
    }

    fn nics(&mut self) -> Vec<(String, String)> {
        let mut rows = nic_rows();
        rows.sort_by(|a, b| a.name.cmp(&b.name));
        let now = Instant::now();
        // 基线只保留当前网卡集合，消失的接口不残留旧基线。
        self.prev_nic
            .retain(|index, _| rows.iter().any(|r| r.index == *index));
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
        // 原设计（旧 sidecar）：只有机械盘双击刷新——启动读一次，
        // 之后双击存储卡片才再读，平时零读取、不阻止休眠（SMART
        // 命令会反复激活老机械盘）。SSD/NVMe 保持周期读取：
        // 温度 5s、速率 2Hz（OS 计数器 IOCTL_DISK_PERFORMANCE，
        // diskperf 维护的累计值，不向设备发命令）。枚举/型号/
        // 盘符只在启动与双击时查（打开 PhysicalDrive 会碰到
        // 机械盘句柄，热插拔靠双击）。
        let refresh = !self.disks_loaded || self.disk_refresh_pending;
        self.disk_refresh_pending = false;
        if refresh {
            self.disk_letters = Some(disk_letters());
        }
        let mut disks = disk_rows(refresh);
        if let Some(letters) = &self.disk_letters {
            for d in &mut disks {
                if let Some(letter) = letters.get(&d.number) {
                    d.letter.clone_from(letter);
                }
            }
        }
        disks.sort_by(|a, b| match (a.letter.is_empty(), b.letter.is_empty()) {
            (false, false) => a.letter.cmp(&b.letter),
            (false, true) => std::cmp::Ordering::Less,
            (true, false) => std::cmp::Ordering::Greater,
            (true, true) => a.model.cmp(&b.model),
        });
        let now = Instant::now();
        self.prev_disk
            .retain(|number, _| disks.iter().any(|d| d.number == *number));
        self.disk_temps
            .retain(|number, _| disks.iter().any(|d| d.number == *number));
        self.disk_frozen_rate
            .retain(|number, _| disks.iter().any(|d| d.number == *number));
        let mut out = Vec::new();
        for (i, d) in disks.iter().take(8).enumerate() {
            let idx = i + 1;
            let (r_mbs, w_mbs) = if d.rotational && !refresh {
                // 机械盘平时零读取：速率冻结。
                self.disk_frozen_rate
                    .get(&d.number)
                    .copied()
                    .unwrap_or((0.0, 0.0))
            } else {
                let rate = match (d.read_bytes, d.write_bytes, self.prev_disk.get(&d.number)) {
                    (Some(r), Some(w), Some(&(pr, pw, at))) => {
                        let dt = now.duration_since(at).as_secs_f64();
                        // 双击刷新距上次基线太久时平均速率无意义，
                        // 只重置基线显示 0.0（温度更新即视觉反馈）。
                        if dt > 10.0 {
                            (0.0, 0.0)
                        } else {
                            (
                                counter_rate(pr, r, dt) / 1_048_576.0,
                                counter_rate(pw, w, dt) / 1_048_576.0,
                            )
                        }
                    }
                    _ => (0.0, 0.0),
                };
                if let (Some(r), Some(w)) = (d.read_bytes, d.write_bytes) {
                    self.prev_disk.insert(d.number, (r, w, now));
                }
                if d.rotational {
                    self.disk_frozen_rate.insert(d.number, rate);
                }
                rate
            };
            // 温度：机械盘仅首读/双击真读；SSD/NVMe 每 5s 周期读。
            let temp_due = refresh
                || (!d.rotational
                    && self
                        .disk_temps
                        .get(&d.number)
                        .is_none_or(|c| c.at.elapsed() >= std::time::Duration::from_secs(5)));
            let temp_c = if temp_due {
                let preferred = self.disk_temps.get(&d.number).and_then(|c| c.path);
                let (temp_c, path) = win::disk_temperature_for(d.number, d.bus, preferred);
                self.disk_temps.insert(
                    d.number,
                    DiskTempCache {
                        temp_c,
                        path,
                        at: Instant::now(),
                    },
                );
                temp_c
            } else {
                self.disk_temps.get(&d.number).and_then(|c| c.temp_c)
            };
            out.push((format!("SDISK{idx}NAME"), d.model.clone()));
            out.push((format!("SDISK{idx}LETTER"), d.letter.clone()));
            out.push((
                format!("TDISK{idx}"),
                temp_c.map(fmt_f0).unwrap_or_else(|| "--".into()),
            ));
            out.push((format!("SDISK{idx}R"), fmt_f1(r_mbs)));
            out.push((format!("SDISK{idx}W"), fmt_f1(w_mbs)));
        }
        self.disks_loaded = true;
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
    /// STORAGE_BUS_TYPE（温度路径选择用，见 bus_allows_ata_passthrough）。
    bus: u32,
    /// 机械盘（seek penalty）：平时零读取，速率冻结。
    rotational: bool,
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
    use std::time::Instant;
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
        #[link(name = "powrprof")]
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
        // IP 变化不敏感：10s 缓存，避免每轮 GetAdaptersAddresses 全枚举。
        static CACHE: std::sync::Mutex<Option<(Instant, String)>> = std::sync::Mutex::new(None);
        if let Ok(guard) = CACHE.lock() {
            if let Some((at, ip)) = guard.as_ref() {
                if at.elapsed() < std::time::Duration::from_secs(10) {
                    return ip.clone();
                }
            }
        }
        let ip = primary_ip_uncached();
        if let Ok(mut guard) = CACHE.lock() {
            *guard = Some((Instant::now(), ip.clone()));
        }
        ip
    }

    fn primary_ip_uncached() -> String {
        unsafe {
            let flags = GAA_FLAG_SKIP_ANYCAST | GAA_FLAG_SKIP_MULTICAST | GAA_FLAG_SKIP_DNS_SERVER;
            // 缓冲按 usize 分配保证 IP_ADAPTER_ADDRESSES 对齐要求；
            // ERROR_BUFFER_OVERFLOW(111) 时按返回的新尺寸重试（适配器
            // 集合在两次调用间变化），最多 4 次。
            let mut size: u32 = 0;
            let mut buf: Vec<usize> = Vec::new();
            let mut addrs: *mut IP_ADAPTER_ADDRESSES_LH = std::ptr::null_mut();
            for _ in 0..4 {
                let ret = GetAdaptersAddresses(
                    AF_INET.0 as u32,
                    flags,
                    None,
                    if buf.is_empty() { None } else { Some(addrs) },
                    &mut size,
                );
                if ret == 0 && !buf.is_empty() {
                    break;
                }
                if ret != 111 || size == 0 {
                    return "127.0.0.1".into();
                }
                buf = vec![0usize; (size as usize).div_ceil(std::mem::size_of::<usize>())];
                addrs = buf.as_mut_ptr() as *mut IP_ADAPTER_ADDRESSES_LH;
            }
            if buf.is_empty() {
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
            super::pick_primary_ip(&candidates)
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
        fn GetLastError() -> u32;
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
        // returned 超出输出缓冲视为驱动异常，不信任该长度。
        if ok != 0 && (returned as usize) <= output.len() {
            Some(returned as usize)
        } else {
            None
        }
    }

    /// 诊断版 IOCTL：返回 (成功, GetLastError, bytes returned)。
    fn ioctl_diag(
        handle: isize,
        code: u32,
        input: *const u8,
        input_len: usize,
        output: *mut u8,
        output_len: usize,
    ) -> (bool, u32, usize) {
        let mut returned: u32 = 0;
        let ok = unsafe {
            DeviceIoControl(
                handle,
                code,
                input as *const core::ffi::c_void,
                input_len as u32,
                output as *mut core::ffi::c_void,
                output_len as u32,
                &mut returned,
                std::ptr::null_mut(),
            )
        };
        let err = if ok == 0 {
            unsafe { GetLastError() }
        } else {
            0
        };
        (ok != 0, err, (returned as usize).min(output_len))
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
                    // count 与 returned 长度双钳制（每项 24B，头 8B）。
                    let count = (u32_at(&out, 0) as usize).min((n - 8) / 24).min(64);
                    // VOLUME_DISK_EXTENTS: NumberOfDiskExtents u32 + 对齐填充，
                    // DISK_EXTENT{ DiskNumber u32, 填充, StartingOffset i64, ExtentLength i64 } 24B。
                    for i in 0..count {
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

    /// 已枚举磁盘缓存：只在启动首读/双击刷新（refresh=true）时
    /// 打开 PhysicalDrive 枚举型号/总线/机械盘判定；平时绝不
    /// 打开句柄、不重枚举（热插拔靠双击）。固态盘速率每轮走
    /// 常开句柄的 IOCTL_DISK_PERFORMANCE——diskperf 驱动维护的
    /// OS 累计计数器，不向设备发命令、不唤醒盘；机械盘平时
    /// 连 perf 也不发（read/write=None，上层用冻结速率）。
    struct CachedDisk {
        number: u32,
        model: String,
        bus: u32,
        rotational: bool,
        handle: isize,
    }
    static DISK_CACHE: std::sync::Mutex<Option<Vec<CachedDisk>>> = std::sync::Mutex::new(None);

    pub fn disk_rows(refresh: bool) -> Vec<DiskRow> {
        let mut guard = DISK_CACHE.lock().unwrap_or_else(|e| e.into_inner());
        if refresh || guard.is_none() {
            if let Some(old) = guard.take() {
                for d in old {
                    unsafe { CloseHandle(d.handle) };
                }
            }
            let mut disks = Vec::new();
            for number in 0..16u32 {
                let Some(handle) = open_device(&format!(r"\\.\PhysicalDrive{number}")) else {
                    continue;
                };
                let (model, bus) = disk_model_bus(handle);
                let (read_bytes, _) = disk_perf(handle);
                if model.is_empty() && read_bytes.is_none() {
                    unsafe { CloseHandle(handle) };
                    continue;
                }
                let rotational = disk_rotational(handle, bus);
                disks.push(CachedDisk {
                    number,
                    model,
                    bus,
                    rotational,
                    handle,
                });
            }
            *guard = Some(disks);
        }
        let disks = guard.as_ref().unwrap();
        disks
            .iter()
            .map(|d| {
                // 机械盘仅刷新轮读 perf；固态每轮读 OS 计数器。
                let (read_bytes, write_bytes) = if d.rotational && !refresh {
                    (None, None)
                } else {
                    disk_perf(d.handle)
                };
                DiskRow {
                    number: d.number,
                    model: d.model.clone(),
                    letter: String::new(),
                    bus: d.bus,
                    rotational: d.rotational,
                    read_bytes,
                    write_bytes,
                }
            })
            .collect()
    }

    /// 机械盘判定：StorageDeviceSeekPenaltyProperty（PropertyId=7）
    /// 的 IncursSeekPenalty。NVMe 直接非机械；查不到按机械盘
    /// 保守处理（宁可少读，不可误激活老盘）。
    fn disk_rotational(handle: isize, bus: u32) -> bool {
        if bus == 17 {
            return false;
        }
        // STORAGE_PROPERTY_QUERY{ PropertyId=7, QueryType=0 }
        let mut query = [0u8; 12];
        query[0..4].copy_from_slice(&7u32.to_le_bytes());
        let mut out = [0u8; 16];
        match ioctl(handle, IOCTL_STORAGE_QUERY_PROPERTY, &query, &mut out) {
            // DEVICE_SEEK_PENALTY_DESCRIPTOR: Version/Size u32 +
            // IncursSeekPenalty BOOLEAN @8。
            Some(n) if n >= 9 => out[8] != 0,
            _ => true,
        }
    }

    /// 型号 + 总线类型（STORAGE_DEVICE_DESCRIPTOR：ProductIdOffset +16，
    /// BusType +28；17=NVMe、11=SATA、3=ATA、1=SCSI）。
    fn disk_model_bus(handle: isize) -> (String, u32) {
        // STORAGE_PROPERTY_QUERY{ PropertyId=0(Device), QueryType=0(Standard) }
        let query = [0u8; 12];
        let mut out = vec![0u8; 1024];
        let Some(n) = ioctl(handle, IOCTL_STORAGE_QUERY_PROPERTY, &query, &mut out) else {
            return (String::new(), 0);
        };
        if n < 36 {
            return (String::new(), 0);
        }
        let bus = u32_at(&out, 28);
        let off = u32_at(&out, 16) as usize;
        if off == 0 || off >= n {
            return (String::new(), bus);
        }
        let end = out[off..n]
            .iter()
            .position(|&b| b == 0)
            .map(|p| off + p)
            .unwrap_or(n);
        (
            String::from_utf8_lossy(&out[off..end]).trim().to_string(),
            bus,
        )
    }

    /// 硬盘温度（仅启动首读/双击刷新时调用）：优先复用上次成功路径，
    /// 失败再走全链；返回 (温度, 成功路径)。路径集合按总线：
    /// NVMe=属性查询→健康日志；ATA 类总线=属性查询→PREDICT_FAILURE
    /// →ATA pass-through→SMART_RCV→SAT16/12（实机 AMD SATA 顺序，
    /// LHM/Argus 同）；未知/USB 等总线只走标准存储 IOCTL，不发
    /// ATA pass-through 类命令。
    pub fn disk_temperature_for(
        number: u32,
        bus: u32,
        preferred: Option<super::DiskTempPath>,
    ) -> (Option<f64>, Option<super::DiskTempPath>) {
        use super::DiskTempPath as Path;
        let chain: &[Path] = if bus == 17 {
            &[Path::Property, Path::NvmeHealth]
        } else if super::bus_allows_ata_passthrough(bus) {
            &[
                Path::Property,
                Path::PredictFailure,
                Path::AtaPassThrough,
                Path::SmartRcv,
                Path::Sat16,
                Path::Sat12,
            ]
        } else {
            &[Path::Property, Path::PredictFailure]
        };
        // 需读写句柄（管理员已有），单独打开不影响只读主句柄；
        // 读写被拒时退只读句柄（部分路径只读也能走）。
        let w = wide(&format!("\\\\.\\PhysicalDrive{number}"));
        let h = unsafe {
            CreateFileW(
                w.as_ptr(),
                GENERIC_READ | 0x4000_0000, // GENERIC_WRITE
                FILE_SHARE_ALL,
                std::ptr::null(),
                OPEN_EXISTING,
                0,
                0,
            )
        };
        let h = if h == -1 || h == 0 {
            match open_device(&format!("\\\\.\\PhysicalDrive{number}")) {
                Some(h) => h,
                None => return (None, None),
            }
        } else {
            h
        };
        let task: [u8; 8] = [0xD0, 1, 0, 0x4F, 0xC2, 0, 0xB0, 0];
        let try_path = |path: Path| -> Option<f64> {
            match path {
                Path::Property => disk_temperature(h),
                Path::NvmeHealth => nvme_health_temperature(h),
                Path::PredictFailure => predict_failure_temp(h),
                Path::AtaPassThrough => ata_pass_through_temp(h, &task),
                Path::SmartRcv => smart_rcv_temp(h, number),
                Path::Sat16 => sat_temp(h, &task, true),
                Path::Sat12 => sat_temp(h, &task, false),
            }
        };
        let mut result = (None, None);
        // 成功路径优先，其余按链序补试（跳过已试的优先路径）。
        let order = preferred
            .filter(|p| chain.contains(p))
            .into_iter()
            .chain(chain.iter().copied().filter(|p| Some(*p) != preferred));
        for path in order {
            if let Some(temp) = try_path(path) {
                result = (Some(temp), Some(path));
                break;
            }
        }
        unsafe { CloseHandle(h) };
        result
    }

    /// NVMe 协议查询读 Health 日志（log page 02h，512B 复合温度）。
    /// 先 adapter 作用域（49）后 device 作用域（50），与 Argus 同序；
    /// 输入/输出共用同一缓冲（协议查询的既定用法）。
    fn nvme_health_temperature(handle: isize) -> Option<f64> {
        // STORAGE_PROPERTY_QUERY 头 8B + STORAGE_PROTOCOL_SPECIFIC_DATA 40B
        // + 数据 512B。协议数据偏移字段相对 AdditionalParameters 起点。
        for scope in [49u32, 50] {
            let mut buf = vec![0u8; 8 + 40 + 512];
            let put = |buf: &mut [u8], off: usize, v: u32| {
                buf[off..off + 4].copy_from_slice(&v.to_le_bytes());
            };
            put(&mut buf, 0, scope);
            // QueryType=0 Standard；AdditionalParameters 自 +8 起：
            put(&mut buf, 8, 3); // ProtocolType = NVMe
            put(&mut buf, 12, 2); // DataType = LogPage
            put(&mut buf, 16, 2); // RequestValue = Health log 02h
            put(&mut buf, 24, 40); // ProtocolDataOffset
            put(&mut buf, 28, 512); // ProtocolDataLength
            let mut returned: u32 = 0;
            let ok = unsafe {
                DeviceIoControl(
                    handle,
                    IOCTL_STORAGE_QUERY_PROPERTY,
                    buf.as_ptr() as *const core::ffi::c_void,
                    buf.len() as u32,
                    buf.as_mut_ptr() as *mut core::ffi::c_void,
                    buf.len() as u32,
                    &mut returned,
                    std::ptr::null_mut(),
                )
            };
            if ok == 0 || (returned as usize) < 8 + 40 + 512 || (returned as usize) > buf.len() {
                continue;
            }
            // 返回描述符：Version/Size 各 4B，协议数据仍在 +8 起，
            // 数据偏移在协议结构 +16 处（相对 AdditionalParameters）。
            let data_off = 8 + u32_at(&buf, 8 + 16) as usize;
            if let Some(temp) = buf
                .get(data_off..data_off + 512)
                .and_then(super::nvme_health_temp_c)
            {
                return Some(temp);
            }
        }
        None
    }

    /// 输入/输出共用同一缓冲的 IOCTL（pass-through 类既定用法）。
    fn ioctl_inout(handle: isize, code: u32, buf: &mut [u8], input_len: usize) -> Option<usize> {
        let mut returned: u32 = 0;
        let ok = unsafe {
            DeviceIoControl(
                handle,
                code,
                buf.as_ptr() as *const core::ffi::c_void,
                input_len as u32,
                buf.as_mut_ptr() as *mut core::ffi::c_void,
                buf.len() as u32,
                &mut returned,
                std::ptr::null_mut(),
            )
        };
        if ok != 0 && (returned as usize) <= buf.len() {
            Some(returned as usize)
        } else {
            None
        }
    }

    /// IOCTL_STORAGE_PREDICT_FAILURE（0x2D1100）：STORAGE_PREDICT_FAILURE
    /// { PredictFailure u32, VendorSpecific[512] }，ATA 盘后段即 SMART
    /// 属性扇区。
    fn predict_failure_temp(handle: isize) -> Option<f64> {
        let mut out = vec![0u8; 4 + 512];
        let n = ioctl(handle, 0x002D_1100, &[], &mut out)?;
        out.get(4..4 + 512)
            .filter(|_| n >= 4 + 512)
            .and_then(super::ata_smart_temp_c)
    }

    /// IOCTL_ATA_PASS_THROUGH（0x4D02C）+ ATA_PASS_THROUGH_EX（48B）：
    /// Length u16、AtaFlags u16（DRDY_REQUIRED|DATA_IN=3）、Path/Target/
    /// Lun/Reserved、DataTransferLength u32@8、TimeOutValue u32@12、
    /// ReservedAsUlong@16、DataBufferOffset usize@24、PreviousTaskFile@32、
    /// CurrentTaskFile@40。数据放 64B 对齐偏移处。
    fn ata_pass_through_temp(handle: isize, task: &[u8; 8]) -> Option<f64> {
        const PAYLOAD: usize = 64;
        let mut buf = vec![0u8; PAYLOAD + 512];
        buf[0..2].copy_from_slice(&48u16.to_le_bytes());
        buf[2..4].copy_from_slice(&3u16.to_le_bytes());
        buf[8..12].copy_from_slice(&512u32.to_le_bytes());
        buf[12..16].copy_from_slice(&2u32.to_le_bytes()); // 超时 2s
        buf[24..32].copy_from_slice(&(PAYLOAD as u64).to_le_bytes());
        buf[40..48].copy_from_slice(task);
        let total = buf.len();
        let n = ioctl_inout(handle, 0x0004_D02C, &mut buf, total)?;
        // CurrentTaskFile[6] 为状态寄存器，DF/ERR（0x21）置位即失败。
        if n < PAYLOAD + 512 || buf[46] & 0x21 != 0 {
            return None;
        }
        super::ata_smart_temp_c(&buf[PAYLOAD..PAYLOAD + 512])
    }

    /// SMART_RCV_DRIVE_DATA（0x7C088）：SENDCMDINPARAMS 头 32B
    /// （cBufferSize + IDEREGS + bDriveNumber + 保留），输入缓冲须含
    /// 512B 数据区且与输出共用同一缓冲——旧实现只传 36B 输入、
    /// 输出另开缓冲，部分 miniport（AMD SATA）直接拒绝。
    /// bDriveNumber 语义各驱动不一，物理盘号与 0 各试一次。
    fn smart_rcv_temp(handle: isize, number: u32) -> Option<f64> {
        for drive in [number as u8, 0] {
            let mut buf = vec![0u8; 32 + 512];
            buf[0..4].copy_from_slice(&512u32.to_le_bytes()); // cBufferSize
            buf[4] = 0xD0; // bFeaturesReg: SMART READ DATA
            buf[5] = 1; // bSectorCountReg
            buf[6] = 1; // bSectorNumberReg
            buf[7] = 0x4F; // bCylLowReg
            buf[8] = 0xC2; // bCylHighReg
            buf[9] = 0xA0 | ((drive & 1) << 4); // bDriveHeadReg
            buf[10] = 0xB0; // bCommandReg: SMART
            buf[12] = drive; // bDriveNumber
            let total = buf.len();
            let Some(n) = ioctl_inout(handle, 0x0007_C088, &mut buf, total) else {
                continue;
            };
            // SENDCMDOUTPARAMS 头 8B 后为 512B 属性扇区。
            if let Some(temp) = buf
                .get(8..8 + 512)
                .filter(|_| n >= 8 + 512)
                .and_then(super::ata_smart_temp_c)
            {
                return Some(temp);
            }
        }
        None
    }

    /// SAT：IOCTL_SCSI_PASS_THROUGH（0x4D004）+ ATA PASS-THROUGH CDB
    /// （16B=0x85 / 12B=0xA1）。SCSI_PASS_THROUGH 头 56B：Length u16、
    /// ScsiStatus@2、Path/Target/Lun、CdbLength@6、SenseInfoLength@7、
    /// DataIn@8（1=IN）、DataTransferLength u32@12、TimeOutValue u32@16、
    /// DataBufferOffset usize@24、SenseInfoOffset u32@32、Cdb[16]@36。
    /// sense 区紧跟头，数据 128B 对齐偏移。协议 4（PIO Data-In）、
    /// T_DIR/BYTE_BLOCK/T_LENGTH=COUNT（0x0E），不设 CK_COND（设了
    /// 成功命令也以 CHECK CONDITION 结束、数据易丢，smartmontools 同）。
    fn sat_temp(handle: isize, task: &[u8; 8], wide16: bool) -> Option<f64> {
        const SENSE_AT: usize = 56;
        const SENSE_LEN: usize = 64;
        const PAYLOAD: usize = 128;
        let mut buf = vec![0u8; PAYLOAD + 512];
        buf[0..2].copy_from_slice(&(SENSE_AT as u16).to_le_bytes());
        buf[6] = if wide16 { 16 } else { 12 };
        buf[7] = SENSE_LEN as u8;
        buf[8] = 1; // SCSI_IOCTL_DATA_IN
        buf[12..16].copy_from_slice(&512u32.to_le_bytes());
        buf[16..20].copy_from_slice(&2u32.to_le_bytes()); // 超时 2s
        buf[24..32].copy_from_slice(&(PAYLOAD as u64).to_le_bytes());
        buf[32..36].copy_from_slice(&(SENSE_AT as u32).to_le_bytes());
        {
            let cdb = &mut buf[36..36 + 16];
            cdb[1] = 4 << 1; // Protocol = PIO Data-In
            cdb[2] = 0x0E;
            if wide16 {
                cdb[0] = 0x85;
                for (at, value) in [4usize, 6, 8, 10, 12, 13, 14].into_iter().zip(task) {
                    cdb[at] = *value;
                }
            } else {
                cdb[0] = 0xA1;
                cdb[3..10].copy_from_slice(&task[..7]);
            }
        }
        let total = buf.len();
        let n = ioctl_inout(handle, 0x0004_D004, &mut buf, total)?;
        // ScsiStatus 非 0（CHECK CONDITION 等）即失败，不解析 sense。
        if n < PAYLOAD + 512 || buf[2] != 0 {
            return None;
        }
        super::ata_smart_temp_c(&buf[PAYLOAD..PAYLOAD + 512])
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

    /// --diag-disks：逐盘逐路径打印 IOCTL 结果（临时诊断入口）。
    pub fn diag_disks() -> String {
        let mut out = String::new();
        let letters = disk_letters();
        out.push_str(&format!("admin={}\n", is_admin()));
        for number in 0..16u32 {
            let Some(h) = open_device(&format!("\\\\.\\PhysicalDrive{number}")) else {
                continue;
            };
            let (model, bus) = disk_model_bus(h);
            let bus_name = match bus {
                1 => "SCSI",
                2 => "ATAPI",
                3 => "ATA",
                8 => "RAID",
                10 => "SAS",
                11 => "SATA",
                17 => "NVMe",
                _ => "?",
            };
            out.push_str(&format!(
                "\n== PhysicalDrive{number} {} bus={bus}({bus_name}) model={model:?}\n",
                letters.get(&number).map(|s| s.as_str()).unwrap_or("-")
            ));
            // 路径1：温度属性查询（只读句柄）
            {
                let mut query = [0u8; 12];
                query[0..4].copy_from_slice(&52u32.to_le_bytes());
                let mut buf = vec![0u8; 256];
                let (ok, err, n) = ioctl_diag(
                    h,
                    IOCTL_STORAGE_QUERY_PROPERTY,
                    query.as_ptr(),
                    12,
                    buf.as_mut_ptr(),
                    256,
                );
                out.push_str(&format!(
                    "  property52(RO): ok={ok} err={err} returned={n} temp={:?}\n",
                    disk_temperature(h)
                ));
            }
            unsafe { CloseHandle(h) };
            // 读写句柄（回退路径同款）
            let w = wide(&format!("\\\\.\\PhysicalDrive{number}"));
            let h = unsafe {
                CreateFileW(
                    w.as_ptr(),
                    GENERIC_READ | 0x4000_0000,
                    FILE_SHARE_ALL,
                    std::ptr::null(),
                    OPEN_EXISTING,
                    0,
                    0,
                )
            };
            if h == -1 || h == 0 {
                out.push_str(&format!("  open RW failed err={}\n", unsafe {
                    GetLastError()
                }));
                continue;
            }
            let task: [u8; 8] = [0xD0, 1, 0, 0x4F, 0xC2, 0, 0xB0, 0];
            // 路径2：PREDICT_FAILURE
            {
                let mut buf = vec![0u8; 4 + 512];
                let (ok, err, n) = ioctl_diag(
                    h,
                    0x002D_1100,
                    std::ptr::null(),
                    0,
                    buf.as_mut_ptr(),
                    buf.len(),
                );
                let (a, b) = super::ata_smart_raw(&buf[4..]);
                out.push_str(&format!(
                    "  predict_failure: ok={ok} err={err} returned={n} predict={} raw194={a:?} raw190={b:?} temp={:?}\n",
                    u32_at(&buf, 0), predict_failure_temp(h)));
            }
            // 路径3：ATA_PASS_THROUGH_EX
            {
                const PAYLOAD: usize = 64;
                let mut buf = vec![0u8; PAYLOAD + 512];
                buf[0..2].copy_from_slice(&48u16.to_le_bytes());
                buf[2..4].copy_from_slice(&3u16.to_le_bytes());
                buf[8..12].copy_from_slice(&512u32.to_le_bytes());
                buf[12..16].copy_from_slice(&2u32.to_le_bytes());
                buf[24..32].copy_from_slice(&(PAYLOAD as u64).to_le_bytes());
                buf[40..48].copy_from_slice(&task);
                let total = buf.len();
                let (ok, err, n) =
                    ioctl_diag(h, 0x0004_D02C, buf.as_ptr(), total, buf.as_mut_ptr(), total);
                let (a, b) = super::ata_smart_raw(&buf[PAYLOAD..]);
                out.push_str(&format!(
                    "  ata_pass_through: ok={ok} err={err} returned={n} status_reg=0x{:02X} taskfile={:02X?} raw194={a:?} raw190={b:?}\n",
                    buf[46], &buf[40..48]));
            }
            // 路径4：SMART_RCV 两种 drive number
            for drive in [number as u8, 0] {
                let mut buf = vec![0u8; 32 + 512];
                buf[0..4].copy_from_slice(&512u32.to_le_bytes());
                buf[4] = 0xD0;
                buf[5] = 1;
                buf[6] = 1;
                buf[7] = 0x4F;
                buf[8] = 0xC2;
                buf[9] = 0xA0 | ((drive & 1) << 4);
                buf[10] = 0xB0;
                buf[12] = drive;
                let total = buf.len();
                let (ok, err, n) =
                    ioctl_diag(h, 0x0007_C088, buf.as_ptr(), total, buf.as_mut_ptr(), total);
                let (a, b) = super::ata_smart_raw(&buf[8..]);
                out.push_str(&format!(
                    "  smart_rcv(drive={drive}): ok={ok} err={err} returned={n} drv_err={} raw194={a:?} raw190={b:?}\n",
                    buf[4]));
            }
            // 路径5/6：SAT16 / SAT12
            for wide16 in [true, false] {
                const SENSE_AT: usize = 56;
                const PAYLOAD: usize = 128;
                let mut buf = vec![0u8; PAYLOAD + 512];
                buf[0..2].copy_from_slice(&(SENSE_AT as u16).to_le_bytes());
                buf[6] = if wide16 { 16 } else { 12 };
                buf[7] = 64;
                buf[8] = 1;
                buf[12..16].copy_from_slice(&512u32.to_le_bytes());
                buf[16..20].copy_from_slice(&2u32.to_le_bytes());
                buf[24..32].copy_from_slice(&(PAYLOAD as u64).to_le_bytes());
                buf[32..36].copy_from_slice(&(SENSE_AT as u32).to_le_bytes());
                {
                    let cdb = &mut buf[36..52];
                    cdb[1] = 4 << 1;
                    cdb[2] = 0x0E;
                    if wide16 {
                        cdb[0] = 0x85;
                        for (at, v) in [4usize, 6, 8, 10, 12, 13, 14].into_iter().zip(&task) {
                            cdb[at] = *v;
                        }
                    } else {
                        cdb[0] = 0xA1;
                        cdb[3..10].copy_from_slice(&task[..7]);
                    }
                }
                let total = buf.len();
                let (ok, err, n) =
                    ioctl_diag(h, 0x0004_D004, buf.as_ptr(), total, buf.as_mut_ptr(), total);
                let (a, b) = super::ata_smart_raw(&buf[PAYLOAD..]);
                out.push_str(&format!(
                    "  sat{}: ok={ok} err={err} returned={n} scsi_status={} sense={:02X?} raw194={a:?} raw190={b:?}\n",
                    if wide16 { 16 } else { 12 }, buf[2], &buf[56..72]));
            }
            unsafe { CloseHandle(h) };
        }
        out
    }

    /// DMI 主板型号字符串：读注册表 BIOS 键的 BaseBoardProduct
    /// （固件 DMI 数据的系统镜像）。仅 --diag 报告用，不作门槛。
    pub fn board_model_string() -> Option<String> {
        #[link(name = "advapi32")]
        extern "system" {
            fn RegOpenKeyExW(
                key: isize,
                sub_key: *const u16,
                options: u32,
                access: u32,
                result: *mut isize,
            ) -> i32;
            fn RegQueryValueExW(
                key: isize,
                value_name: *const u16,
                reserved: *mut u32,
                value_type: *mut u32,
                data: *mut u8,
                data_len: *mut u32,
            ) -> i32;
            fn RegCloseKey(key: isize) -> i32;
        }
        const HKEY_LOCAL_MACHINE: isize = 0x8000_0002u32 as i32 as isize;
        const KEY_READ: u32 = 0x2_0019;
        let sub_key = wide(r"HARDWARE\DESCRIPTION\System\BIOS");
        let value_name = wide("BaseBoardProduct");
        unsafe {
            let mut key: isize = 0;
            if RegOpenKeyExW(HKEY_LOCAL_MACHINE, sub_key.as_ptr(), 0, KEY_READ, &mut key) != 0 {
                return None;
            }
            let mut buf = vec![0u16; 256];
            let mut len = (buf.len() * 2) as u32;
            let mut value_type: u32 = 0;
            let status = RegQueryValueExW(
                key,
                value_name.as_ptr(),
                std::ptr::null_mut(),
                &mut value_type,
                buf.as_mut_ptr() as *mut u8,
                &mut len,
            );
            RegCloseKey(key);
            // REG_SZ=1；len 为字节数（含结尾 NUL）。
            if status != 0 || value_type != 1 || len < 2 {
                return None;
            }
            let units = ((len as usize) / 2).min(buf.len());
            let product = wide_to_string(&buf[..units]);
            (!product.is_empty()).then_some(product)
        }
    }

    /// --diag 主板段：DMI 字符串、宽松匹配参考、芯片探测与读数。
    pub fn diag_board() -> String {
        let mut out = String::new();
        out.push_str(&format!("admin={}\n", is_admin()));
        match board_model_string() {
            Some(product) => out.push_str(&format!(
                "dmi_baseboard_product={product:?} loose_match={} (info only, not a gate)\n",
                super::dmi_board_matches(&product)
            )),
            None => out.push_str("dmi_baseboard_product=<unreadable> (info only)\n"),
        }
        let (source, non_target) = BoardSource::load();
        match source {
            Some(mut board) => {
                out.push_str("superio=IT8696E detected\n");
                match board.read() {
                    Some(r) => out.push_str(&format!(
                        "vcore={:?} chip={:?} vrm={:?} cpu_fan={:?} chassis_fan={:?}\n",
                        r.vcore_v, r.chip_c, r.vrm_c, r.cpu_fan_rpm, r.chassis_fan_rpm
                    )),
                    None => out.push_str("read=None (mutex/vendor check failed)\n"),
                }
            }
            None => out.push_str(&format!(
                "superio=not loaded non_target_chip={non_target}\n"
            )),
        }
        out
    }

    /// --diag GPU 段：各 NVAPI 接口返回码与原始值 + NVML 功耗/PCIe。
    pub fn diag_gpu() -> String {
        let Some(mut api) = NvApi::load() else {
            return "nvapi=load failed\n".into();
        };
        let mut out = format!(
            "name={:?} bus={} thermal_mask={:#x} clock_version={}\n",
            api.name, api.bus, api.thermal_mask, api.clock_version
        );
        let mut raw = |label: &str, f: Option<ApiFn>, size: usize, version: u32, n: usize| match f {
            None => out.push_str(&format!("{label}: fn=null\n")),
            Some(f) => {
                let mut words = vec![0u32; n];
                words[0] = super::nvapi_version(size, version);
                let rc = unsafe { f(api.handle, words.as_mut_ptr()) };
                out.push_str(&format!("{label}: rc={rc} words={words:?}\n"));
            }
        };
        raw("power_topology(72Bv1)", api.power_topology, 72, 1, 18);
        raw("volt_rails(76Bv1)", api.volt_rails, 76, 1, 19);
        raw("dynamic_pstates(72Bv1)", api.dynamic_pstates, 72, 1, 18);
        raw("usages(136Bv1)", api.usages, 136, 1, 34);
        if api.clock_version > 0 {
            raw(
                "clock_frequencies(264B)",
                api.clock_frequencies,
                264,
                api.clock_version,
                66,
            );
        }
        let r = api.read();
        out.push_str(&format!(
            "reading temp={:?} mem_temp={:?} power_w={:?} core_power_w={:?} voltage={:?} util={:?} clock={:?} mem_clock={:?} fan1={:?} fan2={:?} vram_used={:?}\n",
            r.temp_c, r.mem_temp_c, r.power_w, r.core_power_w, r.voltage_v,
            r.util_pct, r.clock_mhz, r.mem_clock_mhz, r.fan1_rpm, r.fan2_rpm,
            r.vram_used_mib
        ));
        match Nvml::load(api.bus) {
            Some(nvml) => out.push_str(&format!(
                "nvml power_w={:?} pcie_rx_kbs={:?} pcie_tx_kbs={:?}\n",
                nvml.power_w(),
                nvml.pcie_kbs(0),
                nvml.pcie_kbs(1)
            )),
            None => out.push_str("nvml=load failed\n"),
        }
        out
    }

    /// 本进程累计 CPU 时间 ms（kernel+user，diag 自测用）。
    pub fn process_cpu_ms() -> Option<u64> {
        #[repr(C)]
        #[derive(Default)]
        struct FileTime {
            low: u32,
            high: u32,
        }
        extern "system" {
            fn GetCurrentProcess() -> isize;
            fn GetProcessTimes(
                process: isize,
                creation: *mut FileTime,
                exit: *mut FileTime,
                kernel: *mut FileTime,
                user: *mut FileTime,
            ) -> i32;
        }
        let (mut c, mut e, mut k, mut u) = (
            FileTime::default(),
            FileTime::default(),
            FileTime::default(),
            FileTime::default(),
        );
        let ok = unsafe { GetProcessTimes(GetCurrentProcess(), &mut c, &mut e, &mut k, &mut u) };
        if ok == 0 {
            return None;
        }
        let to_ms = |ft: &FileTime| (((ft.high as u64) << 32) | ft.low as u64) / 10_000;
        Some(to_ms(&k) + to_ms(&u))
    }

    pub fn is_admin() -> bool {
        static ADMIN: std::sync::OnceLock<bool> = std::sync::OnceLock::new();
        *ADMIN.get_or_init(is_admin_uncached)
    }

    fn is_admin_uncached() -> bool {
        #[link(name = "advapi32")]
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

    // ---- CPU：PawnIO 签名模块（第 3 阶段）----
    //
    // 模块 .bin 为 PawnIO.Modules 0.2.12 官方签名版（LGPL-2.1-or-later，
    // 见 native/resources/pawnio/NOTICE.md），include_bytes! 嵌入不落盘。
    // 协议事实参考 Argus 的封装结构与 PawnIO.Modules 文档：每模块一个
    // 设备句柄，LOAD 一次，EXECUTE 以 32 字节函数名 + u64 参数格调用。
    // 只读：只调用 read 类入口，绝不写 MSR/SMU。Intel 留骨架（状态灯
    // 正确、读数缺失），后续按 IntelMSR 模块补。

    const PAWNIO_LOAD: u32 = (41394 << 16) | (0x821 << 2);
    const PAWNIO_EXECUTE: u32 = (41394 << 16) | (0x841 << 2);
    const AMD_ZEN_BIN: &[u8] = include_bytes!("../resources/pawnio/AMDFamily17.bin");
    const RYZEN_SMU_BIN: &[u8] = include_bytes!("../resources/pawnio/RyzenSMU.bin");
    const LPCIO_BIN: &[u8] = include_bytes!("../resources/pawnio/LpcIO.bin");
    const SMBUS_PIIX4_BIN: &[u8] = include_bytes!("../resources/pawnio/SmbusPIIX4.bin");
    const SMBUS_I801_BIN: &[u8] = include_bytes!("../resources/pawnio/SmbusI801.bin");
    // PawnIO 官方安装器（build.rs 生成；本地无文件时为空数组）。
    include!(concat!(env!("OUT_DIR"), "/pawnio_setup.rs"));

    /// 驱动缺失时自动静默安装（进程内只试一次）。
    /// PawnIO 设备是否存在（驱动已装且服务运行）。
    pub fn pawnio_driver_present() -> bool {
        let w = wide(r"\\?\GLOBALROOT\Device\PawnIO");
        let h = unsafe {
            CreateFileW(
                w.as_ptr(),
                GENERIC_READ | 0x4000_0000,
                FILE_SHARE_ALL,
                std::ptr::null(),
                OPEN_EXISTING,
                0,
                0,
            )
        };
        if h != -1 && h != 0 {
            unsafe { CloseHandle(h) };
            true
        } else {
            false
        }
    }

    /// 用户在设置里打开开关时调用：驱动缺失才后台静默安装，
    /// 不阻塞 UI；失败不重试轰炸（下次打开开关再试）。
    pub fn install_pawnio_if_missing() {
        if PAWNIO_SETUP.is_empty() || pawnio_driver_present() {
            return;
        }
        static INSTALLING: std::sync::atomic::AtomicBool =
            std::sync::atomic::AtomicBool::new(false);
        if INSTALLING.swap(true, std::sync::atomic::Ordering::SeqCst) {
            return;
        }
        std::thread::spawn(|| {
            install_pawnio_blocking();
            INSTALLING.store(false, std::sync::atomic::Ordering::SeqCst);
        });
    }

    fn install_pawnio_blocking() {
        // 不写磁盘规范的安装例外：仅用户打开开关且驱动缺失时临时
        // 释放嵌入的官方安装器，静默安装后即删。
        {
            let path = std::env::temp_dir()
                .join(format!("HWDash-PawnIO_setup-{}.exe", std::process::id()));
            if std::fs::write(&path, PAWNIO_SETUP).is_ok() {
                let _ = std::process::Command::new(&path)
                    .args(["-install", "-silent"])
                    .status();
                let _ = std::fs::remove_file(&path);
            }
        }
    }

    /// 一个已加载模块的设备句柄（关闭即卸载）。
    struct PawnModule(isize);
    impl Drop for PawnModule {
        fn drop(&mut self) {
            unsafe { CloseHandle(self.0) };
        }
    }
    impl PawnModule {
        fn open(blob: &[u8]) -> Option<Self> {
            // 开关关：不碰 PawnIO（不安装、不采集）。
            if !super::kernel_sensors_enabled() {
                return None;
            }
            Self::open_once(blob)
        }

        fn open_once(blob: &[u8]) -> Option<Self> {
            // PawnIO 需读写打开（与磁盘只读打开不同）。
            let w = wide(r"\\?\GLOBALROOT\Device\PawnIO");
            let h = unsafe {
                CreateFileW(
                    w.as_ptr(),
                    GENERIC_READ | 0x4000_0000, // GENERIC_WRITE
                    FILE_SHARE_ALL,
                    std::ptr::null(),
                    OPEN_EXISTING,
                    0,
                    0,
                )
            };
            if h == -1 || h == 0 {
                return None;
            }
            let module = Self(h);
            let mut returned: u32 = 0;
            let ok = unsafe {
                DeviceIoControl(
                    h,
                    PAWNIO_LOAD,
                    blob.as_ptr() as *const core::ffi::c_void,
                    blob.len() as u32,
                    std::ptr::null_mut(),
                    0,
                    &mut returned,
                    std::ptr::null_mut(),
                )
            };
            (ok != 0).then_some(module)
        }

        fn call(&self, function: &[u8], input: &[u64], output: &mut [u64]) -> bool {
            // 函数名白名单（现用入口全集），白名单外拒绝。
            if !super::pawn_function_allowed(function)
                || function.len() >= 32
                || input.len() > 16
                || output.len() > 512
            {
                return false;
            }
            let mut request = vec![0u64; 4 + input.len()];
            let name =
                unsafe { std::slice::from_raw_parts_mut(request.as_mut_ptr().cast::<u8>(), 32) };
            name[..function.len()].copy_from_slice(function);
            request[4..4 + input.len()].copy_from_slice(input);
            let mut returned: u32 = 0;
            let ok = unsafe {
                DeviceIoControl(
                    self.0,
                    PAWNIO_EXECUTE,
                    request.as_ptr() as *const core::ffi::c_void,
                    (32 + input.len() * 8) as u32,
                    if output.is_empty() {
                        std::ptr::null_mut()
                    } else {
                        output.as_mut_ptr() as *mut core::ffi::c_void
                    },
                    std::mem::size_of_val(output) as u32,
                    &mut returned,
                    std::ptr::null_mut(),
                )
            };
            ok != 0 && returned as usize == std::mem::size_of_val(output)
        }

        fn read(&self, function: &[u8], input: &[u64]) -> Option<u64> {
            let mut value = [0u64];
            self.call(function, input, &mut value).then_some(value[0])
        }
        fn msr(&self, register: u32) -> Option<u64> {
            self.read(b"ioctl_read_msr", &[register as u64])
        }
        fn smn(&self, register: u32) -> Option<u32> {
            self.read(b"ioctl_read_smn", &[register as u64])
                .map(|v| v as u32)
        }
    }

    /// 与其他监控软件互斥总线选择器（全局命名互斥体惯例名），短超时
    /// 抢占，抢不到跳过本轮读取，不阻塞面板。
    struct BusLock(isize);
    impl BusLock {
        fn acquire(name: &str) -> Option<Self> {
            // 签名与 app_win.rs 的同名 FFI 保持一致，避免 clashing 声明。
            extern "system" {
                fn CreateMutexW(
                    attrs: *const core::ffi::c_void,
                    initial_owner: i32,
                    name: windows::core::PCWSTR,
                ) -> windows::Win32::Foundation::HANDLE;
                fn WaitForSingleObject(handle: isize, ms: u32) -> u32;
            }
            let w = wide(name);
            let handle =
                unsafe { CreateMutexW(std::ptr::null(), 0, windows::core::PCWSTR(w.as_ptr())) };
            let h = handle.0 as isize;
            if h == 0 {
                return None;
            }
            // WAIT_OBJECT_0=0 / WAIT_ABANDONED=0x80 均视为拿到。
            let wait = unsafe { WaitForSingleObject(h, 20) };
            if wait == 0 || wait == 0x80 {
                Some(Self(h))
            } else {
                unsafe { CloseHandle(h) };
                None
            }
        }
    }
    impl Drop for BusLock {
        fn drop(&mut self) {
            extern "system" {
                fn ReleaseMutex(handle: isize) -> i32;
            }
            unsafe {
                ReleaseMutex(self.0);
                CloseHandle(self.0);
            }
        }
    }

    /// 线程亲和性守卫（逐逻辑核读 APERF/频率 MSR），析构恢复。
    #[repr(C)]
    #[derive(Clone, Copy, Default)]
    struct GroupAffinity {
        mask: usize,
        group: u16,
        reserved: [u16; 3],
    }
    extern "system" {
        fn GetCurrentThread() -> isize;
        fn SetThreadGroupAffinity(
            thread: isize,
            affinity: *const GroupAffinity,
            prev: *mut GroupAffinity,
        ) -> i32;
    }
    struct Affinity(GroupAffinity);
    impl Affinity {
        fn set(group: u16, processor: u8) -> Option<Self> {
            let next = GroupAffinity {
                mask: 1usize.checked_shl(processor as u32)?,
                group,
                reserved: [0; 3],
            };
            let mut prev = GroupAffinity::default();
            let ok = unsafe { SetThreadGroupAffinity(GetCurrentThread(), &next, &mut prev) };
            (ok != 0).then_some(Self(prev))
        }
    }
    impl Drop for Affinity {
        fn drop(&mut self) {
            unsafe {
                SetThreadGroupAffinity(GetCurrentThread(), &self.0, std::ptr::null_mut());
            }
        }
    }

    fn cpu_identity() -> Option<(bool, u32, u32)> {
        #[cfg(target_arch = "x86_64")]
        {
            use std::arch::x86_64::__cpuid;
            let vendor = __cpuid(0);
            let intel =
                (vendor.ebx, vendor.edx, vendor.ecx) == (0x756e_6547, 0x4965_6e69, 0x6c65_746e);
            let amd =
                (vendor.ebx, vendor.edx, vendor.ecx) == (0x6874_7541, 0x6974_6e65, 0x444d_4163);
            if !intel && !amd {
                return None;
            }
            let id = __cpuid(1).eax;
            let base_family = (id >> 8) & 15;
            let family = base_family
                + if base_family == 15 {
                    (id >> 20) & 255
                } else {
                    0
                };
            let model = ((id >> 4) & 15)
                | if matches!(base_family, 6 | 15) {
                    (id >> 12) & 0xf0
                } else {
                    0
                };
            Some((intel, family, model))
        }
        #[cfg(not(target_arch = "x86_64"))]
        None
    }

    fn logical_processors() -> Vec<(u16, u8)> {
        extern "system" {
            fn GetActiveProcessorGroupCount() -> u16;
            fn GetActiveProcessorCount(group: u16) -> u32;
        }
        let groups = unsafe { GetActiveProcessorGroupCount() }.max(1);
        (0..groups)
            .flat_map(|group| {
                let count = unsafe { GetActiveProcessorCount(group) }.min(64);
                (0..count).map(move |p| (group, p as u8))
            })
            .take(256)
            .collect()
    }

    pub struct CpuSource {
        family: u32,
        zen: PawnModule,
        smu: Option<PawnModule>,
        smu_version: Option<u32>,
        /// SMU open/resolve/未知版本失败时刻（30s 退避重试）。
        smu_attempt: Option<Instant>,
        processors: Vec<(u16, u8)>,
        bus_mhz: f64,
        prev_energy: Option<(u32, Instant)>,
        /// 能量单位（静态 MSR，只读一次）。
        energy_unit: Option<f64>,
        prev_aperf: Vec<Option<u64>>,
        prev_aperf_at: Option<Instant>,
        last_temp: Option<(Instant, f64)>,
    }

    impl CpuSource {
        /// 返回 (数据源, PawnIO 状态灯)。驱动缺失 = (None, "missing")；
        /// 驱动在但 CPU 不支持（Intel 骨架/老 AMD）= (None, "installed")。
        pub fn load() -> (Option<Self>, &'static str) {
            let Some((intel, family, _model)) = cpu_identity() else {
                return (None, "unknown");
            };
            if intel || !(0x17..=0x1a).contains(&family) {
                // Intel/老 AMD 本阶段不读数；只探驱动存在性给状态灯。
                return match PawnModule::open(AMD_ZEN_BIN) {
                    Some(_) => (None, "installed"),
                    None => (None, "missing"),
                };
            }
            let Some(zen) = PawnModule::open(AMD_ZEN_BIN) else {
                return (None, "missing");
            };
            let processors = logical_processors();
            // 总线频率：TSC 标称频率 / 标称倍频；取不到按 100MHz（BCLK 标称）。
            let bus_mhz = zen
                .msr(0xc001_0064)
                .and_then(|v| super::amd_clock_mhz(family, v, 100.0))
                .map(|nominal| nominal / 100.0)
                .and_then(|ratio| tsc_mhz().map(|tsc| tsc / ratio))
                .filter(|b| (40.0..=400.0).contains(b))
                .unwrap_or(100.0);
            let count = processors.len();
            (
                Some(Self {
                    family,
                    zen,
                    smu: None,
                    smu_version: None,
                    smu_attempt: None,
                    processors,
                    bus_mhz,
                    prev_energy: None,
                    energy_unit: None,
                    prev_aperf: vec![None; count],
                    prev_aperf_at: None,
                    last_temp: None,
                }),
                "installed",
            )
        }

        pub fn read(&mut self, need_voltage: bool) -> Option<super::CpuReading> {
            let now = Instant::now();
            let mut r = super::CpuReading::default();

            // 温度 + 电压走 SMN/SMU，需 PCI 互斥；抢不到保留 3s 内旧温度。
            if let Some(_lock) = BusLock::acquire(r"Global\Access_PCI") {
                if let Some(t) = self.zen.smn(0x0005_9800).and_then(super::amd_tctl_c) {
                    self.last_temp = Some((now, t));
                }
                if need_voltage {
                    r.voltage_v = self.smu_voltage();
                }
            }
            r.temp_c = self
                .last_temp
                .filter(|(at, _)| now.duration_since(*at).as_secs_f64() < 3.0)
                .map(|(_, t)| t);

            // 封装功耗：能量计数器差分（首轮只有基线）。
            let unit = *self.energy_unit.get_or_insert_with(|| {
                self.zen
                    .msr(0xc001_0299)
                    .map(super::amd_energy_unit)
                    .unwrap_or(0.0)
            });
            if let Some(raw) = self.zen.msr(0xc001_029b) {
                if let Some((prev, at)) = self.prev_energy.replace((raw as u32, now)) {
                    r.power_w = super::energy_watts(
                        prev,
                        raw as u32,
                        now.duration_since(at).as_secs_f64(),
                        unit,
                    );
                }
            } else {
                self.prev_energy = None;
            }

            // 请求频率 + 有效频率：逐逻辑核绑亲和性读 MSR，取最大
            // （对齐 sidecar SCPUCLK/SCPUCLKEFF 的 Max 口径）。
            let dt = self
                .prev_aperf_at
                .map(|at| now.duration_since(at).as_secs_f64());
            let mut aperf_now = vec![None; self.processors.len()];
            for (i, &(group, processor)) in self.processors.iter().enumerate() {
                let Some(_affinity) = Affinity::set(group, processor) else {
                    continue;
                };
                if let Some(clk) = self
                    .zen
                    .msr(0xc001_0293)
                    .and_then(|v| super::amd_clock_mhz(self.family, v, self.bus_mhz))
                {
                    r.clock_mhz = Some(r.clock_mhz.map_or(clk, |m: f64| m.max(clk)));
                }
                aperf_now[i] = self.zen.msr(0xc000_00e8);
                if let (Some(prev), Some(cur), Some(dt)) = (self.prev_aperf[i], aperf_now[i], dt) {
                    if let Some(mhz) = super::aperf_mhz(prev, cur, dt) {
                        r.effective_mhz = Some(r.effective_mhz.map_or(mhz, |m: f64| m.max(mhz)));
                    }
                }
            }
            self.prev_aperf = aperf_now;
            self.prev_aperf_at = Some(now);
            Some(r)
        }

        fn smu_voltage(&mut self) -> Option<f64> {
            // open/resolve 失败或版本未知：30s 退避，不每轮重试；
            // 版本仅已知表版本才缓存（未知版本不套布局、也不缓存，
            // 退避后重新 resolve，驱动/固件变化后可恢复）。
            if self.smu.is_none() {
                if self
                    .smu_attempt
                    .is_some_and(|at| at.elapsed() < std::time::Duration::from_secs(30))
                {
                    return None;
                }
                self.smu_attempt = Some(Instant::now());
                self.smu = PawnModule::open(RYZEN_SMU_BIN);
                if self.smu.is_none() {
                    return None;
                }
            }
            if self.smu_version.is_none() {
                let module = self.smu.as_ref()?;
                let mut info = [0u64; 2];
                let resolved = module.call(b"ioctl_resolve_pm_table", &[], &mut info)
                    && info[0] <= u32::MAX as u64;
                let version = resolved.then_some(info[0] as u32);
                match version.filter(|v| super::smu_table_bytes(*v).is_some()) {
                    Some(v) => self.smu_version = Some(v),
                    None => {
                        self.smu = None;
                        self.smu_attempt = Some(Instant::now());
                        return None;
                    }
                }
            }
            let module = self.smu.as_ref()?;
            let version = self.smu_version?;
            let bytes = super::smu_table_bytes(version)?;
            // SMU 邮箱偶发拒绝（ERROR_INTERNAL_ERROR）延时 10ms 重试一次。
            if !module.call(b"ioctl_update_pm_table", &[], &mut []) {
                std::thread::sleep(std::time::Duration::from_millis(10));
                if !module.call(b"ioctl_update_pm_table", &[], &mut []) {
                    return None;
                }
            }
            // 只读电压通道覆盖到的表前缀，不整表读+Vec 转换。
            let need_floats = match version {
                0x0062_0105 => 309 + 8,
                0x0062_0205 => 317 + 16,
                _ => 64,
            };
            let cells = (need_floats * 4).min(bytes).div_ceil(8);
            let mut raw = [0u64; 512];
            if !module.call(b"ioctl_read_pm_table", &[], &mut raw[..cells]) {
                return None;
            }
            // u64 格内两 f32 小端排布与表布局一致，直接借用为 f32 切片。
            let table: &[f32] =
                unsafe { std::slice::from_raw_parts(raw.as_ptr().cast::<f32>(), cells * 2) };
            super::smu_core_voltage(version, table)
        }
    }

    // ---- 主板 SuperIO：IT8696E（第 4 阶段）----
    //
    // LpcIO 模块流程（接口事实参考 Argus board 实现与 LHM LpcIO）：
    // select_slot 选槽 → ITE 配置模式解锁序列 → 读芯片 ID(0x20) →
    // find_bars → LDN 4（环境控制器）读 HWM 基址(0x60) → 恢复 LDN 并
    // 退出配置模式。之后经基址+5/+6 索引端口读 HWM 寄存器（只写索引
    // 选择器，绝不写 PWM/风扇曲线/配置寄存器）。未知芯片不乱读：
    // ID 不是 0x8696 直接放弃该槽。固件已留在配置模式的芯片不发解锁
    // 序列、也不退出（Linux it87/Argus 同纪律，避免部分板卡挂死）。
    // 总线访问全程持 Global\Access_ISABUS.HTP.Method（LHM 同款互斥）。

    const IT8696E_ID: u16 = 0x8696;

    pub struct BoardSource {
        module: PawnModule,
        base: u16,
    }

    enum Detect {
        Found(BoardSource),
        /// 槽位有 ITE 芯片但不是 IT8696E。
        NonTarget,
        Absent,
    }

    impl BoardSource {
        /// 返回 (数据源, 是否非目标芯片)。非目标 = 槽位有 ITE 芯片
        /// 但不是 IT8696E，上层据此拉长退避（5 分钟）。
        pub fn load() -> (Option<Self>, bool) {
            let Some(_lock) = BusLock::acquire(r"Global\Access_ISABUS.HTP.Method") else {
                return (None, false);
            };
            let mut non_target = false;
            for (slot, port) in [(0u64, 0x2eu16), (1, 0x4e)] {
                match Self::detect(slot, port) {
                    Detect::Found(source) => return (Some(source), false),
                    Detect::NonTarget => non_target = true,
                    Detect::Absent => {}
                }
            }
            (None, non_target)
        }

        fn detect(slot: u64, port: u16) -> Detect {
            let Some(module) = PawnModule::open(LPCIO_BIN) else {
                return Detect::Absent;
            };
            if !module.call(b"ioctl_select_slot", &[slot], &mut []) {
                return Detect::Absent;
            }
            let config_word = |reg: u8| {
                module
                    .read(b"ioctl_superio_inw", &[reg as u64])
                    .map(|v| v as u16)
            };
            let config_read = |reg: u8| {
                module
                    .read(b"ioctl_superio_inb", &[reg as u64])
                    .and_then(|v| u8::try_from(v).ok())
            };
            let config_write = |reg: u8, value: u8| {
                module.call(b"ioctl_superio_outb", &[reg as u64, value as u64], &mut [])
            };
            let port_write =
                |value: u8| module.call(b"ioctl_pio_outb", &[port as u64, value as u64], &mut []);

            // 已在配置模式（ID 直接可读且为 ITE 86/87xx）则不发解锁序列。
            let left_in_config = config_word(0x20).is_some_and(|id| matches!(id >> 8, 0x86 | 0x87));
            let keyed = !left_in_config;
            if keyed {
                let last = if port == 0x2e { 0x55 } else { 0xaa };
                let mut sent = 0usize;
                for b in [0x87u8, 0x01, 0x55, last] {
                    if !port_write(b) {
                        break;
                    }
                    sent += 1;
                }
                if sent < 4 {
                    // 解锁中途失败：芯片可能已进配置模式，尝试退出；
                    // 一字节都没发出去则什么都不写。
                    if sent > 0 {
                        let _ = config_write(0x02, 0x02);
                    }
                    return Detect::Absent;
                }
            }
            // ID 未确认（读不到/非 ITE）不写恢复/退出寄存器——端口上
            // 可能是别的设备，乱写会打扰它。
            let Some(id) = config_word(0x20).filter(|id| matches!(id >> 8, 0x86 | 0x87)) else {
                return Detect::Absent;
            };
            if id != IT8696E_ID {
                // 非目标 ITE 芯片：我们解锁的就退出配置模式
                // （固件留下的不动），LDN 未改无需恢复。
                if keyed {
                    let _ = config_write(0x02, 0x02);
                }
                return Detect::NonTarget;
            }
            // 目标芯片确认后才读 saved_ldn；读不到不改 LDN、拒绝该槽
            // （只退出我们解锁的配置模式）。
            let Some(saved_ldn) = config_read(0x07) else {
                if keyed {
                    let _ = config_write(0x02, 0x02);
                }
                return Detect::Absent;
            };
            let result = (|| {
                if !module.call(b"ioctl_find_bars", &[], &mut []) || !config_write(0x07, 0x04) {
                    return None;
                }
                // 环境控制器未激活不读。
                if config_read(0x30)? & 1 == 0 {
                    return None;
                }
                let base = config_word(0x60)?;
                let confirm = config_word(0x60)?;
                // 基址两次一致、8 端口对齐、避开固定/PCI 配置端口。
                if base != confirm
                    || !(0x100..=0xfff0).contains(&base)
                    || base & 7 != 0
                    || (0xcf8..=0xcff).contains(&base)
                {
                    return None;
                }
                Some(base)
            })();
            // 恢复 LDN 并退出配置模式（keyed 时）；恢复失败拒绝该槽。
            let mut restored = config_write(0x07, saved_ldn);
            if keyed {
                // ITE 经配置寄存器 0x02 bit1 退出配置模式。
                restored &= config_write(0x02, 0x02);
            }
            let Some(base) = result.filter(|_| restored) else {
                return Detect::Absent;
            };
            let source = Self { module, base };
            // HWM 厂商 ID 校验（0x90/0x7f，LHM 同口径）+ 监控使能位。
            let vendor = source.hwm_byte(0x58);
            let config = source.hwm_byte(0x00);
            match (vendor, config) {
                (Some(v), Some(c)) if matches!(v, 0x90 | 0x7f) && c & 0x10 != 0 => {
                    Detect::Found(source)
                }
                _ => Detect::Absent,
            }
        }

        /// HWM 寄存器读：base+5 写索引、base+6 读数据（只写选择器）。
        fn hwm_byte(&self, register: u8) -> Option<u8> {
            if !self.module.call(
                b"ioctl_pio_outb",
                &[(self.base + 5) as u64, register as u64],
                &mut [],
            ) {
                return None;
            }
            self.module
                .read(b"ioctl_pio_inb", &[(self.base + 6) as u64])
                .and_then(|v| u8::try_from(v).ok())
        }

        pub fn read(&mut self) -> Option<super::BoardReading> {
            let _lock = BusLock::acquire(r"Global\Access_ISABUS.HTP.Method")?;
            // 每轮复核厂商 ID，防基址被其他软件改走后误读。
            if !matches!(self.hwm_byte(0x58)?, 0x90 | 0x7f) {
                return None;
            }
            let mut r = super::BoardReading::default();
            // 只读 VIN0（Vcore，寄存器 0x20）：其余 8 路电压无快照键，
            // 是死数据，不每轮读（结构保留供校准扩展）。
            let (ri, rf) = super::IT8696E_X870_DIVIDERS[0];
            r.voltages[0] = self
                .hwm_byte(0x20)
                .and_then(|raw| super::ite_voltage(raw, ri, rf));
            r.vcore_v = r.voltages[0];
            // 温度基址 0x29：索引 1=PCH(TCHIP)、4=VRM(TVRM)。
            r.chip_c = self.hwm_byte(0x29 + 1).and_then(super::ite_temperature);
            r.vrm_c = self.hwm_byte(0x29 + 4).and_then(super::ite_temperature);
            // 风扇 16 位计数：低字节 0x0d/0x0e、高字节 0x18/0x19。
            let fan = |low: u8, high: u8| {
                let count = u16::from_le_bytes([self.hwm_byte(low)?, self.hwm_byte(high)?]);
                super::ite_fan_rpm(count)
            };
            r.cpu_fan_rpm = fan(0x0d, 0x18);
            r.chassis_fan_rpm = fan(0x0e, 0x19);
            Some(r)
        }
    }

    fn tsc_mhz() -> Option<f64> {
        #[cfg(target_arch = "x86_64")]
        {
            use std::arch::x86_64::__cpuid;
            if __cpuid(0).eax >= 0x15 {
                let v = __cpuid(0x15);
                if v.eax != 0 && v.ebx != 0 && v.ecx != 0 {
                    return super::valid_range(
                        v.ecx as f64 * v.ebx as f64 / v.eax as f64 / 1e6,
                        100.0,
                        10000.0,
                    );
                }
            }
            None
        }
        #[cfg(not(target_arch = "x86_64"))]
        None
    }

    // ---- GPU：NVAPI + NVML 动态加载 ----
    //
    // 温度/显存温度/频率/负载/电压/风扇/显存/核心功耗走 nvapi64.dll
    // （私有驻留 ~0.2MB，接口/结构体事实参考 LHM NvApi.cs 与
    // NvidiaGpu.cs，不复制代码）；整卡功耗与 PCIe 吞吐走 nvml.dll
    // （NVAPI Board 域口径实测偏低、PCIe 无源，2026-12-23 退回
    // NVML，接受其 ~19.7MB 私有驻留）。
    // 动态加载 LoadLibraryExW 限定 System32 防 DLL 劫持；只读，
    // 绝不调用任何 Set* 入口；模块句柄故意不卸载（进程生命周期）。

    use super::GpuReading;
    use std::ffi::c_void;
    use windows::core::{s, w, PCSTR};
    use windows::Win32::Foundation::HMODULE;
    use windows::Win32::System::LibraryLoader::{
        GetProcAddress, LoadLibraryExW, LOAD_LIBRARY_SEARCH_SYSTEM32,
    };

    type Dev = *mut c_void;
    type ApiFn = unsafe extern "C" fn(Dev, *mut u32) -> i32;

    unsafe fn export<F: Copy>(module: HMODULE, name: PCSTR) -> Option<F> {
        let f = unsafe { GetProcAddress(module, name) }?;
        debug_assert_eq!(std::mem::size_of::<F>(), std::mem::size_of_val(&f));
        Some(unsafe { std::mem::transmute_copy(&f) })
    }

    fn load_system32(name: windows::core::PCWSTR) -> Option<HMODULE> {
        unsafe { LoadLibraryExW(name, None, LOAD_LIBRARY_SEARCH_SYSTEM32) }.ok()
    }

    /// ThermalGetSensors 调用：结构 168B（Version/Mask/Reserved[8]/
    /// Temperatures[32]，Q8.8），version=(2<<16)|168。成功返回温度数组。
    fn thermal_call(f: ApiFn, handle: Dev, mask: u32) -> Option<[i32; 32]> {
        let mut words = [0u32; 42];
        words[0] = super::nvapi_version(168, 2);
        words[1] = mask;
        if unsafe { f(handle, words.as_mut_ptr()) } != 0 {
            return None;
        }
        let mut temps = [0i32; 32];
        for (i, t) in temps.iter_mut().enumerate() {
            *t = words[10 + i] as i32;
        }
        Some(temps)
    }

    struct NvApi {
        handle: Dev,
        name: String,
        /// PCI bus（D3DKMT 适配器匹配用；读不到为 u32::MAX）。
        bus: u32,
        volt_rails: Option<ApiFn>,
        power_topology: Option<ApiFn>,
        thermal_sensors: Option<ApiFn>,
        thermal_settings: Option<ApiFn>,
        clock_frequencies: Option<ApiFn>,
        /// GetAllClockFrequencies 可用结构体版本（加载时 1..=3 探测）。
        clock_version: u32,
        dynamic_pstates: Option<ApiFn>,
        usages: Option<ApiFn>,
        fan_coolers: Option<ApiFn>,
        tach_reading: Option<unsafe extern "C" fn(Dev, *mut i32) -> i32>,
        memory_info_ex: Option<unsafe extern "C" fn(Dev, *mut u64) -> i32>,
        /// 热传感器掩码（加载时逐位探测的最大可用掩码，LHM 同法）。
        thermal_mask: u32,
        /// ThermalSettings 连续无温度的下次重试时刻（Blackwell 该
        /// 接口恒回 0，每轮白调；无温度时 60s 才重试一次）。
        thermal_settings_retry: Option<Instant>,
    }

    impl NvApi {
        fn load() -> Option<Self> {
            let module = load_system32(w!("nvapi64.dll"))?;
            unsafe {
                let query: unsafe extern "C" fn(u32) -> *mut c_void =
                    export(module, s!("nvapi_QueryInterface"))?;
                let get = |id: u32| -> Option<*mut c_void> {
                    let p = query(id);
                    (!p.is_null()).then_some(p)
                };
                let api = |id: u32| -> Option<ApiFn> { get(id).map(|p| std::mem::transmute(p)) };
                let init: unsafe extern "C" fn() -> i32 = std::mem::transmute(get(0x0150_E828)?);
                if init() != 0 {
                    return None;
                }
                let enum_gpus: unsafe extern "C" fn(*mut Dev, *mut i32) -> i32 =
                    std::mem::transmute(get(0xE5AC_921F)?);
                let mut handles = [std::ptr::null_mut::<c_void>(); 64];
                let mut count: i32 = 0;
                if enum_gpus(handles.as_mut_ptr(), &mut count) != 0 || count <= 0 {
                    return None;
                }
                // 主卡口径：枚举第一块 NVIDIA（与旧 NVML index 0 一致）。
                let handle = handles[..(count as usize).min(64)]
                    .iter()
                    .copied()
                    .find(|h| !h.is_null())?;
                let bus = api(0x1BE0_B8E5)
                    .and_then(|f| {
                        let mut bus = u32::MAX;
                        (f(handle, &mut bus) == 0).then_some(bus)
                    })
                    .unwrap_or(u32::MAX);
                let mut name = String::new();
                if let Some(get_name) = get(0xCEEE_8E9F) {
                    let get_name: unsafe extern "C" fn(Dev, *mut u8) -> i32 =
                        std::mem::transmute(get_name);
                    let mut buf = [0u8; 64];
                    if get_name(handle, buf.as_mut_ptr()) == 0 {
                        let end = buf.iter().position(|&c| c == 0).unwrap_or(buf.len());
                        name = String::from_utf8_lossy(&buf[..end]).trim().to_string();
                    }
                }
                let thermal_sensors = api(0x65FE_3AAD);
                // 逐位探测最大可用掩码：单 bit 成功则继续，失败后掩码
                // 为已成功 bit 的全集（mask-1），与 LHM 探测法一致。
                let mut thermal_mask = 0u32;
                if let Some(f) = thermal_sensors {
                    for bit in 0..32 {
                        let mask = 1u32 << bit;
                        if thermal_call(f, handle, mask).is_some() {
                            thermal_mask = if bit == 31 { u32::MAX } else { mask };
                        } else {
                            thermal_mask = mask - 1;
                            break;
                        }
                    }
                }
                let clock_frequencies = api(0xDCB6_16C3);
                // 时钟结构体版本 1..=3 逐个试（LHM 同法），首个成功
                // 且有 Graphics 域读数的版本固定下来。
                let mut clock_version = 0u32;
                if let Some(f) = clock_frequencies {
                    for version in 1..=3u32 {
                        let mut words = [0u32; 66];
                        words[0] = super::nvapi_version(264, version);
                        if f(handle, words.as_mut_ptr()) == 0
                            && super::clock_domain_mhz(&words, 0).is_some()
                        {
                            clock_version = version;
                            break;
                        }
                    }
                }
                Some(Self {
                    handle,
                    name,
                    bus,
                    volt_rails: api(0x465F_9BCF),
                    power_topology: api(0xEDCF_624E), // LHM 字面量 0x0EDCF624E，末位 E 不能丢
                    thermal_sensors,
                    thermal_settings: api(0xE364_0A56),
                    clock_frequencies,
                    clock_version,
                    dynamic_pstates: api(0x60DE_D2ED),
                    usages: api(0x189A_1FDF),
                    fan_coolers: api(0x35AE_D5E8),
                    tach_reading: get(0x5F60_8315).map(|p| std::mem::transmute(p)),
                    memory_info_ex: get(0xC059_9498).map(|p| std::mem::transmute(p)),
                    thermal_mask,
                    thermal_settings_retry: None,
                })
            }
        }

        /// 通用结构体调用：words[0] 写 version，成功返回整表。
        fn call<const N: usize>(
            &self,
            f: Option<ApiFn>,
            size: usize,
            version: u32,
        ) -> Option<[u32; N]> {
            let f = f?;
            let mut words = [0u32; N];
            words[0] = super::nvapi_version(size, version);
            (unsafe { f(self.handle, words.as_mut_ptr()) } == 0).then_some(words)
        }

        fn thermal_temps(&self) -> Option<[i32; 32]> {
            let f = self.thermal_sensors?;
            if self.thermal_mask == 0 {
                return None;
            }
            thermal_call(f, self.handle, self.thermal_mask)
        }

        fn read(&mut self) -> GpuReading {
            let mut r = GpuReading::default();
            // 温度：ThermalSettings（68B v2，target=All(15) 需第二参，
            // 走专用签名）；Blackwell 该接口可能回 0，回退热传感器[1]
            // （LHM 同处理）。
            let settings_due = self
                .thermal_settings_retry
                .is_none_or(|at| Instant::now() >= at);
            if settings_due {
                if let Some(f) = self.thermal_settings {
                    let f: unsafe extern "C" fn(Dev, i32, *mut u32) -> i32 =
                        unsafe { std::mem::transmute(f) };
                    let mut words = [0u32; 17];
                    words[0] = super::nvapi_version(68, 2);
                    words[1] = 3;
                    if unsafe { f(self.handle, 15, words.as_mut_ptr()) } == 0 {
                        r.temp_c = super::thermal_settings_core_temp(&words);
                    }
                }
                if r.temp_c.is_none() {
                    self.thermal_settings_retry =
                        Some(Instant::now() + std::time::Duration::from_secs(60));
                }
            }
            let temps = self.thermal_temps();
            if r.temp_c.is_none() {
                if let Some(t) = &temps {
                    r.temp_c = t
                        .get(1)
                        .map(|v| *v as f64 / 256.0)
                        .filter(|v| (1.0..250.0).contains(v));
                }
            }
            if let Some(t) = &temps {
                r.mem_temp_c = super::thermal_sensors_mem_temp(&self.name, t);
            }
            // 频率：Graphics=0 / Memory=4 域，kHz→MHz；合理性钳制
            // 核心 ≤10GHz、显存 ≤40GHz，垃圾值弃。
            if self.clock_version > 0 {
                if let Some(words) =
                    self.call::<66>(self.clock_frequencies, 264, self.clock_version)
                {
                    r.clock_mhz = super::clock_domain_mhz(&words, 0).filter(|v| *v <= 10_000.0);
                    r.mem_clock_mhz = super::clock_domain_mhz(&words, 4).filter(|v| *v <= 40_000.0);
                }
            }
            // 负载：DynamicPstatesInfoEx（72B v1）Gpu 域，回退
            // GetUsages（136B v1）。
            r.util_pct = self
                .call::<18>(self.dynamic_pstates, 72, 1)
                .and_then(|w| super::dynamic_pstate_util(&w, 0))
                .or_else(|| {
                    self.call::<34>(self.usages, 136, 1)
                        .and_then(|w| super::usages_util(&w, 0))
                });
            // 核心功耗：PowerTopology（72B v1）Gpu 域；Board 域只
            // 暂存 power_w 作 NVML 缺失回退（GpuSource 优先 NVML）。
            if let Some(words) = self.call::<18>(self.power_topology, 72, 1) {
                let (board, gpu) = super::power_topology_watts(&words);
                r.core_power_w = gpu;
                r.power_w = board.or(gpu);
            }
            // 电压：VoltRails 76B v1，µV 在 word[10]/[11]。
            if let Some(words) = self.call::<19>(self.volt_rails, 76, 1) {
                r.voltage_v = super::volt_rails_volts(words[10], words[11]);
            }
            // 风扇：FanCoolersStatus（1704B v1）前两项 RPM；无此
            // 接口/计数 0 时回退 TachReading 单风扇。
            if let Some(words) = self.call::<426>(self.fan_coolers, 1704, 1) {
                let (fan1, fan2) = super::fan_coolers_rpm(&words);
                r.fan1_rpm = fan1;
                r.fan2_rpm = fan2;
            }
            if r.fan1_rpm.is_none() {
                if let Some(f) = self.tach_reading {
                    let mut rpm = 0i32;
                    if unsafe { f(self.handle, &mut rpm) } == 0 && (0..20_000).contains(&rpm) {
                        r.fan1_rpm = Some(rpm as f64);
                    }
                }
            }
            // 显存：MemoryInfoEx（80B v1，字节）。
            if let Some(f) = self.memory_info_ex {
                let mut words = [0u64; 10];
                words[0] = super::nvapi_version(80, 1) as u64;
                if unsafe { f(self.handle, words.as_mut_ptr()) } == 0 {
                    if let Some((used, free, pct)) = super::memory_info_ex(&words) {
                        r.vram_used_mib = Some(used);
                        r.vram_free_mib = Some(free);
                        r.vram_pct = Some(pct);
                    }
                }
            }
            r
        }
    }

    /// NVML 最小绑定：只取整卡功耗与 PCIe 吞吐（其余键 NVAPI）。
    /// 按 PCI bus 与 NVAPI 主卡匹配，匹配不到取 index 0。
    struct Nvml {
        device: Dev,
        power_usage: Option<unsafe extern "C" fn(Dev, *mut u32) -> i32>,
        pcie_throughput: Option<unsafe extern "C" fn(Dev, u32, *mut u32) -> i32>,
    }

    impl Nvml {
        fn load(want_bus: u32) -> Option<Self> {
            #[repr(C)]
            #[derive(Default)]
            struct PciInfo {
                bus_id_legacy: [u8; 16],
                domain: u32,
                bus: u32,
                device: u32,
                pci_device_id: u32,
                pci_sub_system_id: u32,
                bus_id: [u8; 32],
            }
            let module = load_system32(w!("nvml.dll"))?;
            unsafe {
                let init: unsafe extern "C" fn() -> i32 = export(module, s!("nvmlInit_v2"))?;
                if init() != 0 {
                    return None;
                }
                let count: unsafe extern "C" fn(*mut u32) -> i32 =
                    export(module, s!("nvmlDeviceGetCount_v2"))?;
                let by_index: unsafe extern "C" fn(u32, *mut Dev) -> i32 =
                    export(module, s!("nvmlDeviceGetHandleByIndex_v2"))?;
                let pci_info: Option<unsafe extern "C" fn(Dev, *mut PciInfo) -> i32> =
                    export(module, s!("nvmlDeviceGetPciInfo_v3"));
                let mut n = 0u32;
                if count(&mut n) != 0 || n == 0 || n > 64 {
                    return None;
                }
                let mut chosen: Dev = std::ptr::null_mut();
                for i in 0..n {
                    let mut device: Dev = std::ptr::null_mut();
                    if by_index(i, &mut device) != 0 || device.is_null() {
                        continue;
                    }
                    if chosen.is_null() {
                        chosen = device;
                    }
                    if want_bus != u32::MAX {
                        if let Some(f) = pci_info {
                            let mut pci = PciInfo::default();
                            if f(device, &mut pci) == 0 && pci.bus == want_bus {
                                chosen = device;
                                break;
                            }
                        }
                    } else {
                        break;
                    }
                }
                if chosen.is_null() {
                    return None;
                }
                Some(Self {
                    device: chosen,
                    power_usage: export(module, s!("nvmlDeviceGetPowerUsage")),
                    pcie_throughput: export(module, s!("nvmlDeviceGetPcieThroughput")),
                })
            }
        }

        /// 整卡功耗 W（mW→W，合理性钳制 ≤2000W）。
        fn power_w(&self) -> Option<f64> {
            let f = self.power_usage?;
            let mut mw = 0u32;
            (unsafe { f(self.device, &mut mw) } == 0 && mw <= 2_000_000).then(|| mw as f64 / 1000.0)
        }

        /// PCIe 收(0)/发(1) KB/s（每次调用驱动内约 20ms 观察窗，
        /// 500ms 轮询可接受）。
        fn pcie_kbs(&self, counter: u32) -> Option<f64> {
            let f = self.pcie_throughput?;
            let mut v = 0u32;
            (unsafe { f(self.device, counter, &mut v) } == 0).then_some(v as f64)
        }
    }

    pub struct GpuSource {
        nvapi: NvApi,
        nvml: Option<Nvml>,
        /// NVML 加载失败时刻（30s 限频重试，不影响其余 GPU 键）。
        nvml_attempt: Option<Instant>,
    }

    impl GpuSource {
        pub fn load() -> Option<Self> {
            let nvapi = NvApi::load()?;
            let nvml = Nvml::load(nvapi.bus);
            Some(Self {
                nvapi,
                nvml,
                nvml_attempt: Some(Instant::now()),
            })
        }

        pub fn read(&mut self) -> Option<GpuReading> {
            let mut r = self.nvapi.read();
            if self.nvml.is_none()
                && self
                    .nvml_attempt
                    .is_none_or(|at| at.elapsed() >= std::time::Duration::from_secs(30))
            {
                self.nvml_attempt = Some(Instant::now());
                self.nvml = Nvml::load(self.nvapi.bus);
            }
            if let Some(nvml) = &self.nvml {
                // 整卡功耗/PCIe 以 NVML 为准覆盖 NVAPI 回退值。
                if let Some(w) = nvml.power_w() {
                    r.power_w = Some(w);
                }
                r.pcie_rx_kbs = nvml.pcie_kbs(0);
                r.pcie_tx_kbs = nvml.pcie_kbs(1);
            }
            // 核心项全失败视为 GPU 丢失，上层丢弃数据源下轮重枚举。
            (r.temp_c.is_some() || r.power_w.is_some() || r.util_pct.is_some()).then_some(r)
        }
    }

    // ---- 内存条温度：SMBus SPD5118（DDR5）/ TSOD（DDR4）----
    //
    // 只读 JEDEC 温度/身份寄存器，绝不写总线、不切 EEPROM 页、不切
    // AMD 控制器端口（port_sel 只以 -1 查询且必须为 0 才读，Argus
    // 同纪律）。地址/寄存器/换算事实参考 Argus 与 LHM；模块为
    // PawnIO.Modules 官方签名版（LGPL，见 NOTICE.md）。

    pub struct DimmSource {
        module: PawnModule,
        intel: bool,
        /// 已识别传感器 (地址, 是否 SPD5118 hub)，按地址升序 = TDIMM 序。
        sensors: Vec<(u8, bool)>,
    }

    impl DimmSource {
        pub fn load() -> Option<Self> {
            let (intel, family, _model) = cpu_identity()?;
            if !(intel && family == 6 || !intel && (0x17..=0x1a).contains(&family)) {
                return None;
            }
            let _pci = BusLock::acquire(r"Global\Access_PCI")?;
            let module = PawnModule::open(if intel {
                SMBUS_I801_BIN
            } else {
                SMBUS_PIIX4_BIN
            })?;
            // ioctl_identity 输出 3 格：[?, 0x0b00(AMD), PCI vendor:device]。
            let mut identity = [0u64; 3];
            if !module.call(b"ioctl_identity", &[], &mut identity) {
                return None;
            }
            let pci = identity[2] as u32;
            let ok = if intel {
                pci & 0xffff == 0x8086
            } else {
                identity[1] == 0x0b00 && pci == 0x790b_1022
            };
            if !ok {
                return None;
            }
            let mut source = Self {
                module,
                intel,
                sensors: Vec::new(),
            };
            source.scan();
            (!source.sensors.is_empty()).then_some(source)
        }

        /// SMBus 读：ioctl_smbus_xfer [地址, 1=读, 命令, 协议 2=byte/3=word]。
        fn bus_read(&self, address: u8, command: u8, protocol: u64) -> Option<u16> {
            let mut out = [0u64; 1];
            if !self.module.call(
                b"ioctl_smbus_xfer",
                &[address as u64, 1, command as u64, protocol],
                &mut out,
            ) {
                return None;
            }
            let v = u16::try_from(out[0]).ok()?;
            (protocol == 3 || v <= 255).then_some(v)
        }

        fn identify_hub(&self, address: u8) -> bool {
            // SPD5118：MR0/1 设备类型 0x5118（word 读需字节交换），
            // MR3 厂商 ID 奇偶校验，MR5 能力位、MR2 配置位。
            let word = |reg| self.bus_read(address, reg, 3).map(u16::swap_bytes);
            if word(0) != Some(0x5118) {
                return false;
            }
            let Some(raw) = self.bus_read(address, 3, 3) else {
                return false;
            };
            let [bank, id] = raw.to_le_bytes();
            if bank.count_ones() % 2 != 1 || id.count_ones() % 2 != 1 || matches!(id & 127, 0 | 127)
            {
                return false;
            }
            matches!(self.bus_read(address, 5, 2), Some(c) if c & 0xfe == 2)
                && matches!(self.bus_read(address, 2, 2), Some(c) if c & 0xc1 == 0)
        }

        fn identify_tsod(&self, address: u8) -> bool {
            // TSE2004 类：能力寄存器高字节 0x22、已知厂商 ID、配置位。
            let word = |reg| self.bus_read(address, reg, 3).map(u16::swap_bytes);
            matches!(word(7), Some(v) if v >> 8 == 0x22)
                && matches!(
                    word(6),
                    Some(0x1114 | 0x1c68 | 0x00b3 | 0x0054 | 0x1b09 | 0x1c85 | 0x104a)
                )
                && matches!(word(0), Some(v) if v & 0xff62 == 0x62)
        }

        fn scan(&mut self) {
            let Some(_lock) = BusLock::acquire(r"Global\Access_SMBUS.HTP.Method") else {
                return;
            };
            if !self.port_ok() {
                return;
            }
            for address in 0x50..=0x57u8 {
                if self.identify_hub(address) {
                    self.sensors.push((address, true));
                }
            }
            if self.sensors.is_empty() {
                for address in 0x18..=0x1fu8 {
                    if self.identify_tsod(address) {
                        self.sensors.push((address, false));
                    }
                }
            }
            self.sensors.sort_unstable();
        }

        /// AMD 控制器端口查询（-1 只查不切）：不在 0 号端口就不读，
        /// 绝不切换（会打扰其他监控软件/固件）。
        fn port_ok(&self) -> bool {
            self.intel || self.module.read(b"ioctl_piix4_port_sel", &[u64::MAX]) == Some(0)
        }

        /// 每槽位定长占位：失败槽为 None，不左移（TDIMM 序号与
        /// 物理槽位对应不漂移）。整轮不可读（锁/端口）返回空表，
        /// 上层沿用缓存至过期。
        pub fn read(&mut self) -> Vec<Option<f64>> {
            let Some(_lock) = BusLock::acquire(r"Global\Access_SMBUS.HTP.Method") else {
                return Vec::new();
            };
            if !self.port_ok() {
                return Vec::new();
            }
            self.sensors
                .iter()
                .map(|&(address, hub)| {
                    if hub {
                        // MR26 bit0 = 温度传感器关断；MR49/50 温度 word。
                        if self.bus_read(address, 0x1a, 2)? & 1 != 0 {
                            return None;
                        }
                        let v = self.bus_read(address, 0x31, 3)?;
                        let [lo, hi] = v.to_le_bytes();
                        super::spd5118_temp_c(lo, hi)
                    } else {
                        // 配置寄存器保留位/关断位非零不读；温度 reg 5。
                        if self.bus_read(address, 1, 3)?.swap_bytes() & 0xf920 != 0 {
                            return None;
                        }
                        super::tsod_temp_c(self.bus_read(address, 5, 3)?.swap_bytes())
                    }
                })
                .collect()
        }
    }
}
#[cfg(not(windows))]
mod win {
    use super::{DiskRow, NicRow};
    use std::collections::HashMap;
    pub fn pawnio_driver_present() -> bool {
        false
    }
    pub fn install_pawnio_if_missing() {}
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
    pub fn disk_rows(_refresh: bool) -> Vec<DiskRow> {
        Vec::new()
    }
    pub fn disk_temperature_for(
        _number: u32,
        _bus: u32,
        _preferred: Option<super::DiskTempPath>,
    ) -> (Option<f64>, Option<super::DiskTempPath>) {
        (None, None)
    }
    pub fn board_model_string() -> Option<String> {
        None
    }
    pub fn diag_board() -> String {
        "board: windows only\n".into()
    }
    pub fn diag_gpu() -> String {
        "gpu: windows only\n".into()
    }
    pub fn is_admin() -> bool {
        false
    }
    pub fn process_cpu_ms() -> Option<u64> {
        None
    }
    pub fn diag_disks() -> String {
        "diag-disks: windows only\n".into()
    }
    pub struct CpuSource;
    impl CpuSource {
        pub fn load() -> (Option<Self>, &'static str) {
            (None, "unknown")
        }
        pub fn read(&mut self, _need_voltage: bool) -> Option<super::CpuReading> {
            None
        }
    }

    pub struct GpuSource;
    impl GpuSource {
        pub fn load() -> Option<Self> {
            None
        }
        pub fn read(&mut self) -> Option<super::GpuReading> {
            None
        }
    }

    pub struct BoardSource;
    impl BoardSource {
        pub fn load() -> (Option<Self>, bool) {
            (None, false)
        }
        pub fn read(&mut self) -> Option<super::BoardReading> {
            None
        }
    }

    pub struct DimmSource;
    impl DimmSource {
        pub fn load() -> Option<Self> {
            None
        }
        pub fn read(&mut self) -> Vec<Option<f64>> {
            Vec::new()
        }
    }
}

use win::{
    cpu_clock_mhz, cpu_times, disk_letters, disk_rows, is_admin, memory_mb, nic_rows, primary_ip,
    uptime_secs,
};

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn env_flag_only_one_is_on() {
        assert!(env_flag(Some("1")));
        assert!(!env_flag(Some("0")));
        assert!(!env_flag(Some("true")));
        assert!(!env_flag(None));
    }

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
        // dt 窗口 0.05–5s：超窗（暂停恢复长时平均/过短）填 0
        assert_eq!(counter_rate(100, 300, 0.04), 0.0);
        assert_eq!(counter_rate(100, 300, 5.0), 40.0);
        assert_eq!(counter_rate(100, 300, 60.0), 0.0);
        assert!(rate_dt_ok(0.05) && rate_dt_ok(5.0));
        assert!(!rate_dt_ok(0.049) && !rate_dt_ok(5.01));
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
        // 同级按字符串序（sidecar ThenBy Ordinal）：.10 在 .2 前
        assert_eq!(
            pick_primary_ip(&[[192, 168, 1, 2], [192, 168, 1, 10]]),
            Some([192, 168, 1, 10])
        );
        // 等级优先于字符串序
        assert_eq!(
            pick_primary_ip(&[[10, 0, 0, 2], [192, 168, 1, 2]]),
            Some([192, 168, 1, 2])
        );
        assert_eq!(pick_primary_ip(&[]), None);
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
        // 固定键序与 sidecar MapSensors 一致（帧键在 IP 后、动态键在状态键之前）。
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
        // 帧键由 ETW 产出（非 Windows stub 回落 "0"，sidecar 无帧口径）。
        assert_eq!(snap.get("SRTSSFPS"), Some("0"));
        assert_eq!(snap.get("SFRAMETIME"), Some("0"));
        assert_eq!(snap.get("SGPUBUSY"), Some("0"));
        assert_eq!(snap.get("SGPULATENCY"), Some("0"));
        assert_eq!(snap.get("SCPUBUSY"), Some("0"));
        assert_eq!(keys[keys.len() - 2], "__admin");
        assert_eq!(keys[keys.len() - 1], "__pawnio_status");
        // 缺失口径
        assert_eq!(snap.get("VCPU"), Some("--"));
        assert_eq!(snap.get("TCHIP"), Some("--"));
        assert_eq!(snap.get("TDIMM1"), Some(""));
        // 无 GPU 时 SPCIE 为 "0"（sidecar else 分支），非 "0.00"
        assert_eq!(snap.get("SPCIE1RX"), Some("0"));
        assert_eq!(snap.get("SPCIE1TX"), Some("0"));
        // 首轮无 CPU 负载数据填 "0"
        assert_eq!(snap.get("SCPUUTI"), Some("0"));
        assert_eq!(snap.get("SCPUMAX"), Some("0"));
    }

    #[test]
    fn gpu_formatting_matches_sidecar() {
        // 无 GPU：15 键全缺失口径，键序与 sidecar 一致。
        let none = gpu_values(None);
        assert_eq!(none.len(), 15);
        assert_eq!(none[0], ("TGPU1", "0".into()));
        assert_eq!(none[8], ("SPCIE1RX", "0".into()));
        assert_eq!(none[14].0, "SFREEVEM");

        let r = GpuReading {
            name: "NVIDIA GeForce RTX 5070 Ti".into(),
            temp_c: Some(45.0),
            mem_temp_c: Some(255.0), // 无效值过滤
            util_pct: Some(0.0),     // sidecar: <=0 显示 "0"
            vram_pct: Some(37.26),
            clock_mhz: Some(2617.0),
            mem_clock_mhz: Some(14001.0),
            power_w: Some(42.36),
            core_power_w: Some(13.04),
            pcie_rx_kbs: Some(1536.0), // KB/s → 1.50 MB/s
            pcie_tx_kbs: Some(0.0),
            voltage_v: Some(0.9154),
            fan1_rpm: Some(0.0), // 停转显示 "0"
            fan2_rpm: Some(1234.0),
            vram_used_mib: Some(6144.4),
            vram_free_mib: Some(10240.6),
        };
        assert!(!r.name.is_empty());
        let v = gpu_values(Some(&r));
        let get = |k: &str| v.iter().find(|(n, _)| *n == k).unwrap().1.as_str();
        assert_eq!(get("TGPU1"), "45");
        assert_eq!(get("TGPU1MEM"), "0");
        assert_eq!(get("SGPU1UTI"), "0");
        assert_eq!(get("SVMEMUSAGE"), "37.3");
        assert_eq!(get("SGPU1CLK"), "2617");
        assert_eq!(get("PGPU1"), "42.4");
        assert_eq!(get("PGPU1CORE"), "13.0");
        assert_eq!(get("SPCIE1RX"), "1.50");
        assert_eq!(get("SPCIE1TX"), "0.00");
        assert_eq!(get("VGPU1"), "0.915");
        assert_eq!(get("DGPU1"), "0");
        assert_eq!(get("DGPU1GPU2"), "1234");
        assert_eq!(get("SUSEDVMEM"), "6144");
        assert_eq!(get("SFREEVEM"), "10241");
        // 银行家舍入：6144.5→6144（偶数），6145.5→6146
        let mut r2 = r.clone();
        r2.vram_used_mib = Some(6144.5);
        r2.vram_free_mib = Some(6145.5);
        let v2 = gpu_values(Some(&r2));
        let get2 = |k: &str| v2.iter().find(|(n, _)| *n == k).unwrap().1.as_str();
        assert_eq!(get2("SUSEDVMEM"), "6144");
        assert_eq!(get2("SFREEVEM"), "6146");
    }

    #[test]
    fn cpu_conversions() {
        // Tctl: 60°C = 480*0.125, raw 高位; -49 档 bit19
        assert_eq!(amd_tctl_c(480 << 21), Some(60.0));
        assert_eq!(amd_tctl_c((992 << 21) | (1 << 19)), Some(75.0));
        assert_eq!(amd_tctl_c(0), None);
        assert_eq!(amd_tctl_c(u32::MAX), None);
        // 能量: ESU=16 -> 1/65536 J; 1 秒 65536 计数 = 1W; 回绕
        assert_eq!(amd_energy_unit(16 << 8), 1.0 / 65536.0);
        assert_eq!(energy_watts(0, 65536, 1.0, 1.0 / 65536.0), Some(1.0));
        assert_eq!(energy_watts(u32::MAX - 99, 100, 1.0, 0.125), Some(25.0));
        assert_eq!(energy_watts(0, 100, 0.01, 0.125), None);
        // APERF: 1 秒 5.5e9 周期 = 5500MHz
        assert_eq!(aperf_mhz(0, 5_500_000_000, 1.0), Some(5500.0));
        assert_eq!(aperf_mhz(100, 50, 1.0), None);
        // 请求频率: Zen5 FID 1100*0.05*100; Zen4 2*180/8*100
        assert_eq!(amd_clock_mhz(0x1a, 1100, 100.0), Some(5500.0));
        assert_eq!(amd_clock_mhz(0x19, 180 | (8 << 8), 100.0), Some(4500.0));
        assert_eq!(amd_clock_mhz(0x19, 180, 100.0), None);
    }

    #[test]
    fn smu_voltage_exact_version_only() {
        assert_eq!(smu_table_bytes(0x0062_0105), Some(1828));
        assert_eq!(smu_table_bytes(0x0062_9999), None);
        // 9800X3D 单 CCD: 每核通道 base=309 共 8 路, 均值
        let mut table = vec![0f32; 457];
        for i in 0..8 {
            table[309 + i] = 1.02;
        }
        assert_eq!(smu_core_voltage(0x0062_0105, &table), Some(1.02f32 as f64));
        // 熔断通道为 0 被过滤, 有效不足半数不可信
        table[309] = 0.0;
        table[310] = 0.0;
        assert!(smu_core_voltage(0x0062_0105, &table).is_some());
        for i in 0..6 {
            table[309 + i] = 0.0;
        }
        assert_eq!(smu_core_voltage(0x0062_0105, &table), None);
        // SVI3 块版本: rail0 实测电压在块偏移+4
        let mut t2 = vec![0f32; 613];
        t2[(192 + 4) / 4] = 1.21;
        assert_eq!(smu_core_voltage(0x0062_1202, &t2), Some(1.21f32 as f64));
        // 未知版本绝不套布局
        assert_eq!(smu_core_voltage(0x0062_9999, &t2), None);
        assert_eq!(smu_core_voltage(0x0062_0105, &[]), None);
    }

    #[test]
    fn gpu_mem_temp_and_disk_dimm_decoders() {
        // Blackwell：Hot Spot 恒 0，显存结温 [2]（56°C = 56*256）。
        let mut temps = [0i32; 32];
        temps[1] = 44 * 256;
        temps[2] = 56 * 256;
        assert_eq!(
            thermal_sensors_mem_temp("NVIDIA GeForce RTX 5070 Ti", &temps),
            Some(56.0)
        );
        // RTX 40：Hot Spot [1] 优先于显存结温 [7]。
        temps[7] = 70 * 256;
        assert_eq!(
            thermal_sensors_mem_temp("NVIDIA GeForce RTX 4070", &temps),
            Some(44.0)
        );
        assert_eq!(thermal_sensors_mem_temp("RTX 5070 Ti", &[0; 32]), None);
        // 含 Blackwell 子串即按 Blackwell 索引（工作站卡名）
        assert_eq!(
            thermal_sensors_mem_temp("NVIDIA RTX PRO 6000 Blackwell Workstation Edition", &temps),
            Some(56.0)
        );

        // NVMe 健康日志：42°C = 315.15K，u16 小端在偏移 1。
        let mut log = vec![0u8; 512];
        log[1..3].copy_from_slice(&315u16.to_le_bytes());
        assert_eq!(nvme_health_temp_c(&log).map(|t| t.round()), Some(42.0));
        assert_eq!(nvme_health_temp_c(&[0u8; 512]), None);

        // ATA SMART：属性 194 raw=36，末字节补校验和使总和 ≡0。
        let mut sector = vec![0u8; 512];
        sector[2] = 194;
        sector[2 + 5] = 36;
        sector[511] = 0u8.wrapping_sub(sector[..511].iter().fold(0u8, |a, b| a.wrapping_add(*b)));
        assert_eq!(ata_smart_temp_c(&sector), Some(36.0));
        // 校验和不对的扇区不解析
        sector[511] = sector[511].wrapping_add(1);
        assert_eq!(ata_smart_temp_c(&sector), None);
        assert_eq!(ata_smart_temp_c(&[0u8; 512]), None);

        // SPD5118：36.75°C = 147 个 0.25 步进，word = 147<<2。
        let word = (147u16) << 2;
        let [lo, hi] = word.to_le_bytes();
        assert_eq!(spd5118_temp_c(lo, hi), Some(36.75));
        assert_eq!(spd5118_temp_c(0xff, 0xff), None);
        // TSOD：42.5°C = 680 个 0.0625 步进。
        assert_eq!(tsod_temp_c(680), Some(42.5));
    }

    #[test]
    fn board_conversions() {
        // Vcore: raw 85 * 0.012 = 1.020V (sidecar 实测口径), 无分压
        assert_eq!(ite_voltage(85, 0.0, 1.0), Some(85.0 * 0.012));
        // +12V: raw 167*0.012=2.004, *(1+5/1)=12.024
        let v12 = ite_voltage(167, 5.0, 1.0).unwrap();
        assert!((v12 - 12.024).abs() < 1e-9);
        // +3.3V: raw 167, *(1+6.49/10)
        let v33 = ite_voltage(167, 6.49, 10.0).unwrap();
        assert!((v33 - 2.004 * 1.649).abs() < 1e-9);
        assert_eq!(ite_voltage(0, 0.0, 1.0), None);
        assert_eq!(ite_voltage(85, 0.0, 0.0), None);
        assert_eq!(IT8696E_X870_DIVIDERS.len(), 9);
        assert_eq!(IT8696E_X870_DIVIDERS[0], (0.0, 1.0));
        // 温度: 有符号, 0/127/负值无效
        assert_eq!(ite_temperature(45), Some(45.0));
        assert_eq!(ite_temperature(0), None);
        assert_eq!(ite_temperature(127), None);
        assert_eq!(ite_temperature(0xff), None);
        // 风扇: count 562 -> 1.35e6/1124; 停转 0; 噪声 None
        assert_eq!(ite_fan_rpm(562), Some(1_350_000.0 / 1124.0));
        assert_eq!(ite_fan_rpm(0xffff), Some(0.0));
        assert_eq!(ite_fan_rpm(0x3f), None);
        assert_eq!(ite_fan_rpm(0), None);
    }

    #[test]
    fn nvapi_parsing() {
        assert_eq!(nvapi_version(76, 1), (1 << 16) | 76);
        assert_eq!(volt_rails_volts(915_000, 0), Some(0.915));
        assert_eq!(volt_rails_volts(0, 0), None);
        assert_eq!(volt_rails_volts(9_999_999, 0), None);
        // version, count=2, [Gpu,0,13040,0], [Board,0,42360,0]
        let words = [0, 2, 0, 0, 13_040, 0, 1, 0, 42_360, 0];
        assert_eq!(power_topology_watts(&words), (Some(42.36), Some(13.04)));
        // 功耗垃圾值（>2000W）钳制为无数据
        assert_eq!(
            power_topology_watts(&[0, 1, 0, 0, 9_999_999, 0]),
            (None, None)
        );
        assert_eq!(power_topology_watts(&[0, 0]), (None, None));
        assert_eq!(power_topology_watts(&[]), (None, None));
        // ThermalSettings: count=2, [..,55,Memory=2],[..,47,Gpu=1]
        let thermal = [0, 2, 1, 0, 100, 55, 2, 1, 0, 100, 47, 1];
        assert_eq!(thermal_settings_core_temp(&thermal), Some(47.0));
        assert_eq!(thermal_settings_core_temp(&[0, 1, 1, 0, 100, 0, 1]), None);
        // Clocks: Graphics 637MHz, Memory 14001MHz（kHz）
        let mut clocks = [0u32; 66];
        clocks[2] = 1;
        clocks[3] = 637_000;
        clocks[10] = 1;
        clocks[11] = 14_001_000;
        assert_eq!(clock_domain_mhz(&clocks, 0), Some(637.0));
        assert_eq!(clock_domain_mhz(&clocks, 4), Some(14001.0));
        clocks[2] = 0;
        assert_eq!(clock_domain_mhz(&clocks, 0), None);
        // Util: DynamicPstates / Usages
        assert_eq!(dynamic_pstate_util(&[0, 0, 1, 37], 0), Some(37.0));
        assert_eq!(dynamic_pstate_util(&[0, 0, 0, 37], 0), None);
        assert_eq!(usages_util(&[0, 0, 1, 42, 0, 0], 0), Some(42.0));
        // FanCoolers: count=2, rpm 0（停转保留）/1538
        let mut fans = [0u32; 426];
        fans[1] = 2;
        fans[11] = 0;
        fans[10 + 13 + 1] = 1538;
        assert_eq!(fan_coolers_rpm(&fans), (Some(0.0), Some(1538.0)));
        assert_eq!(fan_coolers_rpm(&[0, 0]), (None, None));
        // MemoryInfoEx: total 16GiB, currentAvailable 13GiB
        let gib = 1u64 << 30;
        let mem = [0, 16 * gib, 0, 0, 0, 13 * gib];
        assert_eq!(memory_info_ex(&mem), Some((3072.0, 13312.0, 18.75)));
        assert_eq!(memory_info_ex(&[0, 0]), None);
    }

    #[test]
    fn pawn_whitelist_dmi_and_bus_rules() {
        assert!(pawn_function_allowed(b"ioctl_read_msr"));
        assert!(pawn_function_allowed(b"ioctl_superio_outb"));
        assert!(!pawn_function_allowed(b"ioctl_write_msr"));
        assert!(!pawn_function_allowed(b""));
        assert_eq!(PAWN_FUNCTIONS.len(), 15);

        assert!(dmi_board_matches("X870 AORUS ELITE WIFI7"));
        assert!(dmi_board_matches("x870 aorus elite wifi7 ice"));
        assert!(dmi_board_matches("X870E AORUS ELITE WIFI7"));
        assert!(dmi_board_matches("X870-AORUS-ELITE-WIFI7"));
        assert!(!dmi_board_matches("X870E AORUS MASTER"));
        assert!(!dmi_board_matches("B650 AORUS ELITE AX"));
        assert!(!dmi_board_matches(""));

        // 未知/USB/NVMe 不发 ATA pass-through，ATA 类总线可发
        assert!(!bus_allows_ata_passthrough(0));
        assert!(!bus_allows_ata_passthrough(7));
        assert!(!bus_allows_ata_passthrough(17));
        assert!(bus_allows_ata_passthrough(11));
        assert!(bus_allows_ata_passthrough(3));
    }

    #[test]
    fn pawnio_status_or_of_three_sources() {
        let mut c = Collector::new();
        // 开关关时 disabled；打开后三路取或。
        KERNEL_SENSORS.store(false, std::sync::atomic::Ordering::SeqCst);
        assert_eq!(c.pawnio_status(), "disabled");
        KERNEL_SENSORS.store(true, std::sync::atomic::Ordering::SeqCst);
        assert_eq!(c.pawnio_status(), "unknown");
        c.pawnio_cpu = Some(false);
        assert_eq!(c.pawnio_status(), "missing");
        // 主板/DIMM 任一路证明已装即 installed，不被 CPU 路覆盖回退
        c.pawnio_board = true;
        assert_eq!(c.pawnio_status(), "installed");
        c.pawnio_board = false;
        c.pawnio_dimm = true;
        assert_eq!(c.pawnio_status(), "installed");
        c.pawnio_cpu = Some(true);
        c.pawnio_dimm = false;
        assert_eq!(c.pawnio_status(), "installed");
    }
}
