//! --diag 内存归因段：外部测正在运行的 HWDash 实例（先实测归因
//! 再决定压哪里）。仅 --diag 主动运行时执行并写 diag.txt，平时
//! 不跑、不写磁盘。
//!
//! 方法：VirtualQueryEx 枚举区域 + QueryWorkingSetEx 逐页
//! Valid/Shared，私有工作集 = Valid 且 !Shared 的页；页按模块
//! 区间归因到 DLL，非模块页按 MEM_PRIVATE/MAPPED/IMAGE 分桶；
//! commit 按类型分桶，另报 reserved 总量。聚合为纯函数（单测
//! 覆盖，Linux 可跑），Windows 采集 cfg 隔离。

use std::collections::HashMap;

pub const PAGE_SIZE: u64 = 4096;

/// 区域类型（MEMORY_BASIC_INFORMATION.Type）。
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum RegionType {
    Private,
    Mapped,
    Image,
    Other,
}

/// 一个 VirtualQueryEx 区域 + 其逐页驻留状态。
#[derive(Clone, Debug)]
pub struct Region {
    pub base: u64,
    pub size: u64,
    pub committed: bool,
    pub reserved: bool,
    pub ty: RegionType,
    /// MEMORY_BASIC_INFORMATION.Protect 原始值。
    pub protect: u32,
    /// mapped 区域的映射文件名（GetMappedFileNameW），无名
    /// section（ETW 缓冲/共享表面等）为 None。
    pub mapped_name: Option<String>,
    /// 逐页 (valid, shared)，长度 = size/PAGE_SIZE；未查询时为空。
    pub pages: Vec<(bool, bool)>,
}

#[derive(Clone, Debug)]
pub struct ModuleRange {
    pub name: String,
    pub base: u64,
    pub size: u64,
}

/// 聚合结果（字节）。
#[derive(Default, Debug, PartialEq)]
pub struct Attribution {
    /// 模块名 -> 私有驻留字节（Valid 且 !Shared）。
    pub module_private_resident: HashMap<String, u64>,
    /// 非模块页私有驻留，按类型分桶。
    pub private_resident: u64,
    pub mapped_resident: u64,
    pub image_resident: u64,
    pub other_resident: u64,
    /// 共享驻留（Valid 且 Shared）总量。
    pub shared_resident: u64,
    /// commit 按类型分桶。
    pub commit_private: u64,
    pub commit_mapped: u64,
    pub commit_image: u64,
    pub commit_other: u64,
    pub reserved: u64,
    /// 最大 commit 区域 (size, type, resident)，降序 top10。
    pub top_regions: Vec<(u64, RegionType, u64)>,
    /// 私有区域个数与最大 15 个 (size, resident)：堆之外私有
    /// 内存（栈/DIB 表面/字形缓存/驱动映射）的构成看这里。
    pub private_region_count: u64,
    pub top_private_regions: Vec<(u64, u64)>,
    /// 区域普查：(type, protect, count, commit, resident)，
    /// commit 降序。涨的是哪类区域看这里。
    pub census: Vec<(RegionType, u32, u64, u64, u64)>,
    /// 最大 mapped 区域 (size, resident, 文件名或 "-") top15。
    pub top_mapped_regions: Vec<(u64, u64, String)>,
}

impl Attribution {
    pub fn private_resident_total(&self) -> u64 {
        self.module_private_resident.values().sum::<u64>()
            + self.private_resident
            + self.mapped_resident
            + self.image_resident
            + self.other_resident
    }
    pub fn commit_total(&self) -> u64 {
        self.commit_private + self.commit_mapped + self.commit_image + self.commit_other
    }
    /// 模块按私有驻留降序（同值按名字序，输出稳定）。
    pub fn modules_sorted(&self) -> Vec<(&String, u64)> {
        let mut v: Vec<(&String, u64)> = self
            .module_private_resident
            .iter()
            .map(|(k, v)| (k, *v))
            .collect();
        v.sort_by(|a, b| b.1.cmp(&a.1).then_with(|| a.0.cmp(b.0)));
        v
    }
}

