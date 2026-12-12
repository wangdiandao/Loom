//! Process identity, hot sampling payloads, cold metadata, and CPU affinity masks.

use std::fmt;
use std::sync::Arc;

use bitflags::bitflags;
use serde::{Deserialize, Serialize};
use smallvec::SmallVec;

/// Composite process lifecycle identifier resistant to OS PID reuse.
///
/// Because operating systems recycle exited PIDs aggressively, Loom pairs
/// every PID with its creation timestamp (`create_time_100ns`) when tracking
/// selections, context-menu targets, parent-child relationships, and caches.
#[derive(
    Debug, Default, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize,
)]
pub struct ProcessKey {
    /// Operating-system numeric process identifier.
    pub pid: u32,
    /// Process creation timestamp in 100-nanosecond ticks.
    pub create_time_100ns: u64,
}

impl ProcessKey {
    /// Creates a new composite [`ProcessKey`].
    #[inline]
    pub const fn new(pid: u32, create_time_100ns: u64) -> Self {
        Self {
            pid,
            create_time_100ns,
        }
    }

    /// Returns `true` if `self` can validly be the parent of `child`
    /// (distinct PID and created no later than `child`).
    #[inline]
    pub const fn is_valid_parent_of(self, child: Self) -> bool {
        self.pid != child.pid && self.create_time_100ns <= child.create_time_100ns
    }
}

impl fmt::Display for ProcessKey {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "pid={} (created={})", self.pid, self.create_time_100ns)
    }
}

/// Top-level grouping category for the Processes view.
#[derive(
    Debug, Default, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize,
)]
pub enum ProcessCategory {
    /// Interactive desktop application with a visible top-level window.
    App,
    /// Non-interactive user or third-party background process.
    #[default]
    Background,
    /// Core operating-system process (e.g., Windows system services, Linux kernel/daemons, macOS system daemons).
    #[serde(alias = "Windows")]
    System,
}

bitflags! {
    /// Compact bitflags representing dynamic process status and attributes.
    #[derive(Debug, Default, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
    pub struct ProcessStatusFlags: u16 {
        /// All threads of the process are currently suspended.
        const SUSPENDED = 1 << 0;
        /// The primary UI window is not pumping messages (`IsHungAppWindow`).
        const NOT_RESPONDING = 1 << 1;
        /// Process is running in EcoQoS / Efficiency Mode.
        const EFFICIENCY_MODE = 1 << 2;
        /// Process token is elevated (Administrator / root).
        const ELEVATED = 1 << 3;
        /// Process is OS-protected (e.g., PPL / Protected Process).
        const PROTECTED = 1 << 4;
        /// Process is marked critical to OS stability.
        const CRITICAL = 1 << 5;
        /// System Idle pseudo-process (PID 0 on Windows).
        const SYSTEM_IDLE = 1 << 6;
        /// OS kernel / non-user-modifiable core process (e.g., Windows System/Idle, Linux `kthreadd`, macOS `kernel_task`).
        const KERNEL = 1 << 7;
        /// Process represents the restartable desktop shell / file explorer (e.g., Windows `explorer.exe`).
        const DESKTOP_SHELL = 1 << 8;
        /// Process is an interactive user shell / terminal host that stays visible when system processes are hidden.
        const INTERACTIVE_SHELL = 1 << 9;
    }
}

/// CPU instruction set architecture of a running process.
#[derive(Debug, Default, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub enum ProcessArch {
    /// Architecture could not be determined or access was denied.
    #[default]
    Unknown,
    /// 32-bit x86 (or WOW64 on x64/ARM64 Windows).
    X86,
    /// 64-bit x86-64 / AMD64.
    X64,
    /// 64-bit ARM64 / AArch64.
    Arm64,
    /// 64-bit ARM64EC hybrid ABI on Windows on ARM64.
    Arm64Ec,
}

