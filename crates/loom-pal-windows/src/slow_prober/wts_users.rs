//! Short-TTL cached `WTSEnumerateProcessesW` process-owner SID fallback for [`super::WindowsSlowProber`].
//!
//! When `OpenProcessToken(TOKEN_QUERY)` (or `OpenProcess`) is denied on Protected Processes
//! (PPL, e.g. `MsMpEng.exe`, `lsass.exe`, `services.exe`, `csrss.exe`) or kernel processes
//! (`System` PID 4, `Registry`, `MemCompression`), Windows Terminal Services still exposes the
//! owning user SID (`WTS_PROCESS_INFOW::pUserSid`) to elevated callers without opening the target
//! process token.
//!
//! Snapshots are cached for a short TTL (`2 s`), serialized across slow-lane worker threads,
//! guarded by the slow-lane [`CircuitBreaker`], and checked against [`ProcessKey::create_time_100ns`]
//! so a recycled PID can never inherit an older snapshot's user name.

use std::collections::HashMap;
use std::ffi::c_void;
use std::ptr;
use std::sync::Arc;
use std::time::{Duration, Instant};

use loom_types::ProcessKey;
use parking_lot::{Mutex, RwLock};
use windows_sys::Win32::System::RemoteDesktop::{
    WTS_CURRENT_SERVER_HANDLE, WTS_PROCESS_INFOW, WTSEnumerateProcessesW, WTSFreeMemory,
};

use super::process_meta::resolve_sid;
use crate::circuit_breaker::CircuitBreaker;
use crate::handle::current_system_time_100ns;

/// Maximum age of a cached `WTSEnumerateProcessesW` snapshot before refreshing.
const WTS_CACHE_TTL: Duration = Duration::from_secs(2);

/// Minimum spacing between forced refreshes triggered by newly-spawned processes.
const WTS_MIN_REFRESH_INTERVAL: Duration = Duration::from_millis(250);

/// Dedicated circuit-breaker target key for WTS process enumeration calls.
const WTS_CIRCUIT_TARGET: &str = "wts:processes";

/// RAII guard for heap buffers allocated by `WTSEnumerateProcessesW` (`WTSFreeMemory` on drop).
struct WtsMemGuard(*mut c_void);

impl Drop for WtsMemGuard {
    fn drop(&mut self) {
        if !self.0.is_null() {
            // SAFETY: `self.0` was allocated by `WTSEnumerateProcessesW` and is freed once.
            unsafe {
                WTSFreeMemory(self.0);
            }
        }
    }
}

/// Cached per-PID metadata harvested from `WTSEnumerateProcessesW`.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub(super) struct WtsProcessEntry {
    /// Resolved owning account name (`DOMAIN\User` or `User`), when visible to the caller.
    pub(super) user_name: Option<Arc<str>>,
    /// Process image name reported by `WTS_PROCESS_INFOW::pProcessName` (e.g. `Memory Compression`).
    pub(super) process_name: Option<Arc<str>>,
}

/// Result of consulting [`WtsCacheState`] before issuing a Win32 WTS enumeration call.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(super) enum CacheLookup {
    /// Answer is conclusive without refreshing WTS.
    Resolved(Option<WtsProcessEntry>),
    /// Cache is empty, expired, or predates the target process and may be refreshed.
    NeedsRefresh,
}

/// Pure in-memory snapshot state of PID -> WTS metadata from `WTSEnumerateProcessesW`.
#[derive(Debug, Default)]
pub(super) struct WtsCacheState {
    refreshed_at: Option<Instant>,
    snapshot_start_100ns: u64,
    pid_to_entry: HashMap<u32, WtsProcessEntry>,
}

impl WtsCacheState {
    /// Evaluates whether `key` can be answered from the cached snapshot at monotonic time `now`.
    pub(super) fn lookup_cached(&self, key: ProcessKey, now: Instant) -> CacheLookup {
        let Some(refreshed_at) = self.refreshed_at else {
            return CacheLookup::NeedsRefresh;
        };
        let age = now.saturating_duration_since(refreshed_at);
        if age >= WTS_CACHE_TTL {
            return CacheLookup::NeedsRefresh;
        }
        if key.create_time_100ns > self.snapshot_start_100ns {
            // The process was created after our last WTS snapshot: never return a potentially
            // recycled PID's metadata from the older snapshot.
            if age >= WTS_MIN_REFRESH_INTERVAL {
                return CacheLookup::NeedsRefresh;
            }
            return CacheLookup::Resolved(None);
        }
        CacheLookup::Resolved(self.pid_to_entry.get(&key.pid).cloned())
    }

