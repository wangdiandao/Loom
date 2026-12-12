//! Windows slow-lane bulkhead metadata prober with `300 ms` [`CircuitBreaker`]
//! and mandatory UNC / network-drive bypass.
//!
//! Strictly observes Loom's Windows anti-hang red lines:
//! - Command lines are read via `ntdll!NtQueryInformationProcess(ProcessCommandLineInformation)`
//!   — NEVER cross-process `ReadProcessMemory` on target PEB.
//! - Target handles are opened with minimal `PROCESS_QUERY_LIMITED_INFORMATION`, validated
//!   against [`ProcessKey::create_time_100ns`], and immediately closed via an RAII handle guard.
//! - UNC (`\\server\share`, `\\?\UNC\...`) and `DRIVE_REMOTE` paths skip disk PE reads and
//!   fall back to memory-only `SHGetFileInfoW(..., SHGFI_USEFILEATTRIBUTES)`.
//! - Local PE version info reads only local resources (`CompanyName` / `FileDescription`)
//!   with zero online CRL/OCSP network traffic, and GDI icon bitmaps are released via RAII
//!   guards to prevent handle leaks.

mod asset_cache;
mod icon;
mod inspector;
mod pe_arch;
mod pe_version;
mod process_meta;
mod signature;
#[cfg(test)]
mod tests;
mod wts_users;

use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::ptr;
use std::sync::Arc;
use std::time::Instant;

use loom_pal_api::{PalError, SlowMetadataProber};
use loom_types::{
    DiskDeviceSample, ExeStaticAsset, FileLockHolder, HardwareStaticInfo, ProcessArch,
    ProcessColdMeta, ProcessKey, ProcessModuleInfo, ProcessProtectionLevel, ProcessSecurityInfo,
    ProcessSocketRecord, ProcessThreadInfo, SignatureStatus, UacVirtualization,
};
use parking_lot::RwLock;
use windows_sys::Win32::Foundation::{S_FALSE, S_OK};
use windows_sys::Win32::Globalization::GetUserDefaultUILanguage;
use windows_sys::Win32::Storage::FileSystem::GetDriveTypeW;
use windows_sys::Win32::System::Com::{
    COINIT_APARTMENTTHREADED, COINIT_DISABLE_OLE1DDE, CoInitializeEx, CoUninitialize,
};
use windows_sys::Win32::System::Threading::PROCESS_QUERY_LIMITED_INFORMATION;
use windows_sys::Win32::System::WindowsProgramming::DRIVE_REMOTE;
use windows_sys::Win32::UI::WindowsAndMessaging::{GetSystemMetrics, SM_CXSMICON};

use crate::circuit_breaker::CircuitBreaker;
use crate::handle::{NtDosDriveMap, ensure_debug_privilege_enabled, open_verified_process};
use crate::perf::cpu::probe_hardware_static_info as probe_win_hardware_static_info;
use crate::perf::disk::DiskPerformanceProber;
use crate::updater::sha256::CngSha256;

use self::asset_cache::{AssetDiskCache, FileStamp, file_stamp_for_path};
pub(crate) use self::icon::{
    extract_icon_rgba, extract_icon_rgba_with_lock_wait, generic_exe_icon_rgba,
    resample_rgba_premultiplied,
};
use self::inspector::{ModuleVersionCache, ThreadCpuCache};
use self::pe_arch::{PeImageArchInfo, inspect_pe_arch_from_path};
pub(crate) use self::pe_version::{read_pe_version_info, read_pe_version_info_full};
use self::process_meta::{
    query_efficiency_mode, query_io_priority, query_page_priority, query_process_arch,
    query_process_command_line, query_process_image_path, query_process_image_path_no_handle,
    query_process_package_family_name, query_process_protection, query_token_metadata,
};
use self::signature::verify_file_signature_offline;
use self::wts_users::WtsProcessUserCache;

/// Upper bound on cached local PE architecture inspections to prevent unbounded growth.
const MAX_PE_ARCH_CACHE_ENTRIES: usize = 4_096;

/// Upper bound on in-memory offline Authenticode signature cache entries.
const MAX_SIGNATURE_CACHE_ENTRIES: usize = 4_096;

type SignatureCacheEntry = (FileStamp, SignatureStatus, Option<Arc<str>>);

