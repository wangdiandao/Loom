//! Windows fast-lane pure-memory kernel sampler (`ntdll` + non-blocking window metadata).
//!
//! Strictly observes Loom's Windows anti-hang red lines:
//! - No WMI or PDH dependencies.
//! - No cross-process `GetWindowTextW` or blocking `SendMessageW` — uses exclusively
//!   `InternalGetWindowText`, `IsHungAppWindow`, and `DwmGetWindowAttribute(DWMWA_CLOAKED)`.
//! - Reuses aligned internal buffers (`raw_proc_buf`, `raw_cpu_buf`, window maps, ETW scratch)
//!   and caller-owned [`ProcessSampleScratch`] / [`PerfSampleScratch`] for zero per-tick
//!   heap allocations in steady state.

mod cpu_cycles;
#[cfg(test)]
mod tests;
mod windows_enum;

use std::collections::HashMap;
use std::ffi::c_void;
use std::mem::{align_of, offset_of, size_of, zeroed};
use std::ptr;

use loom_pal_api::{
    FastSystemSampler, PalError, PerfSampleScratch, ProcessSampleScratch, SystemOperator,
};
use loom_types::{
    ProcessCategory, ProcessHotSample, ProcessKey, ProcessPriority, ProcessStatusFlags,
    SystemPerfSample, Timestamp100Ns,
};
use windows_sys::Wdk::System::SystemInformation::{
    NtQuerySystemInformation, SystemProcessInformation,
};
use windows_sys::Win32::Foundation::{
    FILETIME, HANDLE, STATUS_INFO_LENGTH_MISMATCH, STATUS_SUCCESS, UNICODE_STRING,
};
use windows_sys::Win32::System::Memory::SetProcessWorkingSetSizeEx;
use windows_sys::Win32::System::Power::PROCESSOR_POWER_INFORMATION;
use windows_sys::Win32::System::ProcessStatus::{GetPerformanceInfo, PERFORMANCE_INFORMATION};
use windows_sys::Win32::System::SystemInformation::{
    GetSystemTimeAsFileTime, GetTickCount64, GlobalMemoryStatusEx, MEMORYSTATUSEX,
};
use windows_sys::Win32::System::Threading::{
    ALL_PROCESSOR_GROUPS, GetActiveProcessorCount, GetCurrentProcess, HIGH_PRIORITY_CLASS,
    NORMAL_PRIORITY_CLASS, PROCESS_POWER_THROTTLING_CURRENT_VERSION,
    PROCESS_POWER_THROTTLING_EXECUTION_SPEED, PROCESS_POWER_THROTTLING_STATE,
    ProcessPowerThrottling, SetPriorityClass, SetProcessInformation,
};
use windows_sys::Win32::System::WindowsProgramming::{
    SYSTEM_PROCESS_INFORMATION, SYSTEM_THREAD_INFORMATION,
};

use crate::etw_net::EtwProcessIoCollector;
use crate::handle::filetime_to_u64;
use crate::operator::WindowsSystemOperator;
use crate::perf::cpu::{populate_memory_list_composition, sample_cpu_frequencies};
use crate::perf::gpu::GpuPerfSampler;
use crate::perf::net::NetworkPerfSampler;

use self::cpu_cycles::{
    CpuCycleAccountant, NtSystemInterruptInformation, NtSystemProcessorPerformanceInformation,
    query_processor_group_counts, sample_cpu_counters,
};
use self::windows_enum::{
    MAX_WINDOW_TITLE_CHARS, WindowSummary, collect_visible_windows, push_utf16_into_scratch,
    slice_str,
};

/// NT `SYSTEM_INFORMATION_CLASS::SystemFullProcessInformation` (`148`, Windows 10+).
const SYSTEM_FULL_PROCESS_INFORMATION_CLASS: i32 = 148;
/// Initial size of the reusable `SystemProcessInformation` buffer (512 KiB).
const INITIAL_PROC_BUF_BYTES: usize = 512 * 1024;
/// Maximum number of retry attempts when growing the kernel buffer on `STATUS_INFO_LENGTH_MISMATCH`.
const MAX_QUERY_RETRIES: usize = 8;
/// NT `KTHREAD_STATE::Waiting` value.
const THREAD_STATE_WAITING: u32 = 5;
/// NT `KWAIT_REASON::Suspended` value.
const WAIT_REASON_SUSPENDED: u32 = 5;
/// NT `KWAIT_REASON::WrSuspended` value (kernel-wait suspension / freeze).
const WAIT_REASON_WR_SUSPENDED: u32 = 12;

/// Returns `true` when an NT thread state + wait reason represents a suspended / frozen thread.
///
/// Recognizes `KWAIT_REASON::Suspended (5)` and `KWAIT_REASON::WrSuspended (12)` while explicitly
/// rejecting unrelated scheduler waits (such as `UserRequest (6)`, `WrQueue (15)`,
/// `WrResource (27)`, and `WrAlertByThreadId (37)`).
#[inline]
const fn is_thread_suspended(thread_state: u32, wait_reason: u32) -> bool {
    thread_state == THREAD_STATE_WAITING
        && matches!(
            wait_reason,
            WAIT_REASON_SUSPENDED | WAIT_REASON_WR_SUSPENDED
        )
}

/// Complete Windows NT `SYSTEM_PROCESS_INFORMATION` ABI layout (Vista / Windows 10 / 11).
///
/// The `winternl.h` definition exported by `windows-sys` collapses several documented
/// fields (`WorkingSetPrivateSize`, `CreateTime`, `UserTime`, `KernelTime`,
/// `InheritedFromUniqueProcessId`, I/O transfer counters) into opaque `Reserved*` arrays.
/// We mirror the exact NT kernel ABI and verify layout size equivalence at compile time.
#[repr(C)]
#[derive(Clone, Copy)]
struct NtSystemProcessInformation {
    next_entry_offset: u32,
    number_of_threads: u32,
    working_set_private_size: i64,
    hard_fault_count: u32,
    number_of_threads_high_watermark: u32,
    cycle_time: u64,
    create_time: i64,
    user_time: i64,
    kernel_time: i64,
    image_name: UNICODE_STRING,
    base_priority: i32,
    unique_process_id: HANDLE,
    inherited_from_unique_process_id: HANDLE,
    handle_count: u32,
    session_id: u32,
    unique_process_key: usize,
    peak_virtual_size: usize,
    virtual_size: usize,
    page_fault_count: u32,
    peak_working_set_size: usize,
    working_set_size: usize,
    quota_peak_paged_pool_usage: usize,
    quota_paged_pool_usage: usize,
    quota_peak_non_paged_pool_usage: usize,
    quota_non_paged_pool_usage: usize,
    pagefile_usage: usize,
    peak_pagefile_usage: usize,
    private_page_count: usize,
    read_operation_count: i64,
    write_operation_count: i64,
    other_operation_count: i64,
    read_transfer_count: i64,
    write_transfer_count: i64,
    other_transfer_count: i64,
}