fn module_at<'a>(modules: &'a [ModuleRange], addr: u64) -> Option<&'a ModuleRange> {
    modules
        .iter()
        .find(|m| addr >= m.base && addr < m.base.saturating_add(m.size))
}

/// 聚合：commit/reserved 按区域，驻留逐页归因。
pub fn attribute(regions: &[Region], modules: &[ModuleRange]) -> Attribution {
    let mut a = Attribution::default();
    for r in regions {
        if r.reserved && !r.committed {
            a.reserved += r.size;
        }
        if !r.committed {
            continue;
        }
        let resident = r.pages.iter().filter(|&&(v, _)| v).count() as u64 * PAGE_SIZE;
        a.top_regions.push((r.size, r.ty, resident));
        if r.ty == RegionType::Private {
            a.private_region_count += 1;
            a.top_private_regions.push((r.size, resident));
        }
        if r.ty == RegionType::Mapped {
            a.top_mapped_regions.push((
                r.size,
                resident,
                r.mapped_name.clone().unwrap_or_else(|| "-".to_string()),
            ));
        }
        match a
            .census
            .iter_mut()
            .find(|c| c.0 == r.ty && c.1 == r.protect)
        {
            Some(c) => {
                c.2 += 1;
                c.3 += r.size;
                c.4 += resident;
            }
            None => a.census.push((r.ty, r.protect, 1, r.size, resident)),
        }
        match r.ty {
            RegionType::Private => a.commit_private += r.size,
            RegionType::Mapped => a.commit_mapped += r.size,
            RegionType::Image => a.commit_image += r.size,
            RegionType::Other => a.commit_other += r.size,
        }
        for (i, &(valid, shared)) in r.pages.iter().enumerate() {
            if !valid {
                continue;
            }
            if shared {
                a.shared_resident += PAGE_SIZE;
                continue;
            }
            let addr = r.base + i as u64 * PAGE_SIZE;
            if let Some(m) = module_at(modules, addr) {
                *a.module_private_resident.entry(m.name.clone()).or_default() += PAGE_SIZE;
            } else {
                match r.ty {
                    RegionType::Private => a.private_resident += PAGE_SIZE,
                    RegionType::Mapped => a.mapped_resident += PAGE_SIZE,
                    RegionType::Image => a.image_resident += PAGE_SIZE,
                    RegionType::Other => a.other_resident += PAGE_SIZE,
                }
            }
        }
    }
    a.top_regions.sort_by(|x, y| y.0.cmp(&x.0));
    a.top_regions.truncate(10);
    a.top_private_regions.sort_by(|x, y| y.0.cmp(&x.0));
    a.top_private_regions.truncate(15);
    a.top_mapped_regions.sort_by(|x, y| y.0.cmp(&x.0));
    a.top_mapped_regions.truncate(15);
    a.census.sort_by(|x, y| y.3.cmp(&x.3));
    a
}

/// 目标进程名是否 HWDash 实例：hwdash 开头的 exe 都算（正式版
/// HWDash.exe、对照版、verify 版、开发名 hwdash-native.exe），
/// 大小写不敏感。diag 自身靠 pid 排除，不靠名字。
pub fn is_hwdash_exe(name: &str) -> bool {
    let lower = name.to_ascii_lowercase();
    lower.starts_with("hwdash") && lower.ends_with(".exe")
}

pub fn mb(bytes: u64) -> String {
    format!("{:.1}", bytes as f64 / 1_048_576.0)
}

/// 单目标报告（纯格式化，采集层填数据）。
#[derive(Default)]
pub struct TargetReport {
    pub label: String,
    pub pid: u32,
    pub error: Option<String>,
    pub working_set: u64,
    pub peak_working_set: u64,
    pub private_commit: u64,
    pub peak_pagefile: u64,
    pub handles: u32,
    pub threads: u32,
    pub attribution: Attribution,
    /// 堆枚举（外部 ToolHelp）：每堆 (总块字节, 空闲块字节, 块数)。
    /// 空闲占大头=碎片滞留；占用占大头=真有数据在存。
    pub heaps: Vec<(u64, u64, u64)>,
}