/// Minimum and maximum clamped physical pixel dimensions for extracted small app icons.
const MIN_ICON_DIM: u16 = 16;
const MAX_ICON_DIM: u16 = 64;

/// Returns the system DPI-matched physical pixel dimension for a `16px` logical UI icon
/// (e.g. `16` at 100% DPI, `20` at 125%, `24` at 150%, `32` at 200%).
#[inline]
pub(crate) fn target_icon_dim() -> u16 {
    // SAFETY: `GetSystemMetrics` is a pure read-only Win32 query.
    let raw = unsafe { GetSystemMetrics(SM_CXSMICON) };
    if raw <= 0 {
        MIN_ICON_DIM
    } else {
        (raw as u16).clamp(MIN_ICON_DIM, MAX_ICON_DIM)
    }
}

/// Thread-local RAII COM STA initializer so Shell APIs work reliably on slow-lane worker threads.
struct ComThreadGuard {
    should_uninit: bool,
}

impl Drop for ComThreadGuard {
    fn drop(&mut self) {
        if self.should_uninit {
            // SAFETY: Paired with a successful `CoInitializeEx` on this exact thread.
            unsafe {
                CoUninitialize();
            }
        }
    }
}

thread_local! {
    static COM_STA_GUARD: ComThreadGuard = {
        // SAFETY: Initializes COM apartment-threaded mode on the current worker thread if needed.
        let hr = unsafe {
            CoInitializeEx(
                ptr::null(),
                (COINIT_APARTMENTTHREADED | COINIT_DISABLE_OLE1DDE) as u32,
            )
        };
        ComThreadGuard {
            should_uninit: hr == S_OK || hr == S_FALSE,
        }
    };
}

/// Ensures COM STA is initialized on the calling thread for Shell icon extraction.
#[inline]
pub(crate) fn ensure_com_initialized() {
    COM_STA_GUARD.with(|_| {});
}

/// Windows slow-lane bulkhead metadata prober.
///
/// Wraps a `300 ms` [`CircuitBreaker`] (`60 s` cooldown), a per-drive `GetDriveTypeW`
/// cache for network-drive bypass, a local PE architecture/CHPE inspection cache,
/// a persistent bounded disk LRU cache for local executable icons and version info,
/// and a binary-SID -> account-name cache.
#[derive(Debug)]
pub struct WindowsSlowProber {
    circuit_breaker: CircuitBreaker,
    drive_type_cache: RwLock<HashMap<u8, u32>>,
    pub(super) nt_drive_map: NtDosDriveMap,
    pub(super) sid_cache: RwLock<HashMap<Vec<u8>, Arc<str>>>,
    wts_user_cache: WtsProcessUserCache,
    pe_arch_cache: RwLock<HashMap<String, Option<PeImageArchInfo>>>,
    signature_cache: RwLock<HashMap<String, SignatureCacheEntry>>,
    pub(super) module_version_cache: ModuleVersionCache,
    thread_cpu_cache: ThreadCpuCache,
    asset_disk_cache: AssetDiskCache,
    disk_prober: DiskPerformanceProber,
}

impl Default for WindowsSlowProber {
    fn default() -> Self {
        Self::new()
    }
}

impl WindowsSlowProber {
    /// Creates a new Windows slow-lane prober with default `300 ms` / `60 s` circuit breaker
    /// and persistent local icon cache under `%LOCALAPPDATA%\Loom\cache\exe_assets_v1.bin`.
    pub fn new() -> Self {
        Self::with_circuit_breaker(CircuitBreaker::default())
    }

    /// Creates a prober with an explicitly configured [`CircuitBreaker`].
    pub fn with_circuit_breaker(circuit_breaker: CircuitBreaker) -> Self {
        Self {
            circuit_breaker,
            drive_type_cache: RwLock::new(HashMap::new()),
            nt_drive_map: NtDosDriveMap::new(),
            sid_cache: RwLock::new(HashMap::new()),
            wts_user_cache: WtsProcessUserCache::default(),
            pe_arch_cache: RwLock::new(HashMap::new()),
            signature_cache: RwLock::new(HashMap::new()),
            module_version_cache: RwLock::new(HashMap::new()),
            thread_cpu_cache: ThreadCpuCache::default(),
            asset_disk_cache: AssetDiskCache::open_default(target_icon_dim()),
            disk_prober: DiskPerformanceProber::new(),
        }
    }