const _: () = {
    assert!(
        size_of::<NtSystemProcessInformation>() == size_of::<SYSTEM_PROCESS_INFORMATION>(),
        "NtSystemProcessInformation size must match SYSTEM_PROCESS_INFORMATION"
    );
};

/// NT `SYSTEM_EXTENDED_THREAD_INFORMATION` emitted per thread by
/// `SystemExtendedProcessInformation (57)` and `SystemFullProcessInformation (148)`.
#[repr(C)]
#[derive(Clone, Copy)]
#[allow(dead_code)] // Full NT ABI layout preserved for stride and alignment assertions.
pub(super) struct NtSystemExtendedThreadInformation {
    pub(super) thread_info: SYSTEM_THREAD_INFORMATION,
    pub(super) stack_base: *mut c_void,
    pub(super) stack_limit: *mut c_void,
    pub(super) win32_start_address: *mut c_void,
    pub(super) teb_base: *mut c_void,
    pub(super) reserved2: usize,
    pub(super) reserved3: usize,
    pub(super) reserved4: usize,
}

/// NT `PROCESS_DISK_COUNTERS` embedded at the start of `SYSTEM_PROCESS_INFORMATION_EXTENSION`.
#[repr(C)]
#[derive(Clone, Copy, Default)]
#[allow(dead_code)] // Full NT ABI layout preserved for extension field offset accuracy.
pub(super) struct NtProcessDiskCounters {
    pub(super) bytes_read: u64,
    pub(super) bytes_written: u64,
    pub(super) read_operation_count: u64,
    pub(super) write_operation_count: u64,
    pub(super) flush_operation_count: u64,
}

/// Stable Windows 10/11 prefix of `SYSTEM_PROCESS_INFORMATION_EXTENSION` placed immediately
/// after the `NtSystemExtendedThreadInformation` array in `SystemFullProcessInformation (148)`.
///
/// Maps only the version-invariant prefix preceding `PROCESS_ENERGY_VALUES` so parsing stays
/// ABI-safe across Windows 10 and Windows 11 builds.
#[repr(C)]
#[derive(Clone, Copy, Default)]
#[allow(dead_code)] // Leading NT ABI fields preserved for `flags` and `user_sid_offset` offsets.
pub(super) struct NtSystemProcessInformationExtensionPrefix {
    pub(super) disk_counters: NtProcessDiskCounters,
    pub(super) context_switches: u64,
    /// Bit 0: `HasStrongId`; bits 1..=4: `SYSTEM_PROCESS_CLASSIFICATION`;
    /// bit 5: `BackgroundActivityModerated`.
    pub(super) flags: u32,
    pub(super) user_sid_offset: u32,
}

const _: () = {
    assert!(offset_of!(NtSystemExtendedThreadInformation, thread_info) == 0);
    assert!(
        size_of::<NtSystemExtendedThreadInformation>()
            == size_of::<SYSTEM_THREAD_INFORMATION>() + 7 * size_of::<usize>(),
        "NtSystemExtendedThreadInformation size must match NT ABI"
    );
    assert!(size_of::<NtProcessDiskCounters>() == 40);
    assert!(size_of::<NtSystemProcessInformationExtensionPrefix>() == 56);
    assert!(offset_of!(NtSystemProcessInformationExtensionPrefix, disk_counters) == 0);
    assert!(offset_of!(NtSystemProcessInformationExtensionPrefix, context_switches) == 40);
    assert!(offset_of!(NtSystemProcessInformationExtensionPrefix, flags) == 48);
    assert!(offset_of!(NtSystemProcessInformationExtensionPrefix, user_sid_offset) == 52);
};

/// Bitfield extraction for `SYSTEM_PROCESS_INFORMATION_EXTENSION::Classification` (`bits 1..=4`).
#[inline]
const fn extension_classification(flags: u32) -> u32 {
    (flags >> 1) & 0x0F
}

/// Returns `true` when `classification` identifies a kernel-managed system process
/// (`System=1`, `SecureSystem=2`, `MemCompression=3`, `Registry=4`).
#[inline]
const fn is_kernel_process_classification(classification: u32) -> bool {
    matches!(classification, 1..=4)
}

/// Boosts the current Loom process priority to `HIGH_PRIORITY_CLASS` early during startup
/// so sampling and UI responsiveness survive 100% host CPU contention.
pub fn boost_self_priority() {
    // SAFETY: `GetCurrentProcess` returns a pseudo-handle valid for the current process,
    // and `SetPriorityClass` safely adjusts our own process priority class.
    unsafe {
        let _ = SetPriorityClass(GetCurrentProcess(), HIGH_PRIORITY_CLASS);
    }
}