/// UAC file/registry virtualization state of a process token.
#[derive(Debug, Default, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub enum UacVirtualization {
    /// Virtualization is not allowed for this process (e.g., 64-bit or elevated).
    NotAllowed,
    /// Virtualization is actively enabled.
    Enabled,
    /// Virtualization is supported but disabled.
    Disabled,
    /// Virtualization status is unavailable or unsupported.
    #[default]
    Unknown,
}

/// Scheduling priority class of a process, ordered from lowest to highest.
#[derive(
    Debug, Default, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize,
)]
pub enum ProcessPriority {
    /// Lowest priority class; runs only when the system is idle.
    Idle,
    /// Lower than normal priority.
    BelowNormal,
    /// Standard default process priority.
    #[default]
    Normal,
    /// Higher than normal priority.
    AboveNormal,
    /// High priority for time-sensitive workloads.
    High,
    /// Highest possible priority class; may starve OS threads if misused.
    Realtime,
}

/// Signer category embedded inside a kernel-protected process level (Windows `PS_PROTECTED_SIGNER`).
#[derive(
    Debug, Default, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize,
)]
#[repr(u8)]
pub enum ProcessProtectionSigner {
    /// No protection signer.
    #[default]
    None = 0,
    /// Authenticode-signed protected process.
    Authenticode = 1,
    /// Code generation protected process.
    CodeGen = 2,
    /// Antimalware / security agent (e.g., Windows Defender `MsMpEng.exe`).
    Antimalware = 3,
    /// Local Security Authority (`lsass.exe`).
    Lsa = 4,
    /// Core Windows OS component.
    Windows = 5,
    /// Windows Trusted Computing Base (`csrss.exe`, `services.exe`, `wininit.exe`).
    WinTcb = 6,
    /// Windows System / kernel-adjacent process.
    WinSystem = 7,
    /// Protected store / packaged application.
    App = 8,
    /// Unrecognized non-zero protection signer value.
    Other = 255,
}

impl ProcessProtectionSigner {
    /// Decodes a raw Windows `PS_PROTECTED_SIGNER` nibble (`0..=15`) into a typed signer.
    #[inline]
    pub const fn from_raw(raw: u8) -> Self {
        match raw {
            0 => Self::None,
            1 => Self::Authenticode,
            2 => Self::CodeGen,
            3 => Self::Antimalware,
            4 => Self::Lsa,
            5 => Self::Windows,
            6 => Self::WinTcb,
            7 => Self::WinSystem,
            8 => Self::App,
            _ => Self::Other,
        }
    }

    /// Returns a concise human-readable signer label suitable for UI badges.
    #[inline]
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::None => "None",
            Self::Authenticode => "Authenticode",
            Self::CodeGen => "CodeGen",
            Self::Antimalware => "Antimalware",
            Self::Lsa => "Lsa",
            Self::Windows => "Windows",
            Self::WinTcb => "WinTcb",
            Self::WinSystem => "WinSystem",
            Self::App => "App",
            Self::Other => "Other",
        }
    }
}

/// Kernel process protection level reported by OS protection queries
/// (e.g., Windows `NtQueryInformationProcess(ProcessProtectionInformation)`).
#[derive(
    Debug, Default, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize,
)]
pub enum ProcessProtectionLevel {
    /// Standard unprotected user-mode process.
    #[default]
    None,
    /// Protected Process Light (PPL) with the associated kernel signer tier.
    ProtectedLight(ProcessProtectionSigner),
    /// Full Protected Process (PP) with the associated kernel signer tier.
    Protected(ProcessProtectionSigner),
}

impl ProcessProtectionLevel {
    /// Decodes the packed Windows `PS_PROTECTION.Level` byte (`type` in bits `0..3`, `signer` in bits `4..8`).
    #[inline]
    pub const fn from_ps_protection_byte(level: u8) -> Self {
        let prot_type = level & 0x07;
        let signer = ProcessProtectionSigner::from_raw(level >> 4);
        match prot_type {
            1 => Self::ProtectedLight(signer),
            2 => Self::Protected(signer),
            _ => Self::None,
        }
    }