    /// Replaces the cached snapshot with a newly enumerated PID -> WTS metadata map.
    pub(super) fn update(
        &mut self,
        refreshed_at: Instant,
        snapshot_start_100ns: u64,
        pid_to_entry: HashMap<u32, WtsProcessEntry>,
    ) {
        self.refreshed_at = Some(refreshed_at);
        self.snapshot_start_100ns = snapshot_start_100ns;
        self.pid_to_entry = pid_to_entry;
    }
}

/// Thread-safe, circuit-broken cache of `WTSEnumerateProcessesW` process owner names and image names.
#[derive(Debug, Default)]
pub(super) struct WtsProcessUserCache {
    state: RwLock<WtsCacheState>,
    refresh_gate: Mutex<()>,
}

impl WtsProcessUserCache {
    /// Resolves the owning account name for `key` from WTS, refreshing the cached snapshot at most
    /// once per TTL / min-refresh interval and respecting `circuit_breaker`.
    #[cfg(test)]
    pub(super) fn lookup(
        &self,
        key: ProcessKey,
        sid_cache: &RwLock<HashMap<Vec<u8>, Arc<str>>>,
        circuit_breaker: &CircuitBreaker,
    ) -> Option<Arc<str>> {
        self.lookup_entry(key, sid_cache, circuit_breaker)
            .and_then(|entry| entry.user_name)
    }

    /// Resolves the full [`WtsProcessEntry`] (owner account + image name) for `key` from WTS.
    pub(super) fn lookup_entry(
        &self,
        key: ProcessKey,
        sid_cache: &RwLock<HashMap<Vec<u8>, Arc<str>>>,
        circuit_breaker: &CircuitBreaker,
    ) -> Option<WtsProcessEntry> {
        if key.pid == 0 {
            return None;
        }

        let now = Instant::now();
        if let CacheLookup::Resolved(entry) = self.state.read().lookup_cached(key, now) {
            return entry;
        }

        // Serialize refreshes across slow-lane workers so startup bursts only enumerate WTS once.
        let _gate = self.refresh_gate.lock();
        let now = Instant::now();
        if let CacheLookup::Resolved(entry) = self.state.read().lookup_cached(key, now) {
            return entry;
        }

        if circuit_breaker.check(WTS_CIRCUIT_TARGET).is_err() {
            return None;
        }

        // Capture wall-clock FILETIME *before* WTS enumeration so any process with
        // `create_time_100ns <= snapshot_start_100ns` that is still alive was guaranteed to own
        // `key.pid` throughout the entire WTS snapshot.
        let snapshot_start_100ns = current_system_time_100ns();
        let start = Instant::now();
        let pid_to_entry = enumerate_wts_processes(sid_cache).unwrap_or_default();
        let elapsed = start.elapsed();

        if circuit_breaker.record_failure_or_timeout(WTS_CIRCUIT_TARGET, elapsed) {
            tracing::warn!(
                target = WTS_CIRCUIT_TARGET,
                elapsed_ms = elapsed.as_millis() as u64,
                "slow-lane WTSEnumerateProcessesW exceeded 300ms budget; circuit breaker tripped"
            );
        } else {
            circuit_breaker.record_success(WTS_CIRCUIT_TARGET);
        }

        let resolved = pid_to_entry.get(&key.pid).cloned();
        self.state
            .write()
            .update(Instant::now(), snapshot_start_100ns, pid_to_entry);
        resolved
    }
}

/// Decodes a NUL-terminated UTF-16 `PWSTR` pointer from `WTS_PROCESS_INFOW::pProcessName`.
unsafe fn decode_wts_wide_name(ptr: *const u16) -> Option<Arc<str>> {
    if ptr.is_null() {
        return None;
    }
    let mut len = 0usize;
    // Bounded scan to guard against malformed pointers; Windows image names are <= 260 UTF-16 units.
    while len < 512 {
        // SAFETY: `ptr` is a valid NUL-terminated UTF-16 string allocated by `WTSEnumerateProcessesW`.
        if unsafe { *ptr.add(len) } == 0 {
            break;
        }
        len += 1;
    }
    if len == 0 {
        return None;
    }
    // SAFETY: `ptr` is readable for `len` UTF-16 code units.
    let slice = unsafe { std::slice::from_raw_parts(ptr, len) };
    let decoded = String::from_utf16_lossy(slice);
    let trimmed = decoded.trim();
    (!trimmed.is_empty()).then(|| Arc::from(trimmed))
}

