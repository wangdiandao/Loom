//! Crash-safe bounded disk LRU cache for Windows executable static assets
//! (icons, publisher, and file description).
//!
//! Persists up to [`MAX_DISK_CACHE_ENTRIES`] local executable assets under
//! `%LOCALAPPDATA%\Loom\cache\exe_assets_v1.bin` using zlib compression and
//! atomic temp-file write -> `sync_all` -> rename. Entries are keyed by
//! normalized lowercase local path, bound to the current display's
//! [`target_icon_dim()`], and validated against `(file_size, mtime)` on every
//! lookup so updated executables or DPI changes never serve stale icons.

use std::collections::HashMap;
use std::fs::{self, File};
use std::io::{Cursor, Read, Write};
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::{Duration, Instant, UNIX_EPOCH};

use flate2::Compression;
use flate2::read::ZlibDecoder;
use flate2::write::ZlibEncoder;
use loom_types::{ExeIconRgba, ExeStaticAsset, SignatureStatus};
use parking_lot::{Mutex, RwLock};

/// Binary format header magic (`LOOMICN1`).
const CACHE_MAGIC: [u8; 8] = *b"LOOMICN1";

/// Binary format schema version (v2 adds offline Authenticode signature status + signer CN).
const CACHE_VERSION: u16 = 2;

/// Maximum number of local executable asset entries retained on disk and in memory.
pub(super) const MAX_DISK_CACHE_ENTRIES: usize = 512;

/// Upper bound on any single UTF-8 string field decoded from disk.
const MAX_STRING_BYTES: usize = 4_096;

/// Upper bound on icon pixel width/height decoded from disk.
const MAX_CACHED_ICON_DIM: u16 = 64;

/// Maximum uncompressed payload bytes accepted when reading a cache file (zip-bomb guard).
const MAX_DECODED_PAYLOAD_BYTES: u64 = 16 * 1024 * 1024;

/// Minimum new/updated entries before a periodic background flush triggers during runtime.
const FLUSH_DIRTY_THRESHOLD: usize = 24;

/// Minimum interval between periodic runtime flushes.
const FLUSH_MIN_INTERVAL: Duration = Duration::from_secs(5);

static TEMP_FILE_SEQ: AtomicU64 = AtomicU64::new(0);

/// Lightweight filesystem stamp used to validate cached executable assets without reading PE bytes.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) struct FileStamp {
    pub(super) file_size: u64,
    pub(super) mtime_secs: u64,
    pub(super) mtime_nanos: u32,
}

/// Reads `(file_size, mtime)` for a local executable path via a single `metadata` call.
pub(super) fn file_stamp_for_path(path: &str) -> Option<FileStamp> {
    let meta = fs::metadata(path).ok()?;
    let modified = meta.modified().ok()?;
    let dur = modified.duration_since(UNIX_EPOCH).unwrap_or_default();
    Some(FileStamp {
        file_size: meta.len(),
        mtime_secs: dur.as_secs(),
        mtime_nanos: dur.subsec_nanos(),
    })
}