pub fn format_target(t: &TargetReport) -> String {
    let mut out = format!("-- {} pid={}\n", t.label, t.pid);
    if let Some(e) = &t.error {
        out.push_str(&format!("error={e}\n"));
        return out;
    }
    out.push_str(&format!(
        "working_set_mb={} peak_working_set_mb={} private_commit_mb={} peak_pagefile_mb={} handles={} threads={}\n",
        mb(t.working_set),
        mb(t.peak_working_set),
        mb(t.private_commit),
        mb(t.peak_pagefile),
        t.handles,
        t.threads
    ));
    let a = &t.attribution;
    out.push_str(&format!(
        "private_resident_mb={} shared_resident_mb={} commit_total_mb={} reserved_mb={}\n",
        mb(a.private_resident_total()),
        mb(a.shared_resident),
        mb(a.commit_total()),
        mb(a.reserved)
    ));
    out.push_str(&format!(
        "commit_buckets_mb private={} mapped={} image={} other={}\n",
        mb(a.commit_private),
        mb(a.commit_mapped),
        mb(a.commit_image),
        mb(a.commit_other)
    ));
    out.push_str(&format!(
        "non_module_private_resident_mb private={} mapped={} image={} other={}\n",
        mb(a.private_resident),
        mb(a.mapped_resident),
        mb(a.image_resident),
        mb(a.other_resident)
    ));
    if !t.heaps.is_empty() {
        let total: u64 = t.heaps.iter().map(|h| h.0).sum();
        let free: u64 = t.heaps.iter().map(|h| h.1).sum();
        let blocks: u64 = t.heaps.iter().map(|h| h.2).sum();
        out.push_str(&format!(
            "heaps count={} total_mb={} free_mb={} used_mb={} blocks={}\n",
            t.heaps.len(),
            mb(total),
            mb(free),
            mb(total.saturating_sub(free)),
            blocks
        ));
        let mut sorted = t.heaps.clone();
        sorted.sort_by_key(|h| std::cmp::Reverse(h.0));
        for (heap_total, heap_free, heap_blocks) in sorted.into_iter().take(10) {
            out.push_str(&format!(
                "  heap total_mb={} free_mb={} blocks={}\n",
                mb(heap_total),
                mb(heap_free),
                heap_blocks
            ));
        }
    }
    out.push_str("top_regions_mb (commit/resident/type):\n");
    for (size, ty, resident) in &a.top_regions {
        let ty = match ty {
            RegionType::Private => "private",
            RegionType::Mapped => "mapped",
            RegionType::Image => "image",
            RegionType::Other => "other",
        };
        out.push_str(&format!("  {}/{}/{} \n", mb(*size), mb(*resident), ty));
    }
    out.push_str(&format!(
        "private_regions count={} top15_mb (commit/resident):\n",
        a.private_region_count
    ));
    for (size, resident) in &a.top_private_regions {
        out.push_str(&format!("  {}/{} \n", mb(*size), mb(*resident)));
    }
    out.push_str("region_census (type/protect/count/commit_mb/resident_mb):\n");
    for (ty, protect, count, commit, resident) in &a.census {
        let ty = match ty {
            RegionType::Private => "private",
            RegionType::Mapped => "mapped",
            RegionType::Image => "image",
            RegionType::Other => "other",
        };
        out.push_str(&format!(
            "  {ty}/0x{protect:02x} count={count} commit={} resident={}\n",
            mb(*commit),
            mb(*resident)
        ));
    }
    out.push_str("top_mapped_regions_mb (commit/resident/name):\n");
    for (size, resident, name) in &a.top_mapped_regions {
        out.push_str(&format!("  {}/{} {name}\n", mb(*size), mb(*resident)));
    }
    out.push_str("module_private_resident_mb (top25):\n");
    for (name, bytes) in a.modules_sorted().into_iter().take(25) {
        out.push_str(&format!("  {} {}\n", mb(bytes), name));
    }
    out
}