/// Switches the current Loom process into (`true`) or out of (`false`) low-power background
/// mode for deep tray dormancy.
///
/// - Entering background mode lowers priority from `HIGH_PRIORITY_CLASS` to
///   `NORMAL_PRIORITY_CLASS` and enables Windows `EcoQoS` (`PROCESS_POWER_THROTTLING_EXECUTION_SPEED`)
///   so any rare wakeups prefer efficiency cores.
/// - Exiting background mode clears `EcoQoS` and restores `HIGH_PRIORITY_CLASS`.
pub fn set_self_background_mode(background: bool) {
    let throttling = PROCESS_POWER_THROTTLING_STATE {
        Version: PROCESS_POWER_THROTTLING_CURRENT_VERSION,
        ControlMask: PROCESS_POWER_THROTTLING_EXECUTION_SPEED,
        StateMask: if background {
            PROCESS_POWER_THROTTLING_EXECUTION_SPEED
        } else {
            0
        },
    };
    let priority = if background {
        NORMAL_PRIORITY_CLASS
    } else {
        HIGH_PRIORITY_CLASS
    };
    // SAFETY: `GetCurrentProcess()` returns a valid pseudo-handle; `throttling` is a properly
    // initialized `PROCESS_POWER_THROTTLING_STATE` matching `ProcessPowerThrottling`.
    unsafe {
        let current = GetCurrentProcess();
        let _ = SetProcessInformation(
            current,
            ProcessPowerThrottling,
            (&throttling as *const PROCESS_POWER_THROTTLING_STATE).cast(),
            size_of::<PROCESS_POWER_THROTTLING_STATE>() as u32,
        );
        let _ = SetPriorityClass(current, priority);
    }
}

/// Hints the Windows memory manager to trim idle physical pages from Loom's working set
/// while deeply dormant in the system tray.
pub fn trim_self_working_set() {
    // Passing `usize::MAX` (`(SIZE_T)-1`) for both min and max asks Windows to empty the
    // process working set cleanly onto the standby list without shrinking hard limits.
    // SAFETY: `GetCurrentProcess()` is a valid pseudo-handle for our own process.
    unsafe {
        let _ = SetProcessWorkingSetSizeEx(GetCurrentProcess(), usize::MAX, usize::MAX, 0);
    }
}

/// Windows fast-lane pure-memory kernel sampler.
///
/// Owns pre-allocated, 8-byte aligned buffers reused across every tick to achieve
/// sub-millisecond scans with zero steady-state heap allocations.
pub struct WindowsFastSampler {
    /// 8-byte aligned backing storage for `NtQuerySystemInformation(SystemFullProcessInformation / SystemProcessInformation)`.
    raw_proc_buf: Vec<u64>,
    /// Whether elevated `SystemFullProcessInformation (148)` is active; flips permanently to
    /// `false` on any OS error or layout mismatch so class `5` is used for the rest of the session.
    use_full_process_info: bool,
    /// Reusable buffer for `NtQuerySystemInformation(SystemProcessorPerformanceInformation)`.
    raw_cpu_buf: Vec<NtSystemProcessorPerformanceInformation>,
    /// Reusable buffer for `NtQuerySystemInformation(SystemInterruptInformation = 23)`.
    raw_interrupt_buf: Vec<NtSystemInterruptInformation>,
    /// Reusable buffer for `NtQuerySystemInformationEx(SystemProcessorIdleCycleTimeInformation)`.
    raw_idle_cycles_buf: Vec<u64>,
    /// Active logical processor counts per Windows processor group (`0..N`).
    group_counts: Vec<u32>,
    /// Idle-cycle + perf CPU accountant for `sample_processes`.
    proc_cpu_accountant: CpuCycleAccountant,
    /// Idle-cycle + perf CPU accountant for `sample_performance`.
    perf_cpu_accountant: CpuCycleAccountant,
    /// Reusable PID -> top-level visible window summary map.
    window_map: HashMap<u32, WindowSummary>,
    /// Reusable UTF-8 arena storing window titles for the current tick.
    window_titles: String,
    /// Reusable UTF-16 buffer for `InternalGetWindowText`.
    utf16_title_buf: Vec<u16>,
    /// Lazily-sized reusable buffer for `CallNtPowerInformation(ProcessorInformation)`.
    power_info_buf: Vec<PROCESSOR_POWER_INFORMATION>,
    /// Fast-lane `iphlpapi` network adapter throughput sampler.
    net_sampler: NetworkPerfSampler,
    /// Fast-lane `DXGI` + `D3DKMT` GPU telemetry sampler (loads `dxgi.dll` lazily).
    gpu_sampler: GpuPerfSampler,
    /// Shared elevated-only ETW per-process network & physical disk I/O collector (at most 1 thread).
    etw_io: EtwProcessIoCollector,
    /// Whether the engine currently requests per-process ETW network attribution.
    etw_net_requested: bool,
    /// Whether the engine currently requests per-process ETW physical disk attribution.
    etw_disk_requested: bool,
    /// Reusable per-PID cumulative ETW network byte snapshot buffer.
    etw_net_totals_scratch: HashMap<u32, (u64, u64)>,
    /// Reusable per-PID cumulative ETW physical disk byte snapshot buffer.
    etw_disk_totals_scratch: HashMap<u32, (u64, u64)>,
    /// Reusable `TID -> PID` map refreshed during process enumeration while ETW Disk is active.
    tid_to_pid_scratch: HashMap<u32, u32>,
    /// Whether per-process `D3DKMT` GPU telemetry runs during [`Self::sample_processes`].
    per_process_gpu_enabled: bool,
    /// Cached total logical CPU count across all processor groups.
    logical_cpu_count: u32,
}

impl Drop for WindowsFastSampler {
    fn drop(&mut self) {
        self.etw_io.stop();
    }
}

impl std::fmt::Debug for WindowsFastSampler {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("WindowsFastSampler")
            .field(
                "raw_proc_buf_bytes",
                &(self.raw_proc_buf.len() * size_of::<u64>()),
            )
            .field("logical_cpu_count", &self.logical_cpu_count)
            .field("window_map_len", &self.window_map.len())
            .finish()
    }
}

impl Default for WindowsFastSampler {
    fn default() -> Self {
        Self::new()
    }
}