    /// Creates a prober with an explicit circuit breaker and disk icon cache path
    /// (`None` disables disk persistence, ideal for isolated tests).
    pub fn with_asset_cache_path(
        circuit_breaker: CircuitBreaker,
        cache_path: Option<PathBuf>,
    ) -> Self {
        Self {
            circuit_breaker,
            drive_type_cache: RwLock::new(HashMap::new()),
            nt_drive_map: NtDosDriveMap::new(),
            sid_cache: RwLock::new(HashMap::new()),
            wts_user_cache: WtsProcessUserCache::default(),
            pe_arch_cache: RwLock::new(HashMap::new()),
            signature_cache: RwLock::new(HashMap::new()),
            module_version_cache: RwLock::new(HashMap::new()),
            thread_cpu_cache: ThreadCpuCache::default(),
            asset_disk_cache: AssetDiskCache::open_at(cache_path, target_icon_dim()),
            disk_prober: DiskPerformanceProber::new(),
        }
    }

    /// Returns a reference to the internal [`CircuitBreaker`].
    #[inline]
    pub fn circuit_breaker(&self) -> &CircuitBreaker {
        &self.circuit_breaker
    }

    /// Looks up cached offline Authenticode status for `exe_path`, running offline verification
    /// inside [`Self::circuit_breaker`] on cache miss (strictly bypassing UNC / `DRIVE_REMOTE`).
    pub(super) fn probe_signature_cached(
        &self,
        exe_path: &str,
    ) -> (SignatureStatus, Option<Arc<str>>) {
        let trimmed = exe_path.trim();
        if trimmed.is_empty() || self.is_network_path(trimmed) {
            return (SignatureStatus::Unknown, None);
        }

        let cache_key = trimmed.to_ascii_lowercase();
        let stamp = file_stamp_for_path(trimmed);
        if let Some(st) = stamp {
            if let Some((cached_stamp, status, signer)) =
                self.signature_cache.read().get(&cache_key)
                && *cached_stamp == st
            {
                return (*status, signer.clone());
            }
            if let Some(cached) = self.asset_disk_cache.lookup_signature(trimmed, st)
                && cached.0 != SignatureStatus::Unknown
            {
                self.insert_signature_cache(cache_key, st, cached.0, cached.1.clone());
                return cached;
            }
        }

        let target = circuit_target_key(trimmed);
        if self.circuit_breaker.check(&target).is_err() {
            return (SignatureStatus::Unknown, None);
        }

        let start = Instant::now();
        let (status, signer) = verify_file_signature_offline(trimmed);
        let elapsed = start.elapsed();
        if self
            .circuit_breaker
            .record_failure_or_timeout(&target, elapsed)
        {
            tracing::warn!(
                target = %target,
                path = %trimmed,
                elapsed_ms = elapsed.as_millis() as u64,
                "slow-lane signature probe exceeded 300ms budget; circuit breaker tripped"
            );
        } else {
            self.circuit_breaker.record_success(&target);
        }

        if let Some(st) = stamp
            && status != SignatureStatus::Unknown
        {
            self.insert_signature_cache(cache_key, st, status, signer.clone());
        }

        (status, signer)
    }

    fn insert_signature_cache(
        &self,
        cache_key: String,
        stamp: FileStamp,
        status: SignatureStatus,
        signer: Option<Arc<str>>,
    ) {
        let mut guard = self.signature_cache.write();
        if guard.len() >= MAX_SIGNATURE_CACHE_ENTRIES {
            guard.clear();
        }
        guard.insert(cache_key, (stamp, status, signer));
    }