/// Enumerates visible process owner SIDs and image names via `WTSEnumerateProcessesW`.
fn enumerate_wts_processes(
    sid_cache: &RwLock<HashMap<Vec<u8>, Arc<str>>>,
) -> Option<HashMap<u32, WtsProcessEntry>> {
    let mut raw_procs: *mut WTS_PROCESS_INFOW = ptr::null_mut();
    let mut count: u32 = 0;

    // SAFETY: Enumerates processes on the local host; allocated buffer is freed by `WtsMemGuard`.
    let ok = unsafe {
        WTSEnumerateProcessesW(WTS_CURRENT_SERVER_HANDLE, 0, 1, &mut raw_procs, &mut count)
    };
    if ok == 0 {
        return None;
    }

    let _guard = WtsMemGuard(raw_procs.cast::<c_void>());
    if raw_procs.is_null() || count == 0 {
        return Some(HashMap::new());
    }

    // SAFETY: `WTSEnumerateProcessesW` returned `count` initialized `WTS_PROCESS_INFOW` entries.
    let entries = unsafe { std::slice::from_raw_parts(raw_procs, count as usize) };
    let mut map = HashMap::with_capacity(entries.len());
    for entry in entries {
        if entry.ProcessId == 0 {
            continue;
        }
        let user_name = if entry.pUserSid.is_null() {
            None
        } else {
            resolve_sid(entry.pUserSid, sid_cache)
        };
        // SAFETY: `pProcessName` is either null or a valid NUL-terminated UTF-16 string.
        let process_name = unsafe { decode_wts_wide_name(entry.pProcessName) };
        if user_name.is_some() || process_name.is_some() {
            map.insert(
                entry.ProcessId,
                WtsProcessEntry {
                    user_name,
                    process_name,
                },
            );
        }
    }
    Some(map)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn cache_state_handles_ttl_negative_hits_and_pid_reuse_guard() {
        let mut state = WtsCacheState::default();
        let t0 = Instant::now();
        let existing = ProcessKey::new(4242, 1_000);
        let absent = ProcessKey::new(9999, 1_000);
        let recycled_same_pid = ProcessKey::new(4242, 2_000);

        // Uninitialized cache always requires a refresh.
        assert_eq!(state.lookup_cached(existing, t0), CacheLookup::NeedsRefresh);

        let mut map = HashMap::new();
        map.insert(
            4242,
            WtsProcessEntry {
                user_name: Some(Arc::<str>::from(r"NT AUTHORITY\LOCAL SERVICE")),
                process_name: Some(Arc::<str>::from("svchost.exe")),
            },
        );
        state.update(t0, 1_500, map);

        // Existing process created before snapshot hits cache without refresh.
        assert_eq!(
            state.lookup_cached(existing, t0 + Duration::from_millis(100)),
            CacheLookup::Resolved(Some(WtsProcessEntry {
                user_name: Some(Arc::from(r"NT AUTHORITY\LOCAL SERVICE")),
                process_name: Some(Arc::from("svchost.exe")),
            }))
        );

        // Negative hit (PID absent / null SID) resolves to None without thrashing refreshes.
        assert_eq!(
            state.lookup_cached(absent, t0 + Duration::from_millis(100)),
            CacheLookup::Resolved(None)
        );

        // Newer process reusing PID 4242 MUST NEVER inherit the older snapshot's user name.
        assert_eq!(
            state.lookup_cached(recycled_same_pid, t0 + Duration::from_millis(50)),
            CacheLookup::Resolved(None)
        );
        // Once min-refresh interval passes, a newer process triggers a refresh.
        assert_eq!(
            state.lookup_cached(recycled_same_pid, t0 + WTS_MIN_REFRESH_INTERVAL),
            CacheLookup::NeedsRefresh
        );

        // After TTL expires, even previously cached entries trigger a refresh.
        assert_eq!(
            state.lookup_cached(existing, t0 + WTS_CACHE_TTL),
            CacheLookup::NeedsRefresh
        );
    }

    #[test]
    fn live_wts_lookup_resolves_current_process_and_ignores_pid_zero() {
        let cache = WtsProcessUserCache::default();
        let sid_cache = RwLock::new(HashMap::new());
        let breaker = CircuitBreaker::new();

        assert_eq!(
            cache.lookup(ProcessKey::new(0, 0), &sid_cache, &breaker),
            None
        );

        let my_pid = std::process::id();
        // Use create_time_100ns = 1 so it is guaranteed <= snapshot_start_100ns.
        let user = cache.lookup(ProcessKey::new(my_pid, 1), &sid_cache, &breaker);
        assert!(
            user.as_deref().is_some_and(|u| !u.is_empty()),
            "WTSEnumerateProcessesW should resolve the current process owner account"
        );
        // Second call hits the in-memory cache and returns the exact same account string.
        let cached = cache.lookup(ProcessKey::new(my_pid, 1), &sid_cache, &breaker);
        assert_eq!(cached, user);
    }
}