impl WindowsFastSampler {
    /// Creates a new fast-lane sampler with pre-allocated reusable buffers.
    ///
    /// Non-essential subsystems (`dxgi.dll`, `GetAdaptersAddresses` buffer, CPU power-info buffer)
    /// initialize lazily on first use so cold-start Tick 0 stays sub-millisecond.
    pub fn new() -> Self {
        let logical_cpu_count = query_logical_cpu_count();
        let cpu_cap = (logical_cpu_count as usize).max(1);
        let group_counts = query_processor_group_counts(logical_cpu_count);
        let group_len = group_counts.len();
        let use_full_process_info = WindowsSystemOperator::new().is_elevated();
        Self {
            raw_proc_buf: vec![0u64; INITIAL_PROC_BUF_BYTES / size_of::<u64>()],
            use_full_process_info,
            raw_cpu_buf: vec![NtSystemProcessorPerformanceInformation::default(); cpu_cap],
            raw_interrupt_buf: vec![NtSystemInterruptInformation::default(); cpu_cap],
            raw_idle_cycles_buf: vec![0u64; cpu_cap],
            group_counts,
            proc_cpu_accountant: CpuCycleAccountant::with_capacity(cpu_cap, group_len),
            perf_cpu_accountant: CpuCycleAccountant::with_capacity(cpu_cap, group_len),
            window_map: HashMap::with_capacity(128),
            window_titles: String::with_capacity(4096),
            utf16_title_buf: vec![0u16; MAX_WINDOW_TITLE_CHARS],
            power_info_buf: Vec::new(),
            net_sampler: NetworkPerfSampler::new(),
            gpu_sampler: GpuPerfSampler::new(),
            etw_io: EtwProcessIoCollector::new(),
            etw_net_requested: false,
            etw_disk_requested: false,
            etw_net_totals_scratch: HashMap::new(),
            etw_disk_totals_scratch: HashMap::new(),
            tid_to_pid_scratch: HashMap::new(),
            per_process_gpu_enabled: true,
            logical_cpu_count,
        }
    }

    fn reconcile_etw_providers(&mut self) {
        if !self.etw_net_requested && !self.etw_disk_requested {
            self.etw_io.stop();
            self.etw_net_totals_scratch.clear();
            self.etw_disk_totals_scratch.clear();
            self.tid_to_pid_scratch.clear();
            return;
        }
        let is_elevated = WindowsSystemOperator.is_elevated();
        if !is_elevated {
            self.etw_io.stop();
            return;
        }
        if let Err(err) =
            self.etw_io
                .set_providers(true, self.etw_net_requested, self.etw_disk_requested)
        {
            tracing::debug!(
                %err,
                net = self.etw_net_requested,
                disk = self.etw_disk_requested,
                "per-process ETW I/O collector unavailable; falling back cleanly"
            );
        }
    }

    /// Queries `SystemFullProcessInformation (148)` when enabled and elevated, permanently
    /// falling back to `SystemProcessInformation (5)` for the remainder of the session on any
    /// non-buffer-size failure. Returns `(used_bytes, is_full_info)`.
    fn query_raw_processes(&mut self) -> Result<(usize, bool), PalError> {
        if self.use_full_process_info {
            match self.query_process_info_class(SYSTEM_FULL_PROCESS_INFORMATION_CLASS) {
                Ok(used) => return Ok((used, true)),
                Err(status) => {
                    tracing::debug!(
                        ntstatus = format_args!("0x{:08X}", status as u32),
                        "SystemFullProcessInformation (148) unavailable; permanently falling back to class 5"
                    );
                    self.use_full_process_info = false;
                }
            }
        }
        self.query_process_info_class(SystemProcessInformation)
            .map(|used| (used, false))
            .map_err(|status| PalError::OsError {
                code: status,
                message: format!(
                    "NtQuerySystemInformation(SystemProcessInformation) failed: 0x{:08X}",
                    status as u32
                ),
            })
    }

    /// Queries a single process-enumeration `SYSTEM_INFORMATION_CLASS` into `self.raw_proc_buf`,
    /// growing the buffer only on `STATUS_INFO_LENGTH_MISMATCH`.
    fn query_process_info_class(&mut self, info_class: i32) -> Result<usize, i32> {
        for _ in 0..MAX_QUERY_RETRIES {
            let buf_bytes = self.raw_proc_buf.len() * size_of::<u64>();
            let mut return_len: u32 = 0;

            // SAFETY: `self.raw_proc_buf` is 8-byte aligned and writable for `buf_bytes`.
            let status = unsafe {
                NtQuerySystemInformation(
                    info_class,
                    self.raw_proc_buf.as_mut_ptr().cast::<c_void>(),
                    buf_bytes as u32,
                    &mut return_len,
                )
            };

            if status == STATUS_SUCCESS {
                let used = if return_len == 0 {
                    buf_bytes
                } else {
                    (return_len as usize).min(buf_bytes)
                };
                return Ok(used);
            }

            if status == STATUS_INFO_LENGTH_MISMATCH {
                let needed_bytes = (return_len as usize)
                    .saturating_add(64 * 1024)
                    .max(buf_bytes.saturating_mul(2));
                let needed_u64s = needed_bytes.div_ceil(size_of::<u64>());
                self.raw_proc_buf.resize(needed_u64s, 0);
                continue;
            }

            return Err(status);
        }

        Err(STATUS_INFO_LENGTH_MISMATCH)
    }
}

/// Summary totals produced while parsing a raw `SystemProcessInformation` /
/// `SystemFullProcessInformation` kernel buffer.
#[derive(Debug, Default, Clone, Copy, PartialEq, Eq)]
pub(super) struct ParsedProcessTotals {
    pub(super) total_processes: u32,
    pub(super) total_threads: u32,
    pub(super) total_handles: u32,
}

