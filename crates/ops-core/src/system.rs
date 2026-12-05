use serde::Serialize;
use std::time::{SystemTime, UNIX_EPOCH};

#[derive(Debug, Clone, Serialize)]
pub struct LocalPerformanceSnapshot {
    pub cpu_time_ms: Option<f64>,
    pub memory_rss_mb: Option<u64>,
    pub logical_cpu_count: Option<usize>,
    pub timestamp: u64,
}
pub async fn get_local_performance_snapshot() -> Result<LocalPerformanceSnapshot, String> {
    tokio::task::spawn_blocking(read_process_performance_snapshot)
        .await
        .map_err(|e| format!("performance task failed: {}", e))
}

fn read_process_performance_snapshot() -> LocalPerformanceSnapshot {
    LocalPerformanceSnapshot {
        cpu_time_ms: read_process_cpu_time_ms(),
        memory_rss_mb: read_process_memory_rss_mb(),
        logical_cpu_count: std::thread::available_parallelism().ok().map(usize::from),
        timestamp: now_millis(),
    }
}

fn now_millis() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|duration| duration.as_millis() as u64)
        .unwrap_or(0)
}

#[cfg(target_os = "macos")]
fn read_process_cpu_time_ms() -> Option<f64> {
    let mut usage = std::mem::MaybeUninit::<libc::rusage>::uninit();
    // SAFETY: `usage` points to valid writable `rusage` storage for `RUSAGE_SELF`.
    let rc = unsafe { libc::getrusage(libc::RUSAGE_SELF, usage.as_mut_ptr()) };
    if rc != 0 {
        return None;
    }
    // SAFETY: `getrusage` succeeded and initialized all fields of `usage`.
    let usage = unsafe { usage.assume_init() };
    let user_ms = usage.ru_utime.tv_sec as f64 * 1000.0 + usage.ru_utime.tv_usec as f64 / 1000.0;
    let sys_ms = usage.ru_stime.tv_sec as f64 * 1000.0 + usage.ru_stime.tv_usec as f64 / 1000.0;
    Some(user_ms + sys_ms)
}

#[cfg(target_os = "linux")]
fn read_process_cpu_time_ms() -> Option<f64> {
    let contents = std::fs::read_to_string("/proc/self/stat").ok()?;
    let after_comm = contents.rsplit_once(") ")?.1;
    let fields = after_comm.split_whitespace().collect::<Vec<_>>();
    let utime = fields.get(11)?.parse::<u64>().ok()?;
    let stime = fields.get(12)?.parse::<u64>().ok()?;
    let clock_ticks = read_linux_clock_ticks().unwrap_or(100);
    Some(((utime + stime) as f64 / clock_ticks as f64) * 1000.0)
}

#[cfg(target_os = "windows")]
#[repr(C)]
struct FileTime {
    dw_low_date_time: u32,
    dw_high_date_time: u32,
}

#[cfg(target_os = "windows")]
// 完整保留 Windows `PROCESS_MEMORY_COUNTERS` C ABI 布局，未读取字段仍需占位于此。
#[allow(dead_code)]
#[repr(C)]
struct ProcessMemoryCounters {
    cb: u32,
    page_fault_count: u32,
    peak_working_set_size: usize,
    working_set_size: usize,
    quota_peak_paged_pool_usage: usize,
    quota_paged_pool_usage: usize,
    quota_peak_non_paged_pool_usage: usize,
    quota_non_paged_pool_usage: usize,
    pagefile_usage: usize,
    peak_pagefile_usage: usize,
}

#[cfg(target_os = "windows")]
#[link(name = "kernel32")]
extern "system" {
    fn GetCurrentProcess() -> *mut std::ffi::c_void;
    fn GetProcessTimes(
        h_process: *mut std::ffi::c_void,
        lp_creation_time: *mut FileTime,
        lp_exit_time: *mut FileTime,
        lp_kernel_time: *mut FileTime,
        lp_user_time: *mut FileTime,
    ) -> i32;
    fn K32GetProcessMemoryInfo(
        process: *mut std::ffi::c_void,
        ppsmem_counters: *mut ProcessMemoryCounters,
        cb: u32,
    ) -> i32;
}