    /// Returns `true` when the process is OS-protected (either PPL or full Protected Process).
    ///
    /// Upper layers use this helper to display protection badges and suppress futile UAC
    /// elevation prompts for processes that even an Administrator token cannot modify.
    #[inline]
    pub const fn is_protected(self) -> bool {
        !matches!(self, Self::None)
    }

    /// Returns `true` specifically for Protected Process Light (PPL) processes.
    #[inline]
    pub const fn is_ppl(self) -> bool {
        matches!(self, Self::ProtectedLight(_))
    }

    /// Returns the protection signer when protected, or `None` for unprotected processes.
    #[inline]
    pub const fn signer(self) -> Option<ProcessProtectionSigner> {
        match self {
            Self::None => None,
            Self::ProtectedLight(signer) | Self::Protected(signer) => Some(signer),
        }
    }

    /// Returns a compact badge prefix (`"PPL"` or `"PP"`) when protected.
    #[inline]
    pub const fn kind_label(self) -> Option<&'static str> {
        match self {
            Self::None => None,
            Self::ProtectedLight(_) => Some("PPL"),
            Self::Protected(_) => Some("PP"),
        }
    }
}

/// Transient lifecycle highlight state for a process row in the Processes/Details tables.
#[derive(Debug, Default, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub enum ProcessLifecycleState {
    /// Steady-state live process.
    #[default]
    Normal,
    /// Newly spawned process currently within the creation highlight window.
    New,
    /// Recently exited process retained briefly as a ghost row before removal.
    Terminated,
}

/// Process I/O scheduling priority hint (maps to Windows `IO_PRIORITY_HINT`).
#[derive(
    Debug, Default, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize,
)]
#[repr(u8)]
pub enum IoPriority {
    /// Background / lowest I/O priority (`IoPriorityVeryLow = 0`).
    VeryLow = 0,
    /// Below-normal I/O priority (`IoPriorityLow = 1`).
    Low = 1,
    /// Standard default I/O priority (`IoPriorityNormal = 2`).
    #[default]
    Normal = 2,
    /// Elevated I/O priority (`IoPriorityHigh = 3`, typically requires elevation).
    High = 3,
}

impl IoPriority {
    /// Converts a raw OS `IO_PRIORITY_HINT` integer (`0..=3`) into an [`IoPriority`].
    #[inline]
    pub const fn from_raw(raw: u32) -> Option<Self> {
        match raw {
            0 => Some(Self::VeryLow),
            1 => Some(Self::Low),
            2 => Some(Self::Normal),
            3 => Some(Self::High),
            _ => None,
        }
    }

    /// Returns the raw OS `IO_PRIORITY_HINT` integer value (`0..=3`).
    #[inline]
    pub const fn as_raw(self) -> u32 {
        self as u32
    }
}

/// Process memory page priority level (maps to Windows `MEMORY_PRIORITY_*`, `0..=5`).
#[derive(
    Debug, Default, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize,
)]
#[repr(u8)]
pub enum PagePriority {
    /// Lowest page priority (`0`).
    Lowest = 0,
    /// Very low page priority (`MEMORY_PRIORITY_VERY_LOW = 1`).
    VeryLow = 1,
    /// Low page priority (`MEMORY_PRIORITY_LOW = 2`).
    Low = 2,
    /// Medium page priority (`MEMORY_PRIORITY_MEDIUM = 3`).
    Medium = 3,
    /// Below-normal page priority (`MEMORY_PRIORITY_BELOW_NORMAL = 4`).
    BelowNormal = 4,
    /// Standard default page priority (`MEMORY_PRIORITY_NORMAL = 5`).
    #[default]
    Normal = 5,
}