/// == memory == 段全文（纯格式化）。
pub fn format_section(targets: &[TargetReport], self_baseline: &TargetReport) -> String {
    let mut out = format!(
        "== memory ==\nconfig etw_buffer_kb={} etw_buffers={}..{} global_intervals_cap=4096 contexts_cap={} ring_cap=240\n",
        crate::frames::ETW_BUFFER_KB,
        crate::frames::ETW_MIN_BUFFERS,
        crate::frames::ETW_MAX_BUFFERS,
        crate::frames::MAX_CONTEXTS
    );
    if targets.is_empty() {
        out.push_str("no running HWDash instance found (start the installed HWDash first, then run --diag)\n");
    }
    for t in targets {
        out.push_str(&format_target(t));
    }
    out.push_str(&format_target(self_baseline));
    out
}

/// --diag 入口：枚举并外部测运行中的实例 + 自身基线。
pub fn diag_memory() -> String {
    #[cfg(windows)]
    {
        win::diag_memory()
    }
    #[cfg(not(windows))]
    {
        "== memory ==\nunsupported on this platform\n".to_string()
    }
}

#[cfg(windows)]
mod win {
    use super::*;
    use windows::Win32::Foundation::{CloseHandle, HANDLE, HMODULE};
    use windows::Win32::System::Diagnostics::ToolHelp::{
        CreateToolhelp32Snapshot, Heap32First, Heap32ListFirst, Heap32ListNext, Heap32Next,
        Process32FirstW, Process32NextW, HEAPENTRY32, HEAPLIST32, LF32_FREE, PROCESSENTRY32W,
        TH32CS_SNAPHEAPLIST, TH32CS_SNAPPROCESS,
    };
    use windows::Win32::System::Memory::{
        VirtualQueryEx, MEMORY_BASIC_INFORMATION, MEM_COMMIT, MEM_IMAGE, MEM_MAPPED, MEM_PRIVATE,
        MEM_RESERVE,
    };
    use windows::Win32::System::ProcessStatus::{
        EnumProcessModulesEx, GetMappedFileNameW, GetModuleBaseNameW, GetModuleInformation,
        GetProcessMemoryInfo, QueryWorkingSetEx, LIST_MODULES_ALL, MODULEINFO,
        PROCESS_MEMORY_COUNTERS, PROCESS_MEMORY_COUNTERS_EX, PSAPI_WORKING_SET_EX_INFORMATION,
    };
    use windows::Win32::System::Threading::{
        GetCurrentProcess, GetCurrentProcessId, GetProcessHandleCount, OpenProcess,
        PROCESS_ACCESS_RIGHTS,
    };

    const PROCESS_QUERY_INFORMATION: PROCESS_ACCESS_RIGHTS = PROCESS_ACCESS_RIGHTS(0x0400);
    const PROCESS_VM_READ: PROCESS_ACCESS_RIGHTS = PROCESS_ACCESS_RIGHTS(0x0010);

    struct ProcEntry {
        pid: u32,
        name: String,
        threads: u32,
    }

    fn list_processes() -> Vec<ProcEntry> {
        let mut out = Vec::new();
        unsafe {
            let Ok(snapshot) = CreateToolhelp32Snapshot(TH32CS_SNAPPROCESS, 0) else {
                return out;
            };
            let mut entry = PROCESSENTRY32W {
                dwSize: std::mem::size_of::<PROCESSENTRY32W>() as u32,
                ..Default::default()
            };
            if Process32FirstW(snapshot, &mut entry).is_ok() {
                loop {
                    let name = String::from_utf16_lossy(
                        &entry.szExeFile[..entry
                            .szExeFile
                            .iter()
                            .position(|&c| c == 0)
                            .unwrap_or(entry.szExeFile.len())],
                    );
                    out.push(ProcEntry {
                        pid: entry.th32ProcessID,
                        name,
                        threads: entry.cntThreads,
                    });
                    if Process32NextW(snapshot, &mut entry).is_err() {
                        break;
                    }
                }
            }
            let _ = CloseHandle(snapshot);
        }
        out
    }