    /// Non-blocking cache-only signature lookup used during fast `probe_process` metadata sweeps.
    fn lookup_cached_signature(
        &self,
        exe_path: Option<&str>,
    ) -> (SignatureStatus, Option<Arc<str>>) {
        let Some(trimmed) = exe_path.map(str::trim).filter(|p| !p.is_empty()) else {
            return (SignatureStatus::Unknown, None);
        };
        if self.is_network_path(trimmed) {
            return (SignatureStatus::Unknown, None);
        }
        let Some(stamp) = file_stamp_for_path(trimmed) else {
            return (SignatureStatus::Unknown, None);
        };
        let cache_key = trimmed.to_ascii_lowercase();
        if let Some((cached_stamp, status, signer)) = self.signature_cache.read().get(&cache_key)
            && *cached_stamp == stamp
        {
            return (*status, signer.clone());
        }
        self.asset_disk_cache
            .lookup_signature(trimmed, stamp)
            .unwrap_or((SignatureStatus::Unknown, None))
    }

    /// Inspects and caches COFF machine + Load Configuration `CHPEMetadataPointer` metadata
    /// for a local executable path.
    ///
    /// Strictly bypasses UNC / `DRIVE_REMOTE` network paths and respects [`Self::circuit_breaker`].
    fn probe_pe_arch(&self, exe_path: Option<&str>) -> Option<PeImageArchInfo> {
        let trimmed = exe_path?.trim();
        if trimmed.is_empty() || self.is_network_path(trimmed) {
            return None;
        }

        let cache_key = trimmed.to_lowercase();
        if let Some(&cached) = self.pe_arch_cache.read().get(&cache_key) {
            return cached;
        }

        let target = circuit_target_key(trimmed);
        if self.circuit_breaker.check(&target).is_err() {
            return None;
        }

        let start = Instant::now();
        let parsed = inspect_pe_arch_from_path(trimmed);
        let elapsed = start.elapsed();
        if self
            .circuit_breaker
            .record_failure_or_timeout(&target, elapsed)
        {
            tracing::warn!(
                target = %target,
                path = %trimmed,
                elapsed_ms = elapsed.as_millis() as u64,
                "slow-lane PE arch probe exceeded 300ms budget; circuit breaker tripped"
            );
        } else {
            self.circuit_breaker.record_success(&target);
        }

        let mut cache = self.pe_arch_cache.write();
        if cache.len() >= MAX_PE_ARCH_CACHE_ENTRIES {
            cache.clear();
        }
        cache.insert(cache_key, parsed);
        parsed
    }

    /// Returns `true` if `path` resides on a UNC share (`\\server\share`, `\\?\UNC\...`)
    /// or a network-mapped drive (`GetDriveTypeW == DRIVE_REMOTE`).
    ///
    /// Drive-type lookups are cached per uppercase ASCII drive letter to avoid repeated
    /// Win32 calls.
    pub fn is_network_path(&self, path: &str) -> bool {
        if is_unc_path(path) {
            return true;
        }
        let Some(drive) = extract_drive_letter(path) else {
            return false;
        };

        if let Some(&cached) = self.drive_type_cache.read().get(&drive) {
            return cached == DRIVE_REMOTE;
        }

        let root_wide: [u16; 4] = [u16::from(drive), u16::from(b':'), u16::from(b'\\'), 0];
        // SAFETY: `root_wide` is a valid null-terminated UTF-16 drive root string (`X:\`).
        let drive_type = unsafe { GetDriveTypeW(root_wide.as_ptr()) };
        self.drive_type_cache.write().insert(drive, drive_type);
        drive_type == DRIVE_REMOTE
    }
}

/// Well-known Windows kernel / minimal pseudo-processes that have no on-disk `.exe` image.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum KernelProcessKind {
    SystemIdle,
    System,
    MemoryCompression,
    OtherKernel,
}

/// Classifies a Windows process as a well-known kernel/minimal pseudo-process by PID or WTS name.
pub(super) fn classify_kernel_process(
    pid: u32,
    process_name: Option<&str>,
) -> Option<KernelProcessKind> {
    if pid == 0 {
        return Some(KernelProcessKind::SystemIdle);
    }
    if pid == 4 {
        return Some(KernelProcessKind::System);
    }
    let name = process_name?.trim();
    if name.eq_ignore_ascii_case("System") {
        Some(KernelProcessKind::System)
    } else if name.eq_ignore_ascii_case("Memory Compression")
        || name.eq_ignore_ascii_case("MemCompression")
    {
        Some(KernelProcessKind::MemoryCompression)
    } else if name.eq_ignore_ascii_case("Registry")
        || name.eq_ignore_ascii_case("Secure System")
        || name.eq_ignore_ascii_case("vmmem")
    {
        Some(KernelProcessKind::OtherKernel)
    } else {
        None
    }
}