impl PagePriority {
    /// Converts a raw OS `MEMORY_PRIORITY_*` integer (`0..=5`) into a [`PagePriority`].
    #[inline]
    pub const fn from_raw(raw: u32) -> Option<Self> {
        match raw {
            0 => Some(Self::Lowest),
            1 => Some(Self::VeryLow),
            2 => Some(Self::Low),
            3 => Some(Self::Medium),
            4 => Some(Self::BelowNormal),
            5 => Some(Self::Normal),
            _ => None,
        }
    }

    /// Returns the raw OS `MEMORY_PRIORITY_*` integer value (`0..=5`).
    #[inline]
    pub const fn as_raw(self) -> u32 {
        self as u32
    }
}

/// Offline Authenticode / catalog binary signature verification outcome.
#[derive(Debug, Default, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub enum SignatureStatus {
    /// Signature has not yet been probed or offline verification is unsupported.
    #[default]
    Unknown,
    /// Embedded or catalog signature verified against the local trust store without network I/O.
    Verified,
    /// Binary has no embedded or catalog Authenticode signature.
    Unsigned,
    /// Binary signature is malformed, corrupted, or failed cryptographic verification.
    Invalid,
    /// Binary certificate is revoked or explicitly distrusted by local policy.
    Distrusted,
}

impl SignatureStatus {
    /// Returns `true` when the binary passed local offline signature verification.
    #[inline]
    pub const fn is_verified(self) -> bool {
        matches!(self, Self::Verified)
    }
}

/// Mandatory token integrity level for a running process.
#[derive(
    Debug, Default, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize,
)]
pub enum IntegrityLevel {
    /// Integrity level could not be queried or is unavailable.
    #[default]
    Unknown,
    /// Untrusted integrity level (`S-1-16-0`).
    Untrusted,
    /// Low integrity level (`S-1-16-4096`, e.g., browser renderers / sandboxes).
    Low,
    /// Standard medium integrity level (`S-1-16-8192`).
    Medium,
    /// Medium-plus integrity level (`S-1-16-8448`, UIAccess).
    MediumPlus,
    /// High / elevated administrator integrity level (`S-1-16-12288`).
    High,
    /// System integrity level (`S-1-16-16384`).
    System,
    /// Protected process integrity level (`S-1-16-20480`).
    Protected,
}

/// Kernel scheduler state of an individual OS thread.
#[derive(Debug, Default, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub enum ThreadState {
    /// Thread has been created and initialized (`0`).
    Initialized,
    /// Thread is ready to run on a processor (`1`).
    Ready,
    /// Thread is actively executing on a processor (`2`).
    Running,
    /// Thread has been selected to run next on a specific processor (`3`).
    Standby,
    /// Thread execution has terminated (`4`).
    Terminated,
    /// Thread is blocked waiting on a kernel dispatcher object (`5`).
    Waiting,
    /// Thread is waiting for its kernel stack to be paged in (`6`).
    Transition,
    /// Thread is queued on a deferred ready list (`7`).
    DeferredReady,
    /// Thread is waiting on a kernel gate (`8`).
    GateWait,
    /// Thread state is unmapped or unavailable.
    #[default]
    Unknown,
}

impl ThreadState {
    /// Decodes a raw Windows `KTHREAD_STATE` value (`0..=8`) into a [`ThreadState`].
    #[inline]
    pub const fn from_kthread_state(raw: u32) -> Self {
        match raw {
            0 => Self::Initialized,
            1 => Self::Ready,
            2 => Self::Running,
            3 => Self::Standby,
            4 => Self::Terminated,
            5 => Self::Waiting,
            6 => Self::Transition,
            7 => Self::DeferredReady,
            8 => Self::GateWait,
            _ => Self::Unknown,
        }
    }
}

#[inline]
const fn default_rule_enabled() -> bool {
    true
}