    fn modules_of(handle: HANDLE) -> Vec<ModuleRange> {
        let mut mods = Vec::new();
        unsafe {
            let mut needed = 0u32;
            let mut buf = vec![HMODULE::default(); 1024];
            if EnumProcessModulesEx(
                handle,
                buf.as_mut_ptr(),
                (buf.len() * std::mem::size_of::<HMODULE>()) as u32,
                &mut needed,
                LIST_MODULES_ALL,
            )
            .is_err()
            {
                return mods;
            }
            let count = (needed as usize / std::mem::size_of::<HMODULE>()).min(buf.len());
            for &hmod in &buf[..count] {
                let mut info = MODULEINFO::default();
                if GetModuleInformation(
                    handle,
                    hmod,
                    &mut info,
                    std::mem::size_of::<MODULEINFO>() as u32,
                )
                .is_err()
                {
                    continue;
                }
                let mut name_buf = [0u16; 260];
                let n = GetModuleBaseNameW(handle, Some(hmod), &mut name_buf) as usize;
                let name = if n > 0 {
                    String::from_utf16_lossy(&name_buf[..n.min(name_buf.len())])
                } else {
                    format!("module@{:#x}", info.lpBaseOfDll as usize)
                };
                mods.push(ModuleRange {
                    name,
                    base: info.lpBaseOfDll as u64,
                    size: info.SizeOfImage as u64,
                });
            }
        }
        mods
    }

    fn regions_of(handle: HANDLE) -> Vec<Region> {
        let mut regions = Vec::new();
        let mut addr = 0usize;
        loop {
            let mut mbi = MEMORY_BASIC_INFORMATION::default();
            let got = unsafe {
                VirtualQueryEx(
                    handle,
                    Some(addr as *const core::ffi::c_void),
                    &mut mbi,
                    std::mem::size_of::<MEMORY_BASIC_INFORMATION>(),
                )
            };
            if got == 0 {
                break;
            }
            let base = mbi.BaseAddress as u64;
            let size = mbi.RegionSize as u64;
            if size == 0 {
                break;
            }
            let committed = mbi.State == MEM_COMMIT;
            let ty = if mbi.Type == MEM_PRIVATE {
                RegionType::Private
            } else if mbi.Type == MEM_MAPPED {
                RegionType::Mapped
            } else if mbi.Type == MEM_IMAGE {
                RegionType::Image
            } else {
                RegionType::Other
            };
            let mut pages = Vec::new();
            if committed {
                let page_count = (size / PAGE_SIZE) as usize;
                let mut done = 0usize;
                while done < page_count {
                    let chunk = (page_count - done).min(1024);
                    let mut infos: Vec<PSAPI_WORKING_SET_EX_INFORMATION> = (0..chunk)
                        .map(|i| PSAPI_WORKING_SET_EX_INFORMATION {
                            VirtualAddress: (base + (done + i) as u64 * PAGE_SIZE)
                                as *mut core::ffi::c_void,
                            ..Default::default()
                        })
                        .collect();
                    let cb =
                        (chunk * std::mem::size_of::<PSAPI_WORKING_SET_EX_INFORMATION>()) as u32;
                    let ok =
                        unsafe { QueryWorkingSetEx(handle, infos.as_mut_ptr().cast(), cb) }.is_ok();
                    for info in &infos {
                        if ok {
                            // PSAPI_WORKING_SET_EX_BLOCK 位布局：
                            // Valid=bit0，Shared=bit15。
                            let flags = unsafe { info.VirtualAttributes.Flags };
                            pages.push((flags & 1 != 0, flags & (1 << 15) != 0));
                        } else {
                            pages.push((false, false));
                        }
                    }
                    done += chunk;
                }
            }
            let mapped_name = if committed && ty == RegionType::Mapped {
                let mut buf = [0u16; 512];
                let n = unsafe {
                    GetMappedFileNameW(handle, base as *const core::ffi::c_void, &mut buf)
                } as usize;
                if n > 0 {
                    Some(String::from_utf16_lossy(&buf[..n.min(buf.len())]))
                } else {
                    None
                }
            } else {
                None
            };
            regions.push(Region {
                base,
                size,
                committed,
                reserved: mbi.State == MEM_RESERVE,
                ty,
                protect: mbi.Protect.0,
                mapped_name,
                pages,
            });
            addr = (base + size) as usize;
            if addr == 0 {
                break;
            }
        }
        regions
    }