/// Returns the Windows-localized display description for a kernel pseudo-process given a Win32
/// `LANGID` (from `GetUserDefaultUILanguage`), matching Windows Task Manager conventions.
pub(super) fn localized_kernel_process_name_for_lang(
    kind: KernelProcessKind,
    lang_id: u16,
) -> Option<&'static str> {
    // Win32 primary language ID occupies the low 10 bits; sublanguage occupies bits 10..16.
    const LANG_CHINESE: u16 = 0x04;
    const SUBLANG_CHINESE_TRADITIONAL: u16 = 0x01;
    const SUBLANG_CHINESE_HONGKONG: u16 = 0x03;
    const SUBLANG_CHINESE_MACAU: u16 = 0x05;

    let primary = lang_id & 0x03FF;
    let sublang = lang_id >> 10;
    let is_chinese = primary == LANG_CHINESE;
    let is_traditional_zh = is_chinese
        && matches!(
            sublang,
            SUBLANG_CHINESE_TRADITIONAL | SUBLANG_CHINESE_HONGKONG | SUBLANG_CHINESE_MACAU
        );

    match kind {
        KernelProcessKind::SystemIdle => Some(if is_traditional_zh {
            "系統閒置處理程序"
        } else if is_chinese {
            "系统空闲进程"
        } else {
            "System Idle Process"
        }),
        KernelProcessKind::MemoryCompression => Some(if is_traditional_zh {
            "記憶體壓縮"
        } else if is_chinese {
            "内存压缩"
        } else {
            "Memory Compression"
        }),
        KernelProcessKind::System | KernelProcessKind::OtherKernel => None,
    }
}

#[inline]
fn windows_ui_lang_id() -> u16 {
    // SAFETY: `GetUserDefaultUILanguage` is a pure read-only Win32 query returning a `LANGID`.
    unsafe { GetUserDefaultUILanguage() }
}

/// Builds a synthetic [`ExeStaticAsset`] for a Windows kernel pseudo-process carrying its
/// localized display name (when applicable) and the cached Windows generic `.exe` icon.
fn kernel_process_asset(kind: KernelProcessKind) -> Arc<ExeStaticAsset> {
    let normalized_path: Arc<str> = match kind {
        KernelProcessKind::SystemIdle => Arc::from("<windows-kernel:system-idle>"),
        KernelProcessKind::MemoryCompression => Arc::from("<windows-kernel:memory-compression>"),
        KernelProcessKind::System | KernelProcessKind::OtherKernel => {
            Arc::from("<windows-fallback:generic-exe>")
        }
    };
    let file_description =
        localized_kernel_process_name_for_lang(kind, windows_ui_lang_id()).map(Arc::<str>::from);
    Arc::new(ExeStaticAsset {
        normalized_path,
        publisher: None,
        file_description,
        icon: generic_exe_icon_rgba(),
        is_network_path: false,
        signature_status: SignatureStatus::Unknown,
        signer_name: None,
    })
}

/// Builds a shared fallback [`ExeStaticAsset`] carrying the Windows generic `.exe` icon for
/// processes whose executable path cannot be queried (e.g., elevated/PPL processes when running
/// non-elevated).
fn generic_fallback_asset() -> Arc<ExeStaticAsset> {
    Arc::new(ExeStaticAsset {
        normalized_path: Arc::from("<windows-fallback:generic-exe>"),
        publisher: None,
        file_description: None,
        icon: generic_exe_icon_rgba(),
        is_network_path: false,
        signature_status: SignatureStatus::Unknown,
        signer_name: None,
    })
}