#[cfg(target_os = "windows")]
fn read_process_cpu_time_ms() -> Option<f64> {
    let mut creation = std::mem::MaybeUninit::<FileTime>::uninit();
    let mut exit = std::mem::MaybeUninit::<FileTime>::uninit();
    let mut kernel = std::mem::MaybeUninit::<FileTime>::uninit();
    let mut user = std::mem::MaybeUninit::<FileTime>::uninit();
    // SAFETY: GetCurrentProcess 返回当前进程伪句柄，各指针均指向有效可写的 FileTime 内存。
    let ok = unsafe {
        GetProcessTimes(
            GetCurrentProcess(),
            creation.as_mut_ptr(),
            exit.as_mut_ptr(),
            kernel.as_mut_ptr(),
            user.as_mut_ptr(),
        )
    };
    if ok == 0 {
        return None;
    }
    // SAFETY: GetProcessTimes 返回非零表示 kernel 与 user 均已初始化。
    let (kernel, user) = unsafe { (kernel.assume_init(), user.assume_init()) };
    let to_u64 = |ft: FileTime| ((ft.dw_high_date_time as u64) << 32) | ft.dw_low_date_time as u64;
    // FILETIME 单位为 100ns，换算为毫秒需除以 10_000。
    let total_100ns = to_u64(kernel).saturating_add(to_u64(user));
    Some(total_100ns as f64 / 10_000.0)
}

#[cfg(not(any(target_os = "macos", target_os = "linux", target_os = "windows")))]
fn read_process_cpu_time_ms() -> Option<f64> {
    None
}

#[cfg(target_os = "macos")]
fn read_process_memory_rss_mb() -> Option<u64> {
    let mut info = std::mem::MaybeUninit::<libc::proc_taskinfo>::zeroed();
    let size = std::mem::size_of::<libc::proc_taskinfo>() as libc::c_int;
    // SAFETY: info 指向有效且长度匹配的 proc_taskinfo 缓冲区，pid 为当前进程。
    let ret = unsafe {
        libc::proc_pidinfo(
            std::process::id() as libc::c_int,
            libc::PROC_PIDTASKINFO,
            0,
            info.as_mut_ptr() as *mut libc::c_void,
            size,
        )
    };
    if ret < size {
        return None;
    }
    // SAFETY: proc_pidinfo 返回字节数不小于结构体大小，info 已完整初始化。
    let info = unsafe { info.assume_init() };
    Some(info.pti_resident_size / (1024 * 1024))
}

#[cfg(target_os = "linux")]
fn read_process_memory_rss_mb() -> Option<u64> {
    let contents = std::fs::read_to_string("/proc/self/status").ok()?;
    contents.lines().find_map(|line| {
        let rest = line.strip_prefix("VmRSS:")?;
        rest.split_whitespace()
            .next()?
            .parse::<u64>()
            .ok()
            .map(|rss_kb| rss_kb / 1024)
    })
}

#[cfg(target_os = "windows")]
fn read_process_memory_rss_mb() -> Option<u64> {
    let mut counters = std::mem::MaybeUninit::<ProcessMemoryCounters>::zeroed();
    let cb = std::mem::size_of::<ProcessMemoryCounters>() as u32;
    // SAFETY: counters 为有效可写内存，先写入 cb 字段再调用 K32GetProcessMemoryInfo。
    let ok = unsafe {
        (*counters.as_mut_ptr()).cb = cb;
        K32GetProcessMemoryInfo(GetCurrentProcess(), counters.as_mut_ptr(), cb)
    };
    if ok == 0 {
        return None;
    }
    // SAFETY: K32GetProcessMemoryInfo 返回非零表示结构体已成功填充。
    let counters = unsafe { counters.assume_init() };
    Some(counters.working_set_size as u64 / 1024 / 1024)
}

#[cfg(not(any(target_os = "macos", target_os = "linux", target_os = "windows")))]
fn read_process_memory_rss_mb() -> Option<u64> {
    None
}

#[cfg(target_os = "linux")]
fn read_linux_clock_ticks() -> Option<u64> {
    static CLK_TCK: std::sync::OnceLock<Option<u64>> = std::sync::OnceLock::new();
    *CLK_TCK.get_or_init(|| {
        // SAFETY: `sysconf(_SC_CLK_TCK)` is thread-safe and takes no pointers.
        let ticks = unsafe { libc::sysconf(libc::_SC_CLK_TCK) };
        (ticks > 0).then_some(ticks as u64)
    })
}

// ---- derived metrics for the title-bar monitor (port of utils/localPerformance.ts) ----