    /// 外部枚举目标进程各堆的块总/空闲字节（ToolHelp 快照，
    /// 只读）。迭代设上限，防目标进程堆损坏时死循环。
    fn heaps_of(pid: u32) -> Vec<(u64, u64, u64)> {
        let mut out = Vec::new();
        unsafe {
            let Ok(snapshot) = CreateToolhelp32Snapshot(TH32CS_SNAPHEAPLIST, pid) else {
                return out;
            };
            let mut list = HEAPLIST32 {
                dwSize: std::mem::size_of::<HEAPLIST32>(),
                ..Default::default()
            };
            if Heap32ListFirst(snapshot, &mut list).is_ok() {
                let mut seen_heaps = std::collections::HashSet::new();
                for _ in 0..256 {
                    if !seen_heaps.insert(list.th32HeapID) {
                        break;
                    }
                    let mut entry = HEAPENTRY32 {
                        dwSize: std::mem::size_of::<HEAPENTRY32>(),
                        ..Default::default()
                    };
                    let (mut total, mut free, mut blocks) = (0u64, 0u64, 0u64);
                    if Heap32First(&mut entry, pid, list.th32HeapID).is_ok() {
                        let mut last_addr = 0usize;
                        for _ in 0..500_000 {
                            // 地址不前进说明遍历卡住（目标堆状态
                            // 变化或 API 语义差异），立刻停，绝不
                            // 让 diag 无限转圈不写文件。
                            if entry.dwAddress <= last_addr {
                                break;
                            }
                            last_addr = entry.dwAddress;
                            total += entry.dwBlockSize as u64;
                            if entry.dwFlags.0 & LF32_FREE.0 != 0 {
                                free += entry.dwBlockSize as u64;
                            }
                            blocks += 1;
                            entry.dwSize = std::mem::size_of::<HEAPENTRY32>();
                            if Heap32Next(&mut entry).is_err() {
                                break;
                            }
                        }
                    }
                    out.push((total, free, blocks));
                    list.dwSize = std::mem::size_of::<HEAPLIST32>();
                    if Heap32ListNext(snapshot, &mut list).is_err() {
                        break;
                    }
                }
            }
            let _ = CloseHandle(snapshot);
        }
        out
    }

    fn measure(label: String, pid: u32, threads: u32, handle: HANDLE) -> TargetReport {
        let mut t = TargetReport {
            label,
            pid,
            threads,
            ..Default::default()
        };
        unsafe {
            let mut counters = PROCESS_MEMORY_COUNTERS_EX {
                cb: std::mem::size_of::<PROCESS_MEMORY_COUNTERS_EX>() as u32,
                ..Default::default()
            };
            if GetProcessMemoryInfo(
                handle,
                &mut counters as *mut PROCESS_MEMORY_COUNTERS_EX as *mut PROCESS_MEMORY_COUNTERS,
                counters.cb,
            )
            .is_ok()
            {
                t.working_set = counters.WorkingSetSize as u64;
                t.peak_working_set = counters.PeakWorkingSetSize as u64;
                t.private_commit = counters.PrivateUsage as u64;
                t.peak_pagefile = counters.PeakPagefileUsage as u64;
            }
            let mut handles = 0u32;
            if GetProcessHandleCount(handle, &mut handles).is_ok() {
                t.handles = handles;
            }
        }
        let modules = modules_of(handle);
        let regions = regions_of(handle);
        t.attribution = attribute(&regions, &modules);
        t.heaps = heaps_of(pid);
        t
    }