impl SlowMetadataProber for WindowsSlowProber {
    fn probe_process(&self, key: ProcessKey) -> Result<ProcessColdMeta, PalError> {
        ensure_debug_privilege_enabled();

        if key.pid == 0 {
            return Ok(ProcessColdMeta {
                key,
                exe_path: None,
                command_line: None,
                user_name: Some(Arc::from("SYSTEM")),
                arch: ProcessArch::Unknown,
                uac_virtualization: UacVirtualization::Unknown,
                efficiency_mode: false,
                is_elevated: true,
                protection: ProcessProtectionLevel::None,
                io_priority: None,
                page_priority: None,
                signature_status: SignatureStatus::Unknown,
                signer_name: None,
                app_group_id: None,
                asset: Some(kernel_process_asset(KernelProcessKind::SystemIdle)),
            });
        }

        match open_verified_process(key, PROCESS_QUERY_LIMITED_INFORMATION) {
            Ok(handle) => {
                let exe_path = query_process_image_path(handle.as_raw())
                    .or_else(|| query_process_image_path_no_handle(key.pid, &self.nt_drive_map))
                    .map(Arc::<str>::from);
                let command_line =
                    query_process_command_line(handle.as_raw()).map(Arc::<str>::from);
                let arch =
                    query_process_arch(handle.as_raw(), || self.probe_pe_arch(exe_path.as_deref()));
                let efficiency_mode = query_efficiency_mode(handle.as_raw());
                let protection = query_process_protection(handle.as_raw());
                let io_priority = query_io_priority(handle.as_raw());
                let page_priority = query_page_priority(handle.as_raw());
                let app_group_id =
                    query_process_package_family_name(handle.as_raw()).map(Arc::<str>::from);
                let (mut user_name, uac_virtualization, is_elevated) =
                    query_token_metadata(handle.as_raw(), &self.sid_cache);

                // For Protected Processes (PPL, e.g. `MsMpEng.exe`, `lsass.exe`, `services.exe`,
                // `csrss.exe`), `PROCESS_QUERY_LIMITED_INFORMATION` succeeds when elevated while
                // `OpenProcessToken(TOKEN_QUERY)` is denied. Fall back to the cached WTS owner
                // SID while `handle` is still open (guaranteeing `key.pid` has not been recycled).
                let mut wts_entry = None;
                if user_name.is_none() || exe_path.is_none() {
                    wts_entry = self.wts_user_cache.lookup_entry(
                        key,
                        &self.sid_cache,
                        &self.circuit_breaker,
                    );
                    if user_name.is_none() {
                        user_name = wts_entry.as_ref().and_then(|e| e.user_name.clone());
                    }
                }

                let (signature_status, signer_name) =
                    self.lookup_cached_signature(exe_path.as_deref());

                let asset = if exe_path.is_none() {
                    let kind = classify_kernel_process(
                        key.pid,
                        wts_entry.as_ref().and_then(|e| e.process_name.as_deref()),
                    );
                    Some(match kind {
                        Some(k) => kernel_process_asset(k),
                        None => generic_fallback_asset(),
                    })
                } else {
                    None
                };

                Ok(ProcessColdMeta {
                    key,
                    exe_path,
                    command_line,
                    user_name,
                    arch,
                    uac_virtualization,
                    efficiency_mode,
                    is_elevated,
                    protection,
                    io_priority,
                    page_priority,
                    signature_status,
                    signer_name,
                    app_group_id,
                    asset,
                })
            }
            Err(PalError::ElevationRequired) => {
                // For kernel / minimal processes (`System` PID 4, `Memory Compression`, `Registry`,
                // `Secure System`) or elevated/PPL processes when running non-elevated, consult
                // the cached WTS snapshot AND handle-free `SystemProcessIdInformation` (class 88)
                // so icons, PE version resources, and offline signatures can still be probed.
                let wts_entry =
                    self.wts_user_cache
                        .lookup_entry(key, &self.sid_cache, &self.circuit_breaker);
                let kernel_kind = classify_kernel_process(
                    key.pid,
                    wts_entry.as_ref().and_then(|e| e.process_name.as_deref()),
                );

                if let Some(kind) = kernel_kind {
                    let user_name = wts_entry
                        .and_then(|e| e.user_name)
                        .or_else(|| Some(Arc::from("SYSTEM")));
                    return Ok(ProcessColdMeta {
                        key,
                        exe_path: None,
                        command_line: None,
                        user_name,
                        arch: ProcessArch::Unknown,
                        uac_virtualization: UacVirtualization::Unknown,
                        efficiency_mode: false,
                        is_elevated: true,
                        protection: ProcessProtectionLevel::None,
                        io_priority: None,
                        page_priority: None,
                        signature_status: SignatureStatus::Unknown,
                        signer_name: None,
                        app_group_id: None,
                        asset: Some(kernel_process_asset(kind)),
                    });
                }

                let recovered_exe_path =
                    query_process_image_path_no_handle(key.pid, &self.nt_drive_map)
                        .map(Arc::<str>::from);

                if wts_entry.is_none() && recovered_exe_path.is_none() {
                    return Err(PalError::ElevationRequired);
                }

                let (signature_status, signer_name) =
                    self.lookup_cached_signature(recovered_exe_path.as_deref());
                // Leave `asset` as `None` when `recovered_exe_path` is known so the engine's
                // path-deduplicated slow lane invokes `probe_exe_asset` for real icon + signature.
                let asset = if recovered_exe_path.is_none() {
                    Some(generic_fallback_asset())
                } else {
                    None
                };

                Ok(ProcessColdMeta {
                    key,
                    exe_path: recovered_exe_path,
                    command_line: None,
                    user_name: wts_entry.and_then(|e| e.user_name),
                    arch: ProcessArch::Unknown,
                    uac_virtualization: UacVirtualization::Unknown,
                    efficiency_mode: false,
                    is_elevated: false,
                    protection: ProcessProtectionLevel::None,
                    io_priority: None,
                    page_priority: None,
                    signature_status,
                    signer_name,
                    app_group_id: None,
                    asset,
                })
            }
            Err(err) => Err(err),
        }
    }