/// Persistent per-process policy rule (lightweight UserNotes) stored in `settings.toml`
/// and automatically applied when a matching process is observed.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ProcessRule {
    /// Executable image name (e.g., `"ffmpeg.exe"`) or full normalized path to match.
    pub exe_name_or_path: String,
    /// Optional CPU scheduling priority override.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub priority: Option<ProcessPriority>,
    /// Optional I/O scheduling priority override.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub io_priority: Option<IoPriority>,
    /// Optional memory page priority override.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub page_priority: Option<PagePriority>,
    /// Optional Efficiency Mode (`EcoQoS`) override.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub efficiency_mode: Option<bool>,
    /// Optional 64-bit CPU affinity mask override (group 0).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub affinity_mask: Option<u64>,
    /// Optional user-defined annotation/note attached to this executable.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub note: Option<String>,
    /// Whether this rule is actively enforced on process launch.
    #[serde(default = "default_rule_enabled")]
    pub enabled: bool,
}

impl Default for ProcessRule {
    fn default() -> Self {
        Self {
            exe_name_or_path: String::new(),
            priority: None,
            io_priority: None,
            page_priority: None,
            efficiency_mode: None,
            affinity_mask: None,
            note: None,
            enabled: true,
        }
    }
}

impl ProcessRule {
    /// Returns `true` if at least one runtime enforcement action is configured on this rule.
    #[inline]
    pub const fn has_actions(&self) -> bool {
        self.priority.is_some()
            || self.io_priority.is_some()
            || self.page_priority.is_some()
            || self.efficiency_mode.is_some()
            || self.affinity_mask.is_some()
    }
}

/// Multi-group CPU affinity bitmask supporting systems with more than 64 logical CPUs.
///
/// Bits are organized in 64-CPU groups (`groups[cpu_idx / 64]`, bit `cpu_idx % 64`).
/// Up to 128 logical CPUs are stored inline without heap allocation.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct CpuAffinityMask {
    /// 64-bit bitmasks, one per processor group.
    pub groups: SmallVec<[u64; 2]>,
    /// Total logical CPU count represented by this mask.
    pub logical_cpu_count: u32,
}

impl CpuAffinityMask {
    /// Creates an affinity mask with no CPUs enabled for `logical_cpu_count` CPUs.
    pub fn empty(logical_cpu_count: u32) -> Self {
        let group_count = (logical_cpu_count as usize).div_ceil(64);
        let mut groups = SmallVec::with_capacity(group_count);
        groups.resize(group_count, 0);
        Self {
            groups,
            logical_cpu_count,
        }
    }

    /// Creates an affinity mask with all `logical_cpu_count` CPUs enabled.
    pub fn all(logical_cpu_count: u32) -> Self {
        if logical_cpu_count == 0 {
            return Self {
                groups: SmallVec::new(),
                logical_cpu_count: 0,
            };
        }
        let full_groups = (logical_cpu_count / 64) as usize;
        let rem_bits = logical_cpu_count % 64;
        let group_count = full_groups + usize::from(rem_bits > 0);
        let mut groups = SmallVec::with_capacity(group_count);
        groups.resize(full_groups, u64::MAX);
        if rem_bits > 0 {
            groups.push((1u64 << rem_bits) - 1);
        }
        Self {
            groups,
            logical_cpu_count,
        }
    }

    /// Returns `true` if logical CPU `cpu_idx` is enabled in this mask.
    #[inline]
    pub fn is_enabled(&self, cpu_idx: u32) -> bool {
        if cpu_idx >= self.logical_cpu_count {
            return false;
        }
        let group_idx = (cpu_idx / 64) as usize;
        let bit_idx = cpu_idx % 64;
        self.groups
            .get(group_idx)
            .is_some_and(|&mask| (mask & (1u64 << bit_idx)) != 0)
    }