/// Normalizes a local executable path into a case-folded cache key.
#[inline]
fn normalize_cache_key(path: &str) -> String {
    let trimmed = path.trim();
    let stripped = trimmed.strip_prefix(r"\\?\").unwrap_or(trimmed);
    let mut out = String::with_capacity(stripped.len());
    for ch in stripped.chars() {
        if ch == '/' {
            out.push('\\');
        } else {
            out.push(ch.to_ascii_lowercase());
        }
    }
    out
}

#[derive(Debug)]
struct CachedEntry {
    stamp: FileStamp,
    publisher: Option<Arc<str>>,
    file_description: Option<Arc<str>>,
    icon: Option<ExeIconRgba>,
    signature_status: SignatureStatus,
    signer_name: Option<Arc<str>>,
    last_used: AtomicU64,
}

#[derive(Debug, Default)]
struct AssetCacheState {
    entries: HashMap<String, CachedEntry>,
    dirty: bool,
    dirty_writes: usize,
    last_flush: Option<Instant>,
}

/// Snapshot row serialized to disk outside the `RwLock`.
struct DiskSnapshotRow {
    path_key: String,
    stamp: FileStamp,
    publisher: Option<Arc<str>>,
    file_description: Option<Arc<str>>,
    icon: Option<ExeIconRgba>,
    signature_status: SignatureStatus,
    signer_name: Option<Arc<str>>,
    last_used: u64,
}

#[inline]
const fn encode_signature_status(status: SignatureStatus) -> u8 {
    match status {
        SignatureStatus::Unknown => 0,
        SignatureStatus::Verified => 1,
        SignatureStatus::Unsigned => 2,
        SignatureStatus::Invalid => 3,
        SignatureStatus::Distrusted => 4,
    }
}

#[inline]
const fn decode_signature_status(raw: u8) -> Option<SignatureStatus> {
    match raw {
        0 => Some(SignatureStatus::Unknown),
        1 => Some(SignatureStatus::Verified),
        2 => Some(SignatureStatus::Unsigned),
        3 => Some(SignatureStatus::Invalid),
        4 => Some(SignatureStatus::Distrusted),
        _ => None,
    }
}

/// Bounded persistent disk cache of local executable static assets.
#[derive(Debug)]
pub(super) struct AssetDiskCache {
    store_path: Option<PathBuf>,
    icon_dim: u16,
    access_clock: AtomicU64,
    state: RwLock<AssetCacheState>,
    io_lock: Mutex<()>,
}

impl AssetDiskCache {
    /// Opens the default cache at `%LOCALAPPDATA%\Loom\cache\exe_assets_v1.bin`
    /// (falling back to `%TEMP%\Loom\cache\exe_assets_v1.bin` when `LOCALAPPDATA` is unset).
    pub(super) fn open_default(icon_dim: u16) -> Self {
        let base = std::env::var_os("LOCALAPPDATA")
            .map(PathBuf::from)
            .unwrap_or_else(std::env::temp_dir);
        let path = base.join("Loom").join("cache").join("exe_assets_v1.bin");
        Self::open_at(Some(path), icon_dim)
    }

    /// Opens a cache backed by an explicit file path, or an in-memory-only cache when `None`.
    pub(super) fn open_at(store_path: Option<PathBuf>, icon_dim: u16) -> Self {
        let mut initial_entries = HashMap::new();
        let mut max_seq = 0u64;

        if let Some(ref path) = store_path
            && let Some(rows) = load_cache_file(path, icon_dim)
        {
            for (idx, row) in rows.into_iter().enumerate() {
                let seq = (idx as u64).saturating_add(1);
                max_seq = seq;
                initial_entries.insert(
                    row.path_key,
                    CachedEntry {
                        stamp: row.stamp,
                        publisher: row.publisher,
                        file_description: row.file_description,
                        icon: row.icon,
                        signature_status: row.signature_status,
                        signer_name: row.signer_name,
                        last_used: AtomicU64::new(seq),
                    },
                );
            }
        }

        Self {
            store_path,
            icon_dim,
            access_clock: AtomicU64::new(max_seq),
            state: RwLock::new(AssetCacheState {
                entries: initial_entries,
                dirty: false,
                dirty_writes: 0,
                last_flush: None,
            }),
            io_lock: Mutex::new(()),
        }
    }

    /// Looks up a cached local executable asset matching `stamp`.
    ///
    /// Uses a shared read lock and lock-free LRU timestamp update so concurrent slow-lane
    /// workers never contend on cache hits.
    pub(super) fn lookup(&self, exe_path: &str, stamp: FileStamp) -> Option<ExeStaticAsset> {
        let key = normalize_cache_key(exe_path);
        let state = self.state.read();
        let entry = state.entries.get(&key)?;
        if entry.stamp != stamp {
            return None;
        }
        let seq = self.access_clock.fetch_add(1, Ordering::Relaxed) + 1;
        entry.last_used.store(seq, Ordering::Relaxed);
        Some(ExeStaticAsset {
            normalized_path: Arc::from(exe_path.trim()),
            publisher: entry.publisher.clone(),
            file_description: entry.file_description.clone(),
            icon: entry.icon.clone(),
            is_network_path: false,
            signature_status: entry.signature_status,
            signer_name: entry.signer_name.clone(),
        })
    }

    /// Lightweight read-only lookup of cached `(signature_status, signer_name)` matching `stamp`.
    pub(super) fn lookup_signature(
        &self,
        exe_path: &str,
        stamp: FileStamp,
    ) -> Option<(SignatureStatus, Option<Arc<str>>)> {
        let key = normalize_cache_key(exe_path);
        let state = self.state.read();
        let entry = state.entries.get(&key)?;
        if entry.stamp != stamp {
            return None;
        }
        Some((entry.signature_status, entry.signer_name.clone()))
    }

    /// Inserts or refreshes a local executable asset and triggers a debounced background flush
    /// when enough new entries have accumulated.
    pub(super) fn insert(&self, exe_path: &str, stamp: FileStamp, asset: &ExeStaticAsset) {
        if asset.is_network_path {
            return;
        }
        if asset.icon.is_none()
            && asset.file_description.is_none()
            && asset.publisher.is_none()
            && asset.signature_status == SignatureStatus::Unknown
        {
            return;
        }
        if let Some(ref icon) = asset.icon
            && (icon.width != self.icon_dim || icon.height != self.icon_dim)
        {
            return;
        }

        let key = normalize_cache_key(exe_path);
        let seq = self.access_clock.fetch_add(1, Ordering::Relaxed) + 1;

        let should_flush = {
            let mut state = self.state.write();
            if state.entries.len() >= MAX_DISK_CACHE_ENTRIES && !state.entries.contains_key(&key) {
                evict_lru_entries(&mut state.entries, MAX_DISK_CACHE_ENTRIES - 1);
            }
            state.entries.insert(
                key,
                CachedEntry {
                    stamp,
                    publisher: asset.publisher.clone(),
                    file_description: asset.file_description.clone(),
                    icon: asset.icon.clone(),
                    signature_status: asset.signature_status,
                    signer_name: asset.signer_name.clone(),
                    last_used: AtomicU64::new(seq),
                },
            );
            state.dirty = true;
            state.dirty_writes = state.dirty_writes.saturating_add(1);

            self.store_path.is_some()
                && state.dirty_writes >= FLUSH_DIRTY_THRESHOLD
                && state
                    .last_flush
                    .is_none_or(|last| last.elapsed() >= FLUSH_MIN_INTERVAL)
        };

        if should_flush {
            self.flush_if_dirty();
        }
    }

    /// Atomically persists the in-memory cache to disk if any entries were added or updated.
    pub(super) fn flush_if_dirty(&self) {
        let Some(ref store_path) = self.store_path else {
            return;
        };

        let _io_guard = self.io_lock.lock();
        let rows = {
            let mut state = self.state.write();
            if !state.dirty {
                return;
            }
            let mut snapshot: Vec<DiskSnapshotRow> = state
                .entries
                .iter()
                .map(|(k, v)| DiskSnapshotRow {
                    path_key: k.clone(),
                    stamp: v.stamp,
                    publisher: v.publisher.clone(),
                    file_description: v.file_description.clone(),
                    icon: v.icon.clone(),
                    signature_status: v.signature_status,
                    signer_name: v.signer_name.clone(),
                    last_used: v.last_used.load(Ordering::Relaxed),
                })
                .collect();
            snapshot.sort_by_key(|row| row.last_used);
            if snapshot.len() > MAX_DISK_CACHE_ENTRIES {
                let drop_count = snapshot.len() - MAX_DISK_CACHE_ENTRIES;
                snapshot.drain(..drop_count);
            }
            state.dirty = false;
            state.dirty_writes = 0;
            state.last_flush = Some(Instant::now());
            snapshot
        };

        if let Err(err) = write_cache_file_atomic(store_path, self.icon_dim, &rows) {
            tracing::debug!(%err, path = %store_path.display(), "failed to persist executable icon cache");
        }
    }

    #[cfg(test)]
    pub(super) fn len(&self) -> usize {
        self.state.read().entries.len()
    }
}

impl Drop for AssetDiskCache {
    fn drop(&mut self) {
        self.flush_if_dirty();
    }
}

fn evict_lru_entries(entries: &mut HashMap<String, CachedEntry>, target_len: usize) {
    if entries.len() <= target_len {
        return;
    }
    let to_remove = entries.len() - target_len;
    let mut ages: Vec<(u64, String)> = entries
        .iter()
        .map(|(k, v)| (v.last_used.load(Ordering::Relaxed), k.clone()))
        .collect();
    ages.sort_unstable_by_key(|(seq, _)| *seq);
    for (_, key) in ages.into_iter().take(to_remove) {
        entries.remove(&key);
    }
}

fn write_u16(buf: &mut Vec<u8>, v: u16) {
    buf.extend_from_slice(&v.to_le_bytes());
}

fn write_u32(buf: &mut Vec<u8>, v: u32) {
    buf.extend_from_slice(&v.to_le_bytes());
}

fn write_u64(buf: &mut Vec<u8>, v: u64) {
    buf.extend_from_slice(&v.to_le_bytes());
}

fn write_str(buf: &mut Vec<u8>, s: &str) {
    let bytes = s.as_bytes();
    let clamped = &bytes[..bytes.len().min(MAX_STRING_BYTES)];
    write_u32(buf, clamped.len() as u32);
    buf.extend_from_slice(clamped);
}

fn write_opt_str(buf: &mut Vec<u8>, opt: Option<&str>) {
    match opt {
        Some(s) => {
            buf.push(1);
            write_str(buf, s);
        }
        None => buf.push(0),
    }
}

fn serialize_rows(icon_dim: u16, rows: &[DiskSnapshotRow]) -> std::io::Result<Vec<u8>> {
    let mut raw = Vec::with_capacity(rows.len() * 1_800 + 16);
    raw.extend_from_slice(&CACHE_MAGIC);
    write_u16(&mut raw, CACHE_VERSION);
    write_u16(&mut raw, icon_dim);
    write_u32(&mut raw, rows.len() as u32);

    for row in rows {
        write_str(&mut raw, &row.path_key);
        write_u64(&mut raw, row.stamp.file_size);
        write_u64(&mut raw, row.stamp.mtime_secs);
        write_u32(&mut raw, row.stamp.mtime_nanos);
        write_opt_str(&mut raw, row.publisher.as_deref());
        write_opt_str(&mut raw, row.file_description.as_deref());
        match row.icon {
            Some(ref icon) => {
                raw.push(1);
                write_u16(&mut raw, icon.width);
                write_u16(&mut raw, icon.height);
                write_u32(&mut raw, icon.rgba.len() as u32);
                raw.extend_from_slice(&icon.rgba);
            }
            None => raw.push(0),
        }
        raw.push(encode_signature_status(row.signature_status));
        write_opt_str(&mut raw, row.signer_name.as_deref());
    }

    let mut encoder = ZlibEncoder::new(Vec::with_capacity(raw.len() / 2), Compression::fast());
    encoder.write_all(&raw)?;
    encoder.finish()
}

fn read_u8(cur: &mut Cursor<&[u8]>) -> Option<u8> {
    let mut b = [0u8; 1];
    cur.read_exact(&mut b).ok()?;
    Some(b[0])
}

fn read_u16(cur: &mut Cursor<&[u8]>) -> Option<u16> {
    let mut b = [0u8; 2];
    cur.read_exact(&mut b).ok()?;
    Some(u16::from_le_bytes(b))
}

fn read_u32(cur: &mut Cursor<&[u8]>) -> Option<u32> {
    let mut b = [0u8; 4];
    cur.read_exact(&mut b).ok()?;
    Some(u32::from_le_bytes(b))
}

fn read_u64(cur: &mut Cursor<&[u8]>) -> Option<u64> {
    let mut b = [0u8; 8];
    cur.read_exact(&mut b).ok()?;
    Some(u64::from_le_bytes(b))
}

fn read_str(cur: &mut Cursor<&[u8]>) -> Option<String> {
    let len = read_u32(cur)? as usize;
    if len > MAX_STRING_BYTES {
        return None;
    }
    let mut buf = vec![0u8; len];
    cur.read_exact(&mut buf).ok()?;
    String::from_utf8(buf).ok()
}

fn read_opt_str(cur: &mut Cursor<&[u8]>) -> Option<Option<Arc<str>>> {
    match read_u8(cur)? {
        0 => Some(None),
        1 => Some(Some(Arc::from(read_str(cur)?))),
        _ => None,
    }
}

fn load_cache_file(path: &Path, expected_icon_dim: u16) -> Option<Vec<DiskSnapshotRow>> {
    let compressed = fs::read(path).ok()?;
    let decoder = ZlibDecoder::new(Cursor::new(compressed.as_slice()));
    let mut raw = Vec::new();
    decoder
        .take(MAX_DECODED_PAYLOAD_BYTES + 1)
        .read_to_end(&mut raw)
        .ok()?;
    if raw.len() as u64 > MAX_DECODED_PAYLOAD_BYTES {
        return None;
    }

    let mut cur = Cursor::new(raw.as_slice());
    let mut magic = [0u8; 8];
    cur.read_exact(&mut magic).ok()?;
    if magic != CACHE_MAGIC {
        return None;
    }
    let version = read_u16(&mut cur)?;
    let icon_dim = read_u16(&mut cur)?;
    if version != CACHE_VERSION || icon_dim != expected_icon_dim {
        return None;
    }

    let count = read_u32(&mut cur)? as usize;
    if count > MAX_DISK_CACHE_ENTRIES {
        return None;
    }

    let mut rows = Vec::with_capacity(count);
    for idx in 0..count {
        let path_key = read_str(&mut cur)?;
        let file_size = read_u64(&mut cur)?;
        let mtime_secs = read_u64(&mut cur)?;
        let mtime_nanos = read_u32(&mut cur)?;
        let publisher = read_opt_str(&mut cur)?;
        let file_description = read_opt_str(&mut cur)?;
        let icon = match read_u8(&mut cur)? {
            0 => None,
            1 => {
                let width = read_u16(&mut cur)?;
                let height = read_u16(&mut cur)?;
                if width == 0
                    || height == 0
                    || width > MAX_CACHED_ICON_DIM
                    || height > MAX_CACHED_ICON_DIM
                    || width != expected_icon_dim
                    || height != expected_icon_dim
                {
                    return None;
                }
                let expected_len = usize::from(width) * usize::from(height) * 4;
                let len = read_u32(&mut cur)? as usize;
                if len != expected_len {
                    return None;
                }
                let mut rgba = vec![0u8; len];
                cur.read_exact(&mut rgba).ok()?;
                Some(ExeIconRgba {
                    width,
                    height,
                    rgba: Arc::from(rgba),
                })
            }
            _ => return None,
        };
        let signature_status = decode_signature_status(read_u8(&mut cur)?)?;
        let signer_name = read_opt_str(&mut cur)?;
        rows.push(DiskSnapshotRow {
            path_key,
            stamp: FileStamp {
                file_size,
                mtime_secs,
                mtime_nanos,
            },
            publisher,
            file_description,
            icon,
            signature_status,
            signer_name,
            last_used: idx as u64 + 1,
        });
    }

    Some(rows)
}

fn write_cache_file_atomic(
    path: &Path,
    icon_dim: u16,
    rows: &[DiskSnapshotRow],
) -> std::io::Result<()> {
    if let Some(parent) = path.parent() {
        fs::create_dir_all(parent)?;
    }

    let compressed = serialize_rows(icon_dim, rows)?;
    let seq = TEMP_FILE_SEQ.fetch_add(1, Ordering::Relaxed);
    let tmp_name = format!(
        ".{}.tmp.{}.{seq}",
        path.file_name()
            .and_then(|n| n.to_str())
            .unwrap_or("exe_assets_v1.bin"),
        std::process::id(),
    );
    let tmp_path = path.with_file_name(tmp_name);

    let write_res = (|| -> std::io::Result<()> {
        let mut file = File::create(&tmp_path)?;
        file.write_all(&compressed)?;
        file.sync_all()?;
        drop(file);
        fs::rename(&tmp_path, path)?;
        Ok(())
    })();

    if let Err(err) = write_res {
        let _ = fs::remove_file(&tmp_path);
        return Err(err);
    }

    Ok(())
}