    fn probe_exe_asset(&self, exe_path: &str) -> Result<ExeStaticAsset, PalError> {
        let trimmed = exe_path.trim();
        let normalized_path: Arc<str> = Arc::from(trimmed);
        let target = circuit_target_key(trimmed);

        self.circuit_breaker.check(&target)?;

        if self.is_network_path(trimmed) {
            ensure_com_initialized();
            let icon = extract_icon_rgba(trimmed, true);
            return Ok(ExeStaticAsset {
                normalized_path,
                publisher: None,
                file_description: None,
                icon,
                is_network_path: true,
                signature_status: SignatureStatus::Unknown,
                signer_name: None,
            });
        }

        let start = Instant::now();
        let file_stamp = file_stamp_for_path(trimmed);
        if let Some(stamp) = file_stamp
            && let Some(cached) = self.asset_disk_cache.lookup(trimmed, stamp)
        {
            self.circuit_breaker.record_success(&target);
            return Ok(cached);
        }

        ensure_com_initialized();

        let (publisher, file_description) = read_pe_version_info(trimmed);
        let (icon, lock_wait) = extract_icon_rgba_with_lock_wait(trimmed, false);
        let icon = icon.or_else(generic_exe_icon_rgba);
        let (signature_status, signer_name) = if let Some(stamp) = file_stamp
            && let Some((cached_stamp, status, signer)) = self
                .signature_cache
                .read()
                .get(&trimmed.to_ascii_lowercase())
            && *cached_stamp == stamp
        {
            (*status, signer.clone())
        } else {
            let result = verify_file_signature_offline(trimmed);
            if let Some(stamp) = file_stamp
                && result.0 != SignatureStatus::Unknown
            {
                self.insert_signature_cache(
                    trimmed.to_ascii_lowercase(),
                    stamp,
                    result.0,
                    result.1.clone(),
                );
            }
            result
        };

        let elapsed = start.elapsed().saturating_sub(lock_wait);
        if self
            .circuit_breaker
            .record_failure_or_timeout(&target, elapsed)
        {
            tracing::warn!(
                target = %target,
                path = %trimmed,
                elapsed_ms = elapsed.as_millis() as u64,
                "slow-lane exe probe exceeded 300ms budget; circuit breaker tripped"
            );
        } else {
            self.circuit_breaker.record_success(&target);
        }

        let asset = ExeStaticAsset {
            normalized_path,
            publisher,
            file_description,
            icon,
            is_network_path: false,
            signature_status,
            signer_name,
        };
        if let Some(stamp) = file_stamp {
            self.asset_disk_cache.insert(trimmed, stamp, &asset);
        }

        Ok(asset)
    }

    fn probe_hardware_static_info(&self) -> Result<HardwareStaticInfo, PalError> {
        Ok(probe_win_hardware_static_info())
    }