/// Parses a raw `SystemProcessInformation (5)` or `SystemFullProcessInformation (148)` byte slice
/// directly into `scratch` with zero intermediate heap allocations.
///
/// Returns `Err(())` if `is_full_info` is `true` and any entry fails layout validation so the
/// caller can permanently fall back to class `5`.
#[allow(clippy::too_many_arguments)]
pub(super) fn parse_raw_process_buffer(
    buf: &[u8],
    is_full_info: bool,
    window_map: &HashMap<u32, WindowSummary>,
    window_titles: &str,
    etw_net_totals: Option<&HashMap<u32, (u64, u64)>>,
    etw_disk_totals: Option<&HashMap<u32, (u64, u64)>>,
    mut tid_to_pid_out: Option<&mut HashMap<u32, u32>>,
    scratch: &mut ProcessSampleScratch<()>,
) -> Result<ParsedProcessTotals, ()> {
    let used_bytes = buf.len();
    let base_ptr = buf.as_ptr();
    let base_addr = base_ptr as usize;
    let end_addr = base_addr.saturating_add(used_bytes);
    let proc_hdr_size = size_of::<NtSystemProcessInformation>();
    let thread_stride = if is_full_info {
        size_of::<NtSystemExtendedThreadInformation>()
    } else {
        size_of::<SYSTEM_THREAD_INFORMATION>()
    };
    let ext_size = size_of::<NtSystemProcessInformationExtensionPrefix>();
    let ext_align = align_of::<NtSystemProcessInformationExtensionPrefix>();

    let mut offset: usize = 0;
    let mut totals = ParsedProcessTotals::default();

    while offset.saturating_add(proc_hdr_size) <= used_bytes {
        // SAFETY: `offset + proc_hdr_size <= used_bytes` and `buf` is valid for `used_bytes`.
        let entry = unsafe {
            ptr::read_unaligned(base_ptr.add(offset).cast::<NtSystemProcessInformation>())
        };

        let entry_end = if entry.next_entry_offset == 0 {
            used_bytes
        } else {
            let next = offset.saturating_add(entry.next_entry_offset as usize);
            if next <= offset || next > used_bytes {
                if is_full_info {
                    return Err(());
                }
                used_bytes
            } else {
                next
            }
        };

        let threads_offset = offset.saturating_add(proc_hdr_size);
        let threads_bytes = (entry.number_of_threads as usize).saturating_mul(thread_stride);
        let threads_end = threads_offset.saturating_add(threads_bytes);

        let ext_prefix = if is_full_info {
            if threads_end > entry_end {
                return Err(());
            }
            // Align to `NtSystemProcessInformationExtensionPrefix` (8 bytes; already aligned on x64).
            let Some(ext_offset) = threads_end.checked_next_multiple_of(ext_align) else {
                return Err(());
            };
            if ext_offset.saturating_add(ext_size) > entry_end {
                return Err(());
            }
            // SAFETY: `ext_offset + ext_size <= entry_end <= used_bytes`.
            let ext = unsafe {
                ptr::read_unaligned(
                    base_ptr
                        .add(ext_offset)
                        .cast::<NtSystemProcessInformationExtensionPrefix>(),
                )
            };
            if ext.user_sid_offset != 0
                && ext_offset.saturating_add(ext.user_sid_offset as usize) >= entry_end
            {
                return Err(());
            }
            Some(ext)
        } else {
            None
        };

        let pid = entry.unique_process_id as usize as u32;
        let parent_pid = entry.inherited_from_unique_process_id as usize as u32;
        let create_time_100ns = entry.create_time.max(0) as u64;

        let mut status = ProcessStatusFlags::empty();
        if pid == 0 {
            status |= ProcessStatusFlags::SYSTEM_IDLE
                | ProcessStatusFlags::KERNEL
                | ProcessStatusFlags::PROTECTED
                | ProcessStatusFlags::CRITICAL;
        } else if pid == 4 {
            status |= ProcessStatusFlags::KERNEL
                | ProcessStatusFlags::PROTECTED
                | ProcessStatusFlags::CRITICAL;
        }

        let kernel_classified = ext_prefix
            .map(|ext| is_kernel_process_classification(extension_classification(ext.flags)))
            .unwrap_or(false);
        if kernel_classified {
            status |= ProcessStatusFlags::KERNEL;
        }

        // Push UTF-16 image name directly into `scratch.string_buf` without intermediate allocation.
        let (name_offset, name_len) = if pid == 0 {
            scratch.push_str("System Idle Process")
        } else if entry.image_name.Length > 0 && !entry.image_name.Buffer.is_null() {
            let name_ptr = entry.image_name.Buffer as usize;
            let byte_len = usize::from(entry.image_name.Length);
            if name_ptr >= base_addr && name_ptr.saturating_add(byte_len) <= end_addr {
                let code_units = byte_len / size_of::<u16>();
                // SAFETY: Verified `name_ptr..name_ptr + byte_len` lies strictly inside `buf`.
                let wide_slice =
                    unsafe { std::slice::from_raw_parts(entry.image_name.Buffer, code_units) };
                push_utf16_into_scratch(scratch, wide_slice)
            } else {
                (0, 0)
            }
        } else if pid == 4 {
            scratch.push_str("System")
        } else {
            (0, 0)
        };

        // Detect SUSPENDED state (and refresh TID->PID map when ETW Disk is active) from the
        // inline thread array (`SYSTEM_THREAD_INFORMATION` for class 5, or the leading
        // `thread_info` field of `NtSystemExtendedThreadInformation` for class 148).
        if pid != 0 && entry.number_of_threads > 0 && threads_end <= entry_end {
            let mut all_suspended = true;
            let need_tids = tid_to_pid_out.is_some();
            for i in 0..(entry.number_of_threads as usize) {
                let t_off = threads_offset + i * thread_stride;
                // SAFETY: `t_off + size_of::<SYSTEM_THREAD_INFORMATION>() <= threads_end <= entry_end <= used_bytes`
                // and `NtSystemExtendedThreadInformation` begins at offset 0 with `SYSTEM_THREAD_INFORMATION`.
                let thread = unsafe {
                    ptr::read_unaligned(base_ptr.add(t_off).cast::<SYSTEM_THREAD_INFORMATION>())
                };
                if let Some(tid_map) = tid_to_pid_out.as_deref_mut() {
                    let tid = thread.ClientId.UniqueThread as usize as u32;
                    if tid != 0 {
                        tid_map.insert(tid, pid);
                    }
                }
                if all_suspended && !is_thread_suspended(thread.ThreadState, thread.WaitReason) {
                    all_suspended = false;
                    if !need_tids {
                        break;
                    }
                }
            }
            if all_suspended {
                status |= ProcessStatusFlags::SUSPENDED;
            }
        }

        // Stamp platform-specific semantic status flags (critical compositor, restartable
        // desktop shell, and interactive shell exemptions) so upper layers never hardcode
        // Windows image names.
        status |= windows_image_status_flags(scratch.str_slice(name_offset, name_len));

        // Classify process and copy primary window title if present (single hash lookup).
        let (category, window_title_offset, window_title_len) = if pid != 0
            && pid != 4
            && let Some(&win) = window_map.get(&pid)
        {
            if win.is_hung {
                status |= ProcessStatusFlags::NOT_RESPONDING;
            }
            let title = slice_str(window_titles, win.title_offset, win.title_len);
            let (t_off, t_len) = scratch.push_str(title);
            (ProcessCategory::App, t_off, t_len)
        } else {
            let image_name = scratch.str_slice(name_offset, name_len);
            let cat = if kernel_classified
                || is_windows_system_process(pid, entry.session_id, image_name)
            {
                ProcessCategory::System
            } else {
                ProcessCategory::Background
            };
            (cat, 0, 0)
        };

        let (disk_read_bytes, disk_write_bytes) = if let Some(etw_disk) = etw_disk_totals {
            etw_disk.get(&pid).copied().unwrap_or((0, 0))
        } else {
            (
                entry.read_transfer_count.max(0) as u64,
                entry.write_transfer_count.max(0) as u64,
            )
        };

        let (net_recv_bytes, net_sent_bytes) = if let Some(etw_net) = etw_net_totals {
            etw_net.get(&pid).copied().unwrap_or((0, 0))
        } else {
            (0, 0)
        };

        let sample = ProcessHotSample {
            key: ProcessKey::new(pid, create_time_100ns),
            parent_pid,
            session_id: entry.session_id,
            thread_count: entry.number_of_threads,
            handle_count: entry.handle_count,
            kernel_time_100ns: entry.kernel_time.max(0) as u64,
            user_time_100ns: entry.user_time.max(0) as u64,
            private_working_set_bytes: entry.working_set_private_size.max(0) as u64,
            working_set_bytes: entry.working_set_size as u64,
            commit_bytes: entry.private_page_count as u64,
            disk_read_bytes,
            disk_write_bytes,
            net_recv_bytes,
            net_sent_bytes,
            gpu_dedicated_bytes: 0,
            gpu_shared_bytes: 0,
            gpu_util_permille: 0,
            priority: map_base_priority(entry.base_priority),
            category,
            status,
            name_offset,
            name_len,
            window_title_offset,
            window_title_len,
            ext: (),
        };

        scratch.samples.push(sample);

        totals.total_processes = totals.total_processes.saturating_add(1);
        totals.total_threads = totals.total_threads.saturating_add(entry.number_of_threads);
        totals.total_handles = totals.total_handles.saturating_add(entry.handle_count);

        if entry.next_entry_offset == 0 {
            break;
        }
        let next = offset.saturating_add(entry.next_entry_offset as usize);
        if next <= offset {
            break;
        }
        offset = next;
    }

    Ok(totals)
}