    pub fn diag_memory() -> String {
        let self_pid = unsafe { GetCurrentProcessId() };
        let procs = list_processes();
        let mut targets = Vec::new();
        for p in procs
            .iter()
            .filter(|p| p.pid != self_pid && is_hwdash_exe(&p.name))
        {
            match unsafe { OpenProcess(PROCESS_QUERY_INFORMATION | PROCESS_VM_READ, false, p.pid) }
            {
                Ok(handle) => {
                    targets.push(measure(p.name.clone(), p.pid, p.threads, handle));
                    unsafe {
                        let _ = CloseHandle(handle);
                    }
                }
                Err(e) => targets.push(TargetReport {
                    label: p.name.clone(),
                    pid: p.pid,
                    threads: p.threads,
                    error: Some(format!("OpenProcess failed: {e}")),
                    ..Default::default()
                }),
            }
        }
        let self_threads = procs
            .iter()
            .find(|p| p.pid == self_pid)
            .map(|p| p.threads)
            .unwrap_or(0);
        let baseline = measure(
            "self (diag baseline)".to_string(),
            self_pid,
            self_threads,
            unsafe { GetCurrentProcess() },
        );
        format_section(&targets, &baseline)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn region(base: u64, pages: &[(bool, bool)], ty: RegionType) -> Region {
        Region {
            base,
            size: pages.len() as u64 * PAGE_SIZE,
            committed: true,
            reserved: false,
            ty,
            protect: 0x04,
            mapped_name: None,
            pages: pages.to_vec(),
        }
    }

    #[test]
    fn attribution_buckets_and_modules() {
        let modules = vec![ModuleRange {
            name: "d2d1.dll".into(),
            base: 0x10000,
            size: 0x4000,
        }];
        let regions = vec![
            // 模块内：2 私有驻留、1 共享、1 未驻留
            region(
                0x10000,
                &[(true, false), (true, false), (true, true), (false, false)],
                RegionType::Image,
            ),
            // 非模块私有：1 驻留
            region(
                0x20000,
                &[(true, false), (false, false)],
                RegionType::Private,
            ),
            // 非模块映射：1 驻留
            region(0x30000, &[(true, false)], RegionType::Mapped),
            // reserved 不计 commit
            Region {
                base: 0x40000,
                size: 0x10000,
                committed: false,
                reserved: true,
                ty: RegionType::Private,
                protect: 0x04,
                mapped_name: None,
                pages: vec![],
            },
        ];
        let a = attribute(&regions, &modules);
        assert_eq!(a.module_private_resident["d2d1.dll"], 2 * PAGE_SIZE);
        assert_eq!(a.shared_resident, PAGE_SIZE);
        assert_eq!(a.private_resident, PAGE_SIZE);
        assert_eq!(a.mapped_resident, PAGE_SIZE);
        assert_eq!(a.image_resident, 0);
        assert_eq!(a.private_resident_total(), 4 * PAGE_SIZE);
        assert_eq!(a.commit_image, 4 * PAGE_SIZE);
        assert_eq!(a.commit_private, 2 * PAGE_SIZE);
        assert_eq!(a.commit_mapped, PAGE_SIZE);
        assert_eq!(a.reserved, 0x10000);
    }

    #[test]
    fn exe_name_matching() {
        assert!(is_hwdash_exe("HWDash.exe"));
        assert!(is_hwdash_exe("HWDash-对照版.exe"));
        assert!(is_hwdash_exe("hwdash-native.exe"));
        assert!(is_hwdash_exe("HWDash-verify.exe"));
        assert!(!is_hwdash_exe("explorer.exe"));
    }

    #[test]
    fn format_section_no_target_hint() {
        let baseline = TargetReport {
            label: "self (diag baseline)".into(),
            pid: 1,
            ..Default::default()
        };
        let s = format_section(&[], &baseline);
        assert!(s.starts_with("== memory ==\n"));
        assert!(s.contains("no running HWDash instance found"));
        assert!(s.contains("self (diag baseline)"));
    }

    #[test]
    fn modules_sorted_desc() {
        let mut a = Attribution::default();
        a.module_private_resident.insert("a.dll".into(), 100);
        a.module_private_resident.insert("b.dll".into(), 300);
        a.module_private_resident.insert("c.dll".into(), 300);
        let names: Vec<&str> = a.modules_sorted().iter().map(|(n, _)| n.as_str()).collect();
        assert_eq!(names, ["b.dll", "c.dll", "a.dll"]);
    }
}