    /// Enables or disables logical CPU `cpu_idx`.
    ///
    /// Returns `false` if `cpu_idx >= self.logical_cpu_count`.
    #[inline]
    pub fn set(&mut self, cpu_idx: u32, enabled: bool) -> bool {
        if cpu_idx >= self.logical_cpu_count {
            return false;
        }
        let group_idx = (cpu_idx / 64) as usize;
        let bit_idx = cpu_idx % 64;
        if self.groups.len() <= group_idx {
            self.groups.resize(group_idx + 1, 0);
        }
        let bit = 1u64 << bit_idx;
        if enabled {
            self.groups[group_idx] |= bit;
        } else {
            self.groups[group_idx] &= !bit;
        }
        true
    }

    /// Returns the total number of enabled logical CPUs across all groups.
    #[inline]
    pub fn enabled_count(&self) -> u32 {
        self.groups.iter().map(|mask| mask.count_ones()).sum()
    }

    /// Returns `true` if no logical CPUs are enabled.
    #[inline]
    pub fn is_empty(&self) -> bool {
        self.groups.iter().all(|&mask| mask == 0)
    }

    /// Returns the number of 64-CPU processor groups in this mask.
    #[inline]
    pub fn group_count(&self) -> usize {
        self.groups.len()
    }
}

/// High-frequency, `Copy` per-process metrics written into reusable scratch buffers.
///
/// String fields (`name`, `window_title`) are stored as `(offset, len)` slices
/// referencing the companion string arena in `ProcessSampleScratch` to eliminate
/// per-process heap allocations on the fast sampling path.
#[derive(Debug, Default, Clone, Copy, PartialEq, Eq)]
pub struct ProcessHotSample<Ext = ()> {
    /// Composite process lifecycle identifier.
    pub key: ProcessKey,
    /// Parent process identifier reported by the kernel.
    pub parent_pid: u32,
    /// OS login session identifier.
    pub session_id: u32,
    /// Active OS thread count.
    pub thread_count: u32,
    /// Open kernel handle / file descriptor count.
    pub handle_count: u32,
    /// Cumulative kernel-mode CPU time in 100-nanosecond ticks.
    pub kernel_time_100ns: u64,
    /// Cumulative user-mode CPU time in 100-nanosecond ticks.
    pub user_time_100ns: u64,
    /// Private working set memory in bytes.
    pub private_working_set_bytes: u64,
    /// Total resident working set memory in bytes.
    pub working_set_bytes: u64,
    /// Private committed virtual memory in bytes.
    pub commit_bytes: u64,
    /// Cumulative disk/storage bytes read.
    pub disk_read_bytes: u64,
    /// Cumulative disk/storage bytes written.
    pub disk_write_bytes: u64,
    /// Cumulative network bytes received.
    pub net_recv_bytes: u64,
    /// Cumulative network bytes sent.
    pub net_sent_bytes: u64,
    /// Dedicated GPU video memory currently used in bytes.
    pub gpu_dedicated_bytes: u64,
    /// Shared system GPU memory currently used in bytes.
    pub gpu_shared_bytes: u64,
    /// Instantaneous GPU utilization in permille (`0..=1000`).
    pub gpu_util_permille: u16,
    /// Current scheduling priority class.
    pub priority: ProcessPriority,
    /// Grouping category for the Processes view.
    pub category: ProcessCategory,
    /// Dynamic process status flags.
    pub status: ProcessStatusFlags,
    /// Byte offset of the image/process name in the scratch string arena.
    pub name_offset: u32,
    /// Byte length of the image/process name in the scratch string arena.
    pub name_len: u16,
    /// Byte offset of the primary window title in the scratch string arena.
    pub window_title_offset: u32,
    /// Byte length of the primary window title in the scratch string arena.
    pub window_title_len: u16,
    /// Platform-specific zero-overhead extension payload (defaults to `()`).
    pub ext: Ext,
}