impl FastSystemSampler for WindowsFastSampler {
    type Ext = ();

    fn sample_processes(
        &mut self,
        scratch: &mut ProcessSampleScratch<Self::Ext>,
    ) -> Result<Timestamp100Ns, PalError> {
        scratch.clear();

        let (mut used_bytes, mut is_full_info) = self.query_raw_processes()?;
        let timestamp = current_filetime_100ns();

        // Collect non-blocking top-level window classification & hung status.
        collect_visible_windows(
            &mut self.window_map,
            &mut self.window_titles,
            &mut self.utf16_title_buf,
        );

        // Snapshot cumulative ETW per-PID network & physical disk bytes into reusable scratch if active.
        let has_etw_net = self.etw_io.is_net_active();
        if has_etw_net {
            self.etw_io
                .snapshot_net_totals_into(&mut self.etw_net_totals_scratch);
        }
        let has_etw_disk = self.etw_io.is_disk_active();
        if has_etw_disk {
            self.etw_io
                .snapshot_disk_totals_into(&mut self.etw_disk_totals_scratch);
            self.tid_to_pid_scratch.clear();
        }

        let totals = loop {
            // SAFETY: `self.raw_proc_buf` is valid for `used_bytes <= raw_proc_buf.len() * 8`.
            let raw_bytes = unsafe {
                std::slice::from_raw_parts(self.raw_proc_buf.as_ptr().cast::<u8>(), used_bytes)
            };
            match parse_raw_process_buffer(
                raw_bytes,
                is_full_info,
                &self.window_map,
                &self.window_titles,
                has_etw_net.then_some(&self.etw_net_totals_scratch),
                has_etw_disk.then_some(&self.etw_disk_totals_scratch),
                has_etw_disk.then_some(&mut self.tid_to_pid_scratch),
                scratch,
            ) {
                Ok(parsed) => break parsed,
                Err(()) if is_full_info => {
                    tracing::debug!(
                        "SystemFullProcessInformation (148) layout mismatch; permanently falling back to class 5"
                    );
                    self.use_full_process_info = false;
                    scratch.clear();
                    if has_etw_disk {
                        self.tid_to_pid_scratch.clear();
                    }
                    let (fallback_bytes, fallback_full) = self.query_raw_processes()?;
                    used_bytes = fallback_bytes;
                    is_full_info = fallback_full;
                }
                Err(()) => break ParsedProcessTotals::default(),
            }
        };

        if has_etw_disk {
            self.etw_io.sync_tid_to_pid(&self.tid_to_pid_scratch);
        }

        // Populate pure kernel-mode D3DKMT per-process GPU telemetry (VRAM & utilization)
        // using strictly short-lived verified handles.
        // Skipped on Tick 0 when disabled by the coordinator so cold startup publishes
        // immediately before DXGI/D3DKMT loading & adapter discovery run on Tick 1.
        if self.per_process_gpu_enabled {
            self.gpu_sampler
                .sample_process_gpu_metrics(&mut scratch.samples);
        }

        // Populate system-wide performance summary alongside the process snapshot.
        let cpu_metrics = sample_cpu_counters(
            &mut self.raw_cpu_buf,
            &mut self.raw_interrupt_buf,
            &mut self.raw_idle_cycles_buf,
            &self.group_counts,
            &mut self.proc_cpu_accountant,
            None,
            None,
        );

        let mut perf = SystemPerfSample {
            timestamp,
            cpu_total_permille: cpu_metrics.cpu_total_permille,
            cpu_kernel_permille: cpu_metrics.cpu_kernel_permille,
            cpu_interrupt_permille: cpu_metrics.cpu_interrupt_permille,
            cpu_dpc_permille: cpu_metrics.cpu_dpc_permille,
            interrupts_per_sec: cpu_metrics.interrupts_per_sec,
            dpc_rate: cpu_metrics.dpc_rate,
            logical_cpu_count: self.logical_cpu_count,
            process_count: totals.total_processes,
            thread_count: totals.total_threads,
            handle_count: totals.total_handles,
            uptime_secs: current_uptime_secs(),
            ..SystemPerfSample::default()
        };
        populate_memory_counters(&mut perf, false);
        scratch.perf = perf;

        Ok(timestamp)
    }