    fn probe_disk_performance(&self) -> Result<Vec<DiskDeviceSample>, PalError> {
        Ok(self.disk_prober.probe(&self.circuit_breaker))
    }

    fn list_listening_ports(&self) -> Result<Vec<ProcessSocketRecord>, PalError> {
        crate::ports::list_listening_ports()
    }

    fn list_network_connections(
        &self,
        pid_filter: Option<u32>,
    ) -> Result<Vec<ProcessSocketRecord>, PalError> {
        crate::ports::list_network_connections(pid_filter)
    }

    fn compute_file_sha256(&self, path: &str) -> Result<String, PalError> {
        let trimmed = path.trim();
        if trimmed.is_empty() {
            return Err(PalError::InvalidArgument(
                "file path cannot be empty".into(),
            ));
        }
        if self.is_network_path(trimmed) {
            return Err(PalError::Unsupported(
                "SHA-256 hashing is bypassed for UNC and network-drive paths",
            ));
        }
        CngSha256::hash_file(Path::new(trimmed))
    }

    fn probe_process_security(&self, key: ProcessKey) -> Result<ProcessSecurityInfo, PalError> {
        inspector::probe_process_security(self, key)
    }

    fn list_process_threads(&self, key: ProcessKey) -> Result<Vec<ProcessThreadInfo>, PalError> {
        inspector::list_process_threads(&self.thread_cpu_cache, key)
    }

    fn list_process_modules(&self, key: ProcessKey) -> Result<Vec<ProcessModuleInfo>, PalError> {
        inspector::list_process_modules(self, key)
    }

    fn list_process_open_files(&self, key: ProcessKey) -> Result<Vec<FileLockHolder>, PalError> {
        crate::filelock::list_process_open_files(key)
    }
}

/// Returns `true` if `path` uses UNC syntax (`\\server\share`, `//server/share`,
/// `\\?\UNC\server\share`, or `\\.\UNC\server\share`).
pub fn is_unc_path(path: &str) -> bool {
    let trimmed = path.trim();
    if trimmed.len() < 2 {
        return false;
    }

    if let Some(rest) = trimmed
        .strip_prefix(r"\\?\")
        .or_else(|| trimmed.strip_prefix(r"\\.\"))
    {
        return rest.len() >= 4 && rest[..4].eq_ignore_ascii_case(r"UNC\") && rest.len() > 4;
    }

    trimmed.starts_with(r"\\") || trimmed.starts_with("//")
}

/// Extracts an uppercase ASCII drive letter (`b'A'..=b'Z'`) from local or extended paths
/// (e.g., `C:\Windows\notepad.exe` or `\\?\C:\Windows\notepad.exe`).
pub(crate) fn extract_drive_letter(path: &str) -> Option<u8> {
    let trimmed = path.trim();
    let stripped = trimmed
        .strip_prefix(r"\\?\")
        .or_else(|| trimmed.strip_prefix(r"\\.\"))
        .unwrap_or(trimmed);

    let bytes = stripped.as_bytes();
    if bytes.len() >= 2 && bytes[0].is_ascii_alphabetic() && bytes[1] == b':' {
        Some(bytes[0].to_ascii_uppercase())
    } else {
        None
    }
}

/// Derives a device/share-scoped circuit breaker target identifier for `path`.
pub(super) fn circuit_target_key(path: &str) -> String {
    if is_unc_path(path) {
        let stripped = path
            .trim()
            .strip_prefix(r"\\?\UNC\")
            .or_else(|| path.trim().strip_prefix(r"\\?\unc\"))
            .or_else(|| path.trim().strip_prefix(r"\\.\UNC\"))
            .or_else(|| path.trim().strip_prefix(r"\\"))
            .or_else(|| path.trim().strip_prefix("//"))
            .unwrap_or(path);
        let mut parts = stripped.split(['\\', '/']).filter(|p| !p.is_empty());
        match (parts.next(), parts.next()) {
            (Some(server), Some(share)) => format!(r"\\{server}\{share}"),
            (Some(server), None) => format!(r"\\{server}"),
            _ => "unc".to_owned(),
        }
    } else if let Some(drive) = extract_drive_letter(path) {
        format!("{}:", drive as char)
    } else {
        "local".to_owned()
    }
}