/// Downsampled RGBA8 executable icon cached across processes sharing an image.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ExeIconRgba {
    /// Icon width in pixels (typically `20`).
    pub width: u16,
    /// Icon height in pixels (typically `20`).
    pub height: u16,
    /// Tightly packed RGBA8 pixel buffer (`width * height * 4` bytes).
    pub rgba: Arc<[u8]>,
}

/// Path-deduplicated static metadata for an executable binary.
///
/// Probed asynchronously on the slow-lane bulkhead pool and shared via `Arc`
/// across all process instances launched from the same normalized path.
#[derive(Debug, Default, Clone, PartialEq, Eq)]
pub struct ExeStaticAsset {
    /// Normalized canonical executable path used as the cache key.
    pub normalized_path: Arc<str>,
    /// Publisher / company name from version resources or signature metadata.
    pub publisher: Option<Arc<str>>,
    /// Human-friendly file description from binary resources.
    pub file_description: Option<Arc<str>>,
    /// Downsampled RGBA icon, if available.
    pub icon: Option<ExeIconRgba>,
    /// `true` if the binary resides on a UNC or network-mapped drive and bypassed deep I/O.
    pub is_network_path: bool,
    /// Offline Authenticode / catalog signature verification status for the binary.
    pub signature_status: SignatureStatus,
    /// Verified certificate subject / signer display name, if signed.
    pub signer_name: Option<Arc<str>>,
}

/// Infrequently changing per-process metadata resolved asynchronously on the slow lane.
#[derive(Debug, Default, Clone, PartialEq, Eq)]
pub struct ProcessColdMeta {
    /// Process lifecycle key this metadata belongs to.
    pub key: ProcessKey,
    /// Full executable image path, if accessible.
    pub exe_path: Option<Arc<str>>,
    /// Process command line, if accessible.
    pub command_line: Option<Arc<str>>,
    /// Owning user account name (e.g., `DOMAIN\User` or `SYSTEM`).
    pub user_name: Option<Arc<str>>,
    /// Process CPU architecture.
    pub arch: ProcessArch,
    /// UAC virtualization state.
    pub uac_virtualization: UacVirtualization,
    /// Whether the process is running in Efficiency Mode (`EcoQoS`).
    pub efficiency_mode: bool,
    /// Whether the process token is elevated (Administrator / root).
    pub is_elevated: bool,
    /// Kernel process protection level (`None`, PPL, or full Protected Process).
    pub protection: ProcessProtectionLevel,
    /// Current process I/O priority hint, if readable.
    pub io_priority: Option<IoPriority>,
    /// Current process memory page priority, if readable.
    pub page_priority: Option<PagePriority>,
    /// Offline Authenticode / catalog signature verification status.
    pub signature_status: SignatureStatus,
    /// Verified certificate subject / signer display name, if signed.
    pub signer_name: Option<Arc<str>>,
    /// Optional platform application package/group identity (e.g., Windows MSIX/UWP
    /// Package Family Name), used to group multi-process packaged apps together.
    pub app_group_id: Option<Arc<str>>,
    /// Shared path-level static executable asset.
    pub asset: Option<Arc<ExeStaticAsset>>,
}

/// Classification of a suspected per-process resource leak anomaly.
#[derive(Debug, Default, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub enum LeakKind {
    /// Sustained growth in open OS handles / file descriptors.
    #[default]
    Handles,
    /// Sustained growth in spawned child processes.
    Children,
    /// Accumulation of orphaned helper processes whose parent exited.
    Orphans,
}

/// Advisory resource-leak warning attached to a live process row.
#[derive(Debug, Default, Clone, PartialEq, Eq)]
pub struct LeakWarning {
    /// Category of leak heuristic that triggered.
    pub kind: LeakKind,
    /// Human-readable summary of the anomaly.
    pub summary: Arc<str>,
    /// Latest observed metric value (e.g., current handle count).
    pub current_value: u64,
    /// Baseline metric value recorded when observation started.
    pub baseline_value: u64,
}