    fn sample_performance(
        &mut self,
        scratch: &mut PerfSampleScratch,
    ) -> Result<Timestamp100Ns, PalError> {
        scratch.clear();

        let timestamp = current_filetime_100ns();
        let cpu_metrics = sample_cpu_counters(
            &mut self.raw_cpu_buf,
            &mut self.raw_interrupt_buf,
            &mut self.raw_idle_cycles_buf,
            &self.group_counts,
            &mut self.perf_cpu_accountant,
            Some(&mut scratch.per_core_permille),
            Some(&mut scratch.per_core_kernel_permille),
        );
        let (cpu_freq_mhz, cpu_base_freq_mhz) =
            sample_cpu_frequencies(&mut self.power_info_buf, self.logical_cpu_count);
        let (net_recv_bytes_per_sec, net_sent_bytes_per_sec) =
            self.net_sampler.sample(&mut scratch.networks);
        let gpu_summary = self.gpu_sampler.sample(&mut scratch.gpus);

        let mut sample = SystemPerfSample {
            timestamp,
            cpu_total_permille: cpu_metrics.cpu_total_permille,
            cpu_kernel_permille: cpu_metrics.cpu_kernel_permille,
            cpu_interrupt_permille: cpu_metrics.cpu_interrupt_permille,
            cpu_dpc_permille: cpu_metrics.cpu_dpc_permille,
            interrupts_per_sec: cpu_metrics.interrupts_per_sec,
            dpc_rate: cpu_metrics.dpc_rate,
            cpu_freq_mhz,
            cpu_base_freq_mhz,
            logical_cpu_count: self.logical_cpu_count,
            uptime_secs: current_uptime_secs(),
            net_recv_bytes_per_sec,
            net_sent_bytes_per_sec,
            gpu_util_permille: gpu_summary.util_permille,
            gpu_dedicated_used_bytes: gpu_summary.dedicated_used_bytes,
            gpu_dedicated_total_bytes: gpu_summary.dedicated_total_bytes,
            gpu_shared_used_bytes: gpu_summary.shared_used_bytes,
            ..SystemPerfSample::default()
        };
        populate_memory_counters(&mut sample, true);
        scratch.sample = sample;

        Ok(timestamp)
    }

    fn set_per_process_network_enabled(&mut self, enabled: bool) {
        if self.etw_net_requested == enabled {
            return;
        }
        self.etw_net_requested = enabled;
        self.reconcile_etw_providers();
    }

    fn set_per_process_disk_enabled(&mut self, enabled: bool) {
        if self.etw_disk_requested == enabled {
            return;
        }
        self.etw_disk_requested = enabled;
        self.reconcile_etw_providers();
    }

    fn is_per_process_disk_physical(&self) -> bool {
        self.etw_io.is_disk_active()
    }

    fn set_per_process_gpu_enabled(&mut self, enabled: bool) {
        self.per_process_gpu_enabled = enabled;
    }

    fn trim_dormant_buffers(&mut self) {
        // Release over-grown kernel query and window-title arenas while deeply dormant in tray.
        // Buffers re-grow lazily on the first wake tick.
        let baseline_proc_words = INITIAL_PROC_BUF_BYTES / size_of::<u64>();
        if self.raw_proc_buf.capacity() > baseline_proc_words {
            self.raw_proc_buf = vec![0u64; baseline_proc_words];
        }
        self.window_map.clear();
        self.window_map.shrink_to_fit();
        self.window_titles.clear();
        self.window_titles.shrink_to_fit();
        self.power_info_buf.clear();
        self.power_info_buf.shrink_to_fit();
        self.etw_net_totals_scratch.clear();
        self.etw_net_totals_scratch.shrink_to_fit();
        self.etw_disk_totals_scratch.clear();
        self.etw_disk_totals_scratch.shrink_to_fit();
        self.tid_to_pid_scratch.clear();
        self.tid_to_pid_scratch.shrink_to_fit();
    }
}

/// Returns the current system timestamp in 100-nanosecond FILETIME ticks.
#[inline]
fn current_filetime_100ns() -> Timestamp100Ns {
    let mut ft = FILETIME::default();
    // SAFETY: `GetSystemTimeAsFileTime` writes directly into initialized stack memory.
    unsafe {
        GetSystemTimeAsFileTime(&mut ft);
    }
    Timestamp100Ns::new(filetime_to_u64(ft))
}

/// Returns system uptime in whole seconds via `GetTickCount64`.
#[inline]
fn current_uptime_secs() -> u64 {
    // SAFETY: `GetTickCount64` has no preconditions.
    unsafe { GetTickCount64() / 1000 }
}

/// Queries the total number of active logical processors across all processor groups.
pub(crate) fn query_logical_cpu_count() -> u32 {
    // SAFETY: `GetActiveProcessorCount` accepts `ALL_PROCESSOR_GROUPS` safely.
    let count = unsafe { GetActiveProcessorCount(ALL_PROCESSOR_GROUPS) };
    if count > 0 {
        count
    } else {
        std::thread::available_parallelism()
            .map(|n| n.get() as u32)
            .unwrap_or(1)
    }
}