const PROCESS_MEMORY_BAR_MAX_MB: f64 = 1024.0;

pub fn clamp_metric_percent(value: Option<f64>) -> f64 {
    match value {
        Some(v) if v.is_finite() => v.clamp(0.0, 100.0),
        _ => 0.0,
    }
}

/// Process CPU% from two snapshots (CPU-time delta / wall delta / logical cores); `None` if either is incomplete.
pub fn calculate_process_cpu_percent(
    previous: Option<&LocalPerformanceSnapshot>,
    current: &LocalPerformanceSnapshot,
) -> Option<f64> {
    let previous = previous?;
    let (prev_cpu, cur_cpu) = (previous.cpu_time_ms?, current.cpu_time_ms?);
    let cores = current.logical_cpu_count.filter(|c| *c > 0)?;
    let elapsed_ms = current.timestamp as f64 - previous.timestamp as f64;
    let cpu_delta_ms = cur_cpu - prev_cpu;
    if elapsed_ms <= 0.0 || cpu_delta_ms < 0.0 {
        return None;
    }
    Some(clamp_metric_percent(Some(
        cpu_delta_ms / elapsed_ms / cores as f64 * 100.0,
    )))
}

pub fn format_process_memory(memory_rss_mb: Option<f64>) -> String {
    match memory_rss_mb {
        Some(mb) if mb.is_finite() && mb >= 0.0 => {
            if mb >= 1024.0 {
                format!("{:.1}G", mb / 1024.0)
            } else {
                format!("{}M", mb.round() as i64)
            }
        }
        _ => "--".to_string(),
    }
}

pub fn process_memory_bar_percent(memory_rss_mb: Option<f64>) -> f64 {
    match memory_rss_mb {
        Some(mb) if mb.is_finite() && mb >= 0.0 => {
            clamp_metric_percent(Some(mb / PROCESS_MEMORY_BAR_MAX_MB * 100.0))
        }
        _ => 0.0,
    }
}

#[cfg(test)]
mod metric_tests {
    use super::*;

    fn snap(cpu: Option<f64>, ts: u64, cores: Option<usize>) -> LocalPerformanceSnapshot {
        LocalPerformanceSnapshot {
            cpu_time_ms: cpu,
            memory_rss_mb: None,
            logical_cpu_count: cores,
            timestamp: ts,
        }
    }

    #[test]
    fn clamps_metric_percentages() {
        assert_eq!(clamp_metric_percent(Some(-8.0)), 0.0);
        assert_eq!(clamp_metric_percent(Some(48.4)), 48.4);
        assert_eq!(clamp_metric_percent(Some(180.0)), 100.0);
        assert_eq!(clamp_metric_percent(None), 0.0);
        assert_eq!(clamp_metric_percent(Some(f64::NAN)), 0.0);
    }

    #[test]
    fn cpu_percent_from_deltas() {
        let a = snap(Some(1200.0), 1000, Some(4));
        let b = snap(Some(2200.0), 2000, Some(4));
        assert_eq!(calculate_process_cpu_percent(Some(&a), &b), Some(25.0));
        assert_eq!(
            calculate_process_cpu_percent(Some(&a), &snap(None, 2000, Some(4))),
            None
        );
        assert_eq!(calculate_process_cpu_percent(None, &b), None);
        assert_eq!(
            calculate_process_cpu_percent(Some(&b), &a),
            None,
            "time went backwards"
        );
        assert_eq!(
            calculate_process_cpu_percent(Some(&a), &snap(Some(2200.0), 2000, Some(0))),
            None
        );
    }

    #[test]
    fn memory_formatting_and_bar() {
        assert_eq!(format_process_memory(Some(384.0)), "384M");
        assert_eq!(format_process_memory(Some(1536.0)), "1.5G");
        assert_eq!(format_process_memory(None), "--");
        assert_eq!(process_memory_bar_percent(Some(128.0)), 12.5);
        assert_eq!(process_memory_bar_percent(Some(2048.0)), 100.0);
    }

    #[cfg(any(target_os = "macos", target_os = "linux"))]
    #[test]
    fn native_process_metrics_are_readable() {
        let cpu = read_process_cpu_time_ms().expect("cpu time should be readable");
        assert!(cpu >= 0.0);
        let rss = read_process_memory_rss_mb().expect("rss should be readable");
        assert!(rss > 0);
    }
}