/// Populates physical memory, commit, kernel pool, and optionally global object counts.
fn populate_memory_counters(sample: &mut SystemPerfSample, include_counts: bool) {
    // SAFETY: `MEMORYSTATUSEX` is POD; `dwLength` is initialized before the Win32 call.
    let mut mem_status: MEMORYSTATUSEX = unsafe { zeroed() };
    mem_status.dwLength = size_of::<MEMORYSTATUSEX>() as u32;
    if unsafe { GlobalMemoryStatusEx(&mut mem_status) } != 0 {
        sample.mem_total_bytes = mem_status.ullTotalPhys;
        sample.mem_available_bytes = mem_status.ullAvailPhys;
        sample.mem_used_bytes = mem_status
            .ullTotalPhys
            .saturating_sub(mem_status.ullAvailPhys);
    }

    // SAFETY: `PERFORMANCE_INFORMATION` is POD; `cb` is initialized before the Win32 call.
    let mut perf_info: PERFORMANCE_INFORMATION = unsafe { zeroed() };
    perf_info.cb = size_of::<PERFORMANCE_INFORMATION>() as u32;
    if unsafe { GetPerformanceInfo(&mut perf_info, perf_info.cb) } != 0 {
        let page = perf_info.PageSize as u64;
        sample.mem_committed_bytes = (perf_info.CommitTotal as u64).saturating_mul(page);
        sample.mem_commit_limit_bytes = (perf_info.CommitLimit as u64).saturating_mul(page);
        sample.mem_paged_pool_bytes = (perf_info.KernelPaged as u64).saturating_mul(page);
        sample.mem_nonpaged_pool_bytes = (perf_info.KernelNonpaged as u64).saturating_mul(page);
        if include_counts {
            sample.process_count = perf_info.ProcessCount;
            sample.thread_count = perf_info.ThreadCount;
            sample.handle_count = perf_info.HandleCount;
            populate_memory_list_composition(sample, page, perf_info.SystemCache);
        }
    } else if include_counts {
        populate_memory_list_composition(sample, 4096, 0);
    }
}

/// Maps Windows NT `BasePriority` values to cross-platform [`ProcessPriority`].
#[inline]
fn map_base_priority(base_priority: i32) -> ProcessPriority {
    match base_priority {
        ..=4 => ProcessPriority::Idle,
        5..=6 => ProcessPriority::BelowNormal,
        7..=8 => ProcessPriority::Normal,
        9..=10 => ProcessPriority::AboveNormal,
        11..=15 => ProcessPriority::High,
        16.. => ProcessPriority::Realtime,
    }
}

/// Classifies core Windows operating-system processes when they do not host a visible app window.
fn is_windows_system_process(pid: u32, session_id: u32, image_name: &str) -> bool {
    if pid == 0 || pid == 4 || session_id == 0 {
        return true;
    }

    // Well-known interactive-session Windows shell and subsystem processes.
    const WINDOWS_IMAGES: &[&str] = &[
        "explorer.exe",
        "csrss.exe",
        "dwm.exe",
        "sihost.exe",
        "ctfmon.exe",
        "taskhostw.exe",
        "fontdrvhost.exe",
        "conhost.exe",
        "runtimebroker.exe",
        "startmenuexperiencehost.exe",
        "shellexperiencehost.exe",
        "searchhost.exe",
        "textinputhost.exe",
        "dllhost.exe",
        "svchost.exe",
        "winlogon.exe",
        "wininit.exe",
        "services.exe",
        "lsass.exe",
        "smss.exe",
        "registry",
        "memory compression",
        "secure system",
        "system interrupts",
    ];

    WINDOWS_IMAGES
        .iter()
        .any(|known| image_name.eq_ignore_ascii_case(known))
}

/// Stamps Windows-specific semantic [`ProcessStatusFlags`] from an executable image name so
/// platform-independent engine and UI crates never hardcode Windows `.exe` names.
fn windows_image_status_flags(image_name: &str) -> ProcessStatusFlags {
    let trimmed = image_name.trim();
    if trimmed.eq_ignore_ascii_case("dwm.exe") {
        return ProcessStatusFlags::CRITICAL;
    }
    if trimmed.eq_ignore_ascii_case("explorer.exe") {
        return ProcessStatusFlags::DESKTOP_SHELL | ProcessStatusFlags::INTERACTIVE_SHELL;
    }
    const INTERACTIVE_SHELLS: &[&str] = &[
        "cmd.exe",
        "conhost.exe",
        "openconsole.exe",
        "powershell.exe",
        "pwsh.exe",
        "wt.exe",
    ];
    if INTERACTIVE_SHELLS
        .iter()
        .any(|shell| trimmed.eq_ignore_ascii_case(shell))
    {
        return ProcessStatusFlags::INTERACTIVE_SHELL;
    }
    ProcessStatusFlags::empty()
}

#[cfg(test)]
mod suspended_tests {
    use super::*;

    #[test]
    fn is_thread_suspended_matches_suspended_and_wr_suspended_only() {
        assert!(is_thread_suspended(
            THREAD_STATE_WAITING,
            WAIT_REASON_SUSPENDED
        ));
        assert!(is_thread_suspended(
            THREAD_STATE_WAITING,
            WAIT_REASON_WR_SUSPENDED
        ));
        // Non-waiting thread state must never be treated as suspended.
        assert!(!is_thread_suspended(2, WAIT_REASON_SUSPENDED));
        assert!(!is_thread_suspended(1, WAIT_REASON_WR_SUSPENDED));
        // Normal scheduler / lock waits (UserRequest=6, WrQueue=15, WrResource=27, WrAlertByThreadId=37).
        for wait_reason in [0, 4, 6, 15, 27, 37, 42] {
            assert!(
                !is_thread_suspended(THREAD_STATE_WAITING, wait_reason),
                "wait_reason {wait_reason} must not be classified as suspended"
            );
        }
    }

    #[test]
    fn windows_image_status_flags_marks_dwm_explorer_and_shells() {
        assert_eq!(
            windows_image_status_flags("DWM.EXE"),
            ProcessStatusFlags::CRITICAL
        );
        assert_eq!(
            windows_image_status_flags("explorer.exe"),
            ProcessStatusFlags::DESKTOP_SHELL | ProcessStatusFlags::INTERACTIVE_SHELL
        );
        for shell in [
            "cmd.exe",
            "conhost.exe",
            "openconsole.exe",
            "powershell.exe",
            "pwsh.exe",
            "wt.exe",
        ] {
            assert_eq!(
                windows_image_status_flags(shell),
                ProcessStatusFlags::INTERACTIVE_SHELL,
                "{shell} should carry INTERACTIVE_SHELL"
            );
        }
        assert!(windows_image_status_flags("notepad.exe").is_empty());
    }
}
