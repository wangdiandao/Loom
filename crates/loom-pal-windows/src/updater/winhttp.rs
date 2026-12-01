//! Windows native WinHTTP client for update manifest fetches and streaming verified downloads.
//!
//! Enforces strict HTTPS + GitHub release-host allowlist validation (re-checked across every
//! manual redirect hop), caps manifest downloads at 512 KiB, verifies target directories
//! against NTFS reparse points, and streams downloads directly through Windows CNG SHA-256.

use std::ffi::c_void;
use std::fs::{self, OpenOptions};
use std::io::Write;
use std::mem::size_of;
use std::os::windows::fs::OpenOptionsExt;
use std::path::{Component, Path, PathBuf};
use std::ptr;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::{Duration, Instant};

use loom_pal_api::PalError;
use loom_types::{UpdateArtifact, UpdateDownloadProgress};
use windows_sys::Win32::Foundation::{ERROR_INSUFFICIENT_BUFFER, GetLastError};
use windows_sys::Win32::Networking::WinHttp::{
    WINHTTP_ACCESS_TYPE_AUTOMATIC_PROXY, WINHTTP_ACCESS_TYPE_DEFAULT_PROXY,
    WINHTTP_ACCESS_TYPE_NO_PROXY, WINHTTP_FLAG_SECURE, WINHTTP_OPTION_REDIRECT_POLICY,
    WINHTTP_OPTION_REDIRECT_POLICY_NEVER, WINHTTP_QUERY_CONTENT_LENGTH, WINHTTP_QUERY_FLAG_NUMBER,
    WINHTTP_QUERY_LOCATION, WINHTTP_QUERY_STATUS_CODE, WinHttpCloseHandle, WinHttpConnect,
    WinHttpOpen, WinHttpOpenRequest, WinHttpQueryDataAvailable, WinHttpQueryHeaders,
    WinHttpReadData, WinHttpReceiveResponse, WinHttpSendRequest, WinHttpSetOption,
    WinHttpSetTimeouts,
};
use windows_sys::Win32::Storage::FileSystem::{
    FILE_ATTRIBUTE_DIRECTORY, FILE_ATTRIBUTE_REPARSE_POINT, FILE_FLAG_OPEN_REPARSE_POINT,
    GetFileAttributesW, INVALID_FILE_ATTRIBUTES, MOVEFILE_REPLACE_EXISTING, MoveFileExW,
};

use crate::handle::{decode_wide_nul, map_win32_error, os_str_to_wide_null, to_wide_null};

use super::sha256::{CngSha256, is_valid_sha256_hex};

/// Maximum permitted manifest response size (`512 KiB`).
const MAX_MANIFEST_BYTES: usize = 512 * 1024;
/// Maximum number of HTTP `3xx` redirect hops followed manually.
const MAX_REDIRECTS: usize = 6;
/// Streaming read buffer size (`32 KiB`).
const DOWNLOAD_CHUNK_BYTES: usize = 32 * 1024;
/// Minimum interval between intermediate download progress callbacks (`100 ms`).
const PROGRESS_EMIT_INTERVAL: Duration = Duration::from_millis(100);

/// WinHTTP timeouts (milliseconds): resolve 10s, connect 10s, send 10s, receive 15s.
const RESOLVE_TIMEOUT_MS: i32 = 10_000;
const CONNECT_TIMEOUT_MS: i32 = 10_000;
const SEND_TIMEOUT_MS: i32 = 10_000;
const RECEIVE_TIMEOUT_MS: i32 = 15_000;

/// Strict production HTTPS host allowlist for Loom release manifests and artifacts.
const ALLOWED_HTTPS_HOSTS: [&str; 4] = [
    "github.com",
    "objects.githubusercontent.com",
    "release-assets.githubusercontent.com",
    "github-releases.githubusercontent.com",
];

/// Parsed and security-validated HTTP(S) URL.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct ParsedUrl {
    pub(crate) is_https: bool,
    pub(crate) host: String,
    pub(crate) port: u16,
    pub(crate) path_and_query: String,
}

impl ParsedUrl {
    #[inline]
    fn is_loopback(&self) -> bool {
        self.host == "127.0.0.1" || self.host == "localhost"
    }
}

/// RAII wrapper for WinHTTP `HINTERNET` handles (`WinHttpCloseHandle` on drop).
struct OwnedWinHttpHandle(*mut c_void);

impl OwnedWinHttpHandle {
    #[inline]
    fn from_raw(raw: *mut c_void) -> Option<Self> {
        if raw.is_null() { None } else { Some(Self(raw)) }
    }

    #[inline]
    fn as_raw(&self) -> *mut c_void {
        self.0
    }
}

impl Drop for OwnedWinHttpHandle {
    fn drop(&mut self) {
        if !self.0.is_null() {
            // SAFETY: `self.0` is an exclusively owned valid WinHTTP handle.
            unsafe {
                WinHttpCloseHandle(self.0);
            }
        }
    }
}

/// Active WinHTTP response ready for streaming body reads.
struct OpenHttpResponse {
    // Field order ensures request is closed before connection, which is closed before session.
    request: OwnedWinHttpHandle,
    _connect: OwnedWinHttpHandle,
    _session: OwnedWinHttpHandle,
    content_length: Option<u64>,
}

/// Drop guard that deletes a temporary `.part` file unless explicitly disarmed after commit.
struct TempPartCleanup<'a> {
    path: &'a Path,
    armed: bool,
}

impl<'a> TempPartCleanup<'a> {
    fn new(path: &'a Path) -> Self {
        Self { path, armed: true }
    }

    fn disarm(&mut self) {
        self.armed = false;
    }
}

impl Drop for TempPartCleanup<'_> {
    fn drop(&mut self) {
        if self.armed {
            let _ = fs::remove_file(self.path);
        }
    }
}

/// Parses and validates `raw_url` against the active build's security policy.
///
/// In release builds, ONLY `https://` URLs targeting [`ALLOWED_HTTPS_HOSTS`] are permitted.
/// In debug/test builds (`#[cfg(any(debug_assertions, test))]`), loopback `http://127.0.0.1`
/// and `http://localhost` URLs are additionally allowed for local verification.
pub(crate) fn parse_and_validate_url(raw_url: &str) -> Result<ParsedUrl, PalError> {
    let allow_dev_loopback = cfg!(any(debug_assertions, test));
    parse_and_validate_url_with_policy(raw_url, allow_dev_loopback)
}

/// Parses and validates `raw_url` using an explicit `allow_dev_loopback` toggle (for unit tests).
pub(crate) fn parse_and_validate_url_with_policy(
    raw_url: &str,
    allow_dev_loopback: bool,
) -> Result<ParsedUrl, PalError> {
    let trimmed = raw_url.trim();
    if trimmed.is_empty() {
        return Err(PalError::InvalidArgument("URL must not be empty".into()));
    }
    if trimmed.bytes().any(|b| b <= 0x20 || b == 0x7F) {
        return Err(PalError::InvalidArgument(
            "URL contains forbidden whitespace or control characters".into(),
        ));
    }

    let (is_https, rest) = if let Some(after) = trimmed.strip_prefix("https://") {
        (true, after)
    } else if let Some(after) = trimmed.strip_prefix("http://") {
        (false, after)
    } else {
        return Err(PalError::InvalidArgument(format!(
            "unsupported URL scheme in '{trimmed}' (only https:// is allowed)"
        )));
    };

    // Strip any fragment `#...` before splitting authority and path.
    let without_fragment = rest.split('#').next().unwrap_or(rest);
    let (authority, path_and_query) = match without_fragment.find(['/', '?']) {
        Some(idx) if without_fragment.as_bytes()[idx] == b'?' => (
            &without_fragment[..idx],
            format!("/{}", &without_fragment[idx..]),
        ),
        Some(idx) => (&without_fragment[..idx], without_fragment[idx..].to_owned()),
        None => (without_fragment, "/".to_owned()),
    };

    if authority.is_empty() || authority.contains('@') {
        return Err(PalError::InvalidArgument(format!(
            "invalid URL authority in '{trimmed}'"
        )));
    }

    let (raw_host, port) = match authority.rsplit_once(':') {
        Some((h, port_str)) if !h.contains(':') => {
            let parsed_port = port_str
                .parse::<u16>()
                .map_err(|_| PalError::InvalidArgument(format!("invalid URL port '{port_str}'")))?;
            if parsed_port == 0 {
                return Err(PalError::InvalidArgument(
                    "URL port must be non-zero".into(),
                ));
            }
            (h, parsed_port)
        }
        Some(_) => {
            return Err(PalError::InvalidArgument(format!(
                "unsupported host literal in '{trimmed}'"
            )));
        }
        None => (authority, if is_https { 443 } else { 80 }),
    };

    let host = raw_host.trim_end_matches('.').to_ascii_lowercase();
    if host.is_empty() {
        return Err(PalError::InvalidArgument(
            "URL host must not be empty".into(),
        ));
    }

    if is_https {
        if !ALLOWED_HTTPS_HOSTS.contains(&host.as_str()) {
            return Err(PalError::InvalidArgument(format!(
                "host '{host}' is not in the Loom update allowlist"
            )));
        }
    } else if !(allow_dev_loopback && (host == "127.0.0.1" || host == "localhost")) {
        return Err(PalError::InvalidArgument(format!(
            "insecure HTTP URL rejected for host '{host}' (HTTPS required)"
        )));
    }

    Ok(ParsedUrl {
        is_https,
        host,
        port,
        path_and_query,
    })
}

/// Validates that an artifact filename is a safe single path component without traversal or prefixes.
pub(crate) fn validate_safe_filename(filename: &str) -> Result<&str, PalError> {
    if filename.is_empty() || filename.len() > 255 {
        return Err(PalError::InvalidArgument(
            "artifact filename must be 1..=255 bytes".into(),
        ));
    }
    if filename.contains('/')
        || filename.contains('\\')
        || filename.contains("..")
        || filename.contains(':')
        || filename.bytes().any(|b| b < 0x20 || b == 0x7F)
    {
        return Err(PalError::InvalidArgument(format!(
            "artifact filename '{filename}' contains forbidden path characters"
        )));
    }
    let mut components = Path::new(filename).components();
    match (components.next(), components.next()) {
        (Some(Component::Normal(_)), None) => Ok(filename),
        _ => Err(PalError::InvalidArgument(format!(
            "artifact filename '{filename}' must be a single path component"
        ))),
    }
}

/// Fetches the raw `update-manifest.json` bytes from `url` using Windows native WinHTTP.
///
/// Enforces host allowlist validation on the initial URL and every redirect hop (up to 6) and
/// caps the manifest response body at `512 KiB`.
pub fn fetch_manifest(url: &str) -> Result<Vec<u8>, PalError> {
    let response = open_get_with_redirects(url, None)?;

    if let Some(len) = response.content_length
        && len > MAX_MANIFEST_BYTES as u64
    {
        return Err(PalError::OsError {
            code: -1,
            message: format!(
                "update manifest Content-Length ({len} bytes) exceeds 512 KiB safety limit"
            ),
        });
    }

    let initial_cap = response
        .content_length
        .map_or(8192, |n| (n as usize).min(MAX_MANIFEST_BYTES));
    let mut body = Vec::with_capacity(initial_cap);
    let mut chunk = [0u8; 8192];

    loop {
        let available = query_data_available(response.request.as_raw())?;
        if available == 0 {
            break;
        }
        let to_read = (available as usize).min(chunk.len());
        let read = read_http_data(response.request.as_raw(), &mut chunk[..to_read])?;
        if read == 0 {
            break;
        }
        if body.len().saturating_add(read) > MAX_MANIFEST_BYTES {
            return Err(PalError::OsError {
                code: -1,
                message: "update manifest response body exceeds 512 KiB safety limit".into(),
            });
        }
        body.extend_from_slice(&chunk[..read]);
    }

    Ok(body)
}

/// Streams `artifact` into `dest_dir`, verifies its CNG SHA-256 digest, and atomically moves the
/// completed `.part` file to `dest_dir/<artifact.filename>`.
pub fn download_and_verify<F>(
    artifact: &UpdateArtifact,
    dest_dir: &Path,
    cancel: &AtomicBool,
    mut on_progress: F,
) -> Result<PathBuf, PalError>
where
    F: FnMut(UpdateDownloadProgress),
{
    let safe_name = validate_safe_filename(&artifact.filename)?;
    if !is_valid_sha256_hex(&artifact.sha256) {
        return Err(PalError::InvalidArgument(format!(
            "artifact '{}' has invalid SHA-256 digest '{}'",
            artifact.filename, artifact.sha256
        )));
    }
    if cancel.load(Ordering::Relaxed) {
        return Err(PalError::Cancelled);
    }

    ensure_safe_dest_dir(dest_dir)?;

    let final_path = dest_dir.join(safe_name);
    let part_path = dest_dir.join(format!("{safe_name}.part"));

    // Reject if a pre-existing `.part` path is a symlink/reparse point.
    reject_reparse_point_if_exists(&part_path)?;
    reject_reparse_point_if_exists(&final_path)?;

    let response = open_get_with_redirects(&artifact.url, Some(cancel))?;
    let total_bytes = response
        .content_length
        .or_else(|| (artifact.size > 0).then_some(artifact.size));

    let mut part_file = OpenOptions::new()
        .create(true)
        .write(true)
        .truncate(true)
        .custom_flags(FILE_FLAG_OPEN_REPARSE_POINT)
        .open(&part_path)?;
    let mut part_cleanup = TempPartCleanup::new(&part_path);

    let mut hasher = CngSha256::new()?;
    let mut buf = [0u8; DOWNLOAD_CHUNK_BYTES];
    let mut downloaded_bytes: u64 = 0;

    let started_at = Instant::now();
    let mut last_emit_at = started_at;

    loop {
        if cancel.load(Ordering::Relaxed) {
            drop(part_file);
            return Err(PalError::Cancelled);
        }

        let available = query_data_available(response.request.as_raw())?;
        if available == 0 {
            break;
        }

        let to_read = (available as usize).min(buf.len());
        let read = read_http_data(response.request.as_raw(), &mut buf[..to_read])?;
        if read == 0 {
            break;
        }

        if cancel.load(Ordering::Relaxed) {
            drop(part_file);
            return Err(PalError::Cancelled);
        }

        let slice = &buf[..read];
        part_file.write_all(slice)?;
        hasher.update(slice)?;
        downloaded_bytes = downloaded_bytes.saturating_add(read as u64);

        let now = Instant::now();
        if now.duration_since(last_emit_at) >= PROGRESS_EMIT_INTERVAL {
            let elapsed_secs = now.duration_since(started_at).as_secs_f64();
            let speed_bytes_per_sec = if elapsed_secs > 0.0 {
                (downloaded_bytes as f64 / elapsed_secs) as u64
            } else {
                0
            };
            on_progress(UpdateDownloadProgress {
                downloaded_bytes,
                total_bytes,
                speed_bytes_per_sec,
            });
            last_emit_at = now;
        }
    }

    if cancel.load(Ordering::Relaxed) {
        drop(part_file);
        return Err(PalError::Cancelled);
    }

    part_file.flush()?;
    drop(part_file);

    // Emit final completion snapshot before digest verification.
    let elapsed_secs = Instant::now().duration_since(started_at).as_secs_f64();
    let final_speed = if elapsed_secs > 0.0 {
        (downloaded_bytes as f64 / elapsed_secs) as u64
    } else {
        downloaded_bytes
    };
    on_progress(UpdateDownloadProgress {
        downloaded_bytes,
        total_bytes: total_bytes.or(Some(downloaded_bytes)),
        speed_bytes_per_sec: final_speed,
    });

    let actual_sha256 = hasher.finish_hex()?;
    if !actual_sha256.eq_ignore_ascii_case(&artifact.sha256) {
        return Err(PalError::OsError {
            code: -1,
            message: format!(
                "SHA-256 checksum mismatch for '{}': expected {}, got {}",
                artifact.filename, artifact.sha256, actual_sha256
            ),
        });
    }

    move_file_replace(&part_path, &final_path)?;
    part_cleanup.disarm();
    Ok(final_path)
}

/// Opens a WinHTTP `GET` request, manually validating and following up to [`MAX_REDIRECTS`] `3xx`
/// redirects while enforcing the host allowlist on every hop.
fn open_get_with_redirects(
    initial_url: &str,
    cancel: Option<&AtomicBool>,
) -> Result<OpenHttpResponse, PalError> {
    let mut current_url = parse_and_validate_url(initial_url)?;

    for hop in 0..=MAX_REDIRECTS {
        if cancel.is_some_and(|c| c.load(Ordering::Relaxed)) {
            return Err(PalError::Cancelled);
        }

        let session = open_winhttp_session(current_url.is_loopback())?;
        // SAFETY: `session` is a valid WinHTTP session handle.
        let timeout_ok = unsafe {
            WinHttpSetTimeouts(
                session.as_raw(),
                RESOLVE_TIMEOUT_MS,
                CONNECT_TIMEOUT_MS,
                SEND_TIMEOUT_MS,
                RECEIVE_TIMEOUT_MS,
            )
        };
        if timeout_ok == 0 {
            // SAFETY: Reads thread-local Win32 error set by `WinHttpSetTimeouts`.
            let err = unsafe { GetLastError() };
            return Err(map_win32_error(err, None, "WinHttpSetTimeouts"));
        }

        let wide_host = to_wide_null(&current_url.host);
        // SAFETY: `session` is valid and `wide_host` is null-terminated UTF-16.
        let connect_raw =
            unsafe { WinHttpConnect(session.as_raw(), wide_host.as_ptr(), current_url.port, 0) };
        let Some(connect) = OwnedWinHttpHandle::from_raw(connect_raw) else {
            // SAFETY: Reads thread-local Win32 error set by `WinHttpConnect`.
            let err = unsafe { GetLastError() };
            return Err(map_win32_error(err, None, "WinHttpConnect"));
        };

        let wide_verb = to_wide_null("GET");
        let wide_path = to_wide_null(&current_url.path_and_query);
        let flags = if current_url.is_https {
            WINHTTP_FLAG_SECURE
        } else {
            0
        };
        // SAFETY: `connect` is valid; `wide_verb` and `wide_path` are null-terminated UTF-16.
        let req_raw = unsafe {
            WinHttpOpenRequest(
                connect.as_raw(),
                wide_verb.as_ptr(),
                wide_path.as_ptr(),
                ptr::null(),
                ptr::null(),
                ptr::null(),
                flags,
            )
        };
        let Some(request) = OwnedWinHttpHandle::from_raw(req_raw) else {
            // SAFETY: Reads thread-local Win32 error set by `WinHttpOpenRequest`.
            let err = unsafe { GetLastError() };
            return Err(map_win32_error(err, None, "WinHttpOpenRequest"));
        };

        // Disable automatic redirects so every `Location` target is explicitly allowlist-checked.
        let redirect_policy: u32 = WINHTTP_OPTION_REDIRECT_POLICY_NEVER;
        // SAFETY: `request` is valid and `redirect_policy` has exact size `size_of::<u32>()`.
        let opt_ok = unsafe {
            WinHttpSetOption(
                request.as_raw(),
                WINHTTP_OPTION_REDIRECT_POLICY,
                (&redirect_policy as *const u32).cast::<c_void>(),
                size_of::<u32>() as u32,
            )
        };
        if opt_ok == 0 {
            // SAFETY: Reads thread-local Win32 error set by `WinHttpSetOption`.
            let err = unsafe { GetLastError() };
            return Err(map_win32_error(
                err,
                None,
                "WinHttpSetOption(REDIRECT_POLICY)",
            ));
        }

        // SAFETY: `request` is valid; no additional headers or request body are sent for GET.
        let send_ok = unsafe {
            WinHttpSendRequest(request.as_raw(), ptr::null(), 0, ptr::null_mut(), 0, 0, 0)
        };
        if send_ok == 0 {
            // SAFETY: Reads thread-local Win32 error set by `WinHttpSendRequest`.
            let err = unsafe { GetLastError() };
            return Err(map_win32_error(err, None, "WinHttpSendRequest"));
        }

        // SAFETY: `request` has a sent HTTP request ready to receive response headers.
        let recv_ok = unsafe { WinHttpReceiveResponse(request.as_raw(), ptr::null_mut()) };
        if recv_ok == 0 {
            // SAFETY: Reads thread-local Win32 error set by `WinHttpReceiveResponse`.
            let err = unsafe { GetLastError() };
            return Err(map_win32_error(err, None, "WinHttpReceiveResponse"));
        }

        let status_code = query_status_code(request.as_raw())?;
        if matches!(status_code, 301 | 302 | 303 | 307 | 308) {
            if hop == MAX_REDIRECTS {
                return Err(PalError::OsError {
                    code: status_code as i32,
                    message: format!("exceeded maximum HTTP redirect limit ({MAX_REDIRECTS})"),
                });
            }
            let location = query_header_string(request.as_raw(), WINHTTP_QUERY_LOCATION)?
                .ok_or_else(|| PalError::OsError {
                    code: status_code as i32,
                    message: format!("HTTP {status_code} redirect missing Location header"),
                })?;
            let resolved = resolve_redirect_url(&current_url, &location)?;
            current_url = parse_and_validate_url(&resolved)?;
            continue;
        }

        if status_code != 200 {
            return Err(PalError::OsError {
                code: status_code as i32,
                message: format!("unexpected HTTP status {status_code}"),
            });
        }

        let content_length = query_header_string(request.as_raw(), WINHTTP_QUERY_CONTENT_LENGTH)?
            .and_then(|s| s.trim().parse::<u64>().ok());

        return Ok(OpenHttpResponse {
            request,
            _connect: connect,
            _session: session,
            content_length,
        });
    }

    Err(PalError::OsError {
        code: -1,
        message: "HTTP redirect loop terminated unexpectedly".into(),
    })
}

fn open_winhttp_session(is_loopback: bool) -> Result<OwnedWinHttpHandle, PalError> {
    let user_agent = to_wide_null(&format!("Loom-Updater/{}", env!("CARGO_PKG_VERSION")));

    if is_loopback {
        // SAFETY: `user_agent` is null-terminated UTF-16; bypass system proxy for local test servers.
        let raw = unsafe {
            WinHttpOpen(
                user_agent.as_ptr(),
                WINHTTP_ACCESS_TYPE_NO_PROXY,
                ptr::null(),
                ptr::null(),
                0,
            )
        };
        if let Some(handle) = OwnedWinHttpHandle::from_raw(raw) {
            return Ok(handle);
        }
        // SAFETY: Reads thread-local Win32 error set by `WinHttpOpen`.
        let err = unsafe { GetLastError() };
        return Err(map_win32_error(err, None, "WinHttpOpen(NO_PROXY)"));
    }

    // Prefer `WINHTTP_ACCESS_TYPE_AUTOMATIC_PROXY` (Windows 8.1+ WPAD/WinINET auto-proxy),
    // falling back cleanly to `WINHTTP_ACCESS_TYPE_DEFAULT_PROXY` if unavailable.
    // SAFETY: `user_agent` is null-terminated UTF-16.
    let auto_raw = unsafe {
        WinHttpOpen(
            user_agent.as_ptr(),
            WINHTTP_ACCESS_TYPE_AUTOMATIC_PROXY,
            ptr::null(),
            ptr::null(),
            0,
        )
    };
    if let Some(handle) = OwnedWinHttpHandle::from_raw(auto_raw) {
        return Ok(handle);
    }

    // SAFETY: `user_agent` is null-terminated UTF-16.
    let default_raw = unsafe {
        WinHttpOpen(
            user_agent.as_ptr(),
            WINHTTP_ACCESS_TYPE_DEFAULT_PROXY,
            ptr::null(),
            ptr::null(),
            0,
        )
    };
    if let Some(handle) = OwnedWinHttpHandle::from_raw(default_raw) {
        return Ok(handle);
    }

    // SAFETY: Reads thread-local Win32 error set by `WinHttpOpen`.
    let err = unsafe { GetLastError() };
    Err(map_win32_error(err, None, "WinHttpOpen"))
}

fn resolve_redirect_url(current: &ParsedUrl, location: &str) -> Result<String, PalError> {
    let trimmed = location.trim();
    if trimmed.is_empty() {
        return Err(PalError::InvalidArgument(
            "HTTP redirect Location header is empty".into(),
        ));
    }
    if trimmed.starts_with("https://") || trimmed.starts_with("http://") {
        return Ok(trimmed.to_owned());
    }
    if trimmed.starts_with('/') && !trimmed.starts_with("//") {
        let scheme = if current.is_https { "https" } else { "http" };
        let default_port = if current.is_https { 443 } else { 80 };
        if current.port == default_port {
            return Ok(format!("{scheme}://{}{trimmed}", current.host));
        }
        return Ok(format!(
            "{scheme}://{}:{}{trimmed}",
            current.host, current.port
        ));
    }

    Err(PalError::InvalidArgument(format!(
        "unsupported redirect Location '{trimmed}'"
    )))
}

fn query_status_code(request: *mut c_void) -> Result<u32, PalError> {
    let mut status: u32 = 0;
    let mut size: u32 = size_of::<u32>() as u32;
    // SAFETY: `request` is a valid received WinHTTP request and `status` has size `u32`.
    let ok = unsafe {
        WinHttpQueryHeaders(
            request,
            WINHTTP_QUERY_STATUS_CODE | WINHTTP_QUERY_FLAG_NUMBER,
            ptr::null(),
            (&mut status as *mut u32).cast::<c_void>(),
            &mut size,
            ptr::null_mut(),
        )
    };
    if ok == 0 {
        // SAFETY: Reads thread-local Win32 error set by `WinHttpQueryHeaders`.
        let err = unsafe { GetLastError() };
        return Err(map_win32_error(
            err,
            None,
            "WinHttpQueryHeaders(STATUS_CODE)",
        ));
    }
    Ok(status)
}

fn query_header_string(request: *mut c_void, query_flag: u32) -> Result<Option<String>, PalError> {
    let mut byte_len: u32 = 0;
    // SAFETY: First call with null buffer queries required byte length for the header.
    let ok = unsafe {
        WinHttpQueryHeaders(
            request,
            query_flag,
            ptr::null(),
            ptr::null_mut(),
            &mut byte_len,
            ptr::null_mut(),
        )
    };
    if ok == 0 {
        // SAFETY: Reads thread-local Win32 error set by `WinHttpQueryHeaders`.
        let err = unsafe { GetLastError() };
        if err != ERROR_INSUFFICIENT_BUFFER {
            return Ok(None);
        }
    }
    if byte_len == 0 {
        return Ok(None);
    }

    let units = (byte_len as usize).div_ceil(2);
    let mut buf = vec![0u16; units.saturating_add(1)];
    let mut actual_bytes = (buf.len() * 2) as u32;

    // SAFETY: `buf` is allocated with `actual_bytes` capacity for the UTF-16 header value.
    let read_ok = unsafe {
        WinHttpQueryHeaders(
            request,
            query_flag,
            ptr::null(),
            buf.as_mut_ptr().cast::<c_void>(),
            &mut actual_bytes,
            ptr::null_mut(),
        )
    };
    if read_ok == 0 {
        // SAFETY: Reads thread-local Win32 error set by `WinHttpQueryHeaders`.
        let err = unsafe { GetLastError() };
        return Err(map_win32_error(err, None, "WinHttpQueryHeaders"));
    }

    let text = decode_wide_nul(&buf);
    Ok((!text.is_empty()).then_some(text))
}

fn query_data_available(request: *mut c_void) -> Result<u32, PalError> {
    let mut available: u32 = 0;
    // SAFETY: `request` is a valid received WinHTTP request.
    let ok = unsafe { WinHttpQueryDataAvailable(request, &mut available) };
    if ok == 0 {
        // SAFETY: Reads thread-local Win32 error set by `WinHttpQueryDataAvailable`.
        let err = unsafe { GetLastError() };
        return Err(map_win32_error(err, None, "WinHttpQueryDataAvailable"));
    }
    Ok(available)
}

fn read_http_data(request: *mut c_void, buf: &mut [u8]) -> Result<usize, PalError> {
    let mut bytes_read: u32 = 0;
    // SAFETY: `request` is valid and `buf` is writable for `buf.len()` bytes.
    let ok = unsafe {
        WinHttpReadData(
            request,
            buf.as_mut_ptr().cast::<c_void>(),
            buf.len() as u32,
            &mut bytes_read,
        )
    };
    if ok == 0 {
        // SAFETY: Reads thread-local Win32 error set by `WinHttpReadData`.
        let err = unsafe { GetLastError() };
        return Err(map_win32_error(err, None, "WinHttpReadData"));
    }
    Ok(bytes_read as usize)
}

/// Ensures `dest_dir` exists as a genuine directory and rejects NTFS reparse points/junctions.
pub(crate) fn ensure_safe_dest_dir(dest_dir: &Path) -> Result<(), PalError> {
    let wide = os_str_to_wide_null(dest_dir.as_os_str());
    // SAFETY: `wide` is a null-terminated UTF-16 filesystem path.
    let existing_attrs = unsafe { GetFileAttributesW(wide.as_ptr()) };
    if existing_attrs == INVALID_FILE_ATTRIBUTES {
        fs::create_dir_all(dest_dir)?;
    }

    // Re-check final attributes to guarantee a real non-reparse directory.
    // SAFETY: `wide` is a null-terminated UTF-16 filesystem path.
    let attrs = unsafe { GetFileAttributesW(wide.as_ptr()) };
    if attrs == INVALID_FILE_ATTRIBUTES {
        // SAFETY: Reads thread-local Win32 error set by `GetFileAttributesW`.
        let err = unsafe { GetLastError() };
        return Err(map_win32_error(err, None, "GetFileAttributesW(dest_dir)"));
    }
    if (attrs & FILE_ATTRIBUTE_DIRECTORY) == 0 {
        return Err(PalError::InvalidArgument(format!(
            "download destination '{}' is not a directory",
            dest_dir.display()
        )));
    }
    if (attrs & FILE_ATTRIBUTE_REPARSE_POINT) != 0 {
        return Err(PalError::InvalidArgument(format!(
            "download destination '{}' must not be a symlink or reparse point",
            dest_dir.display()
        )));
    }
    Ok(())
}

/// Rejects `path` if it exists and carries `FILE_ATTRIBUTE_REPARSE_POINT`.
pub(crate) fn reject_reparse_point_if_exists(path: &Path) -> Result<(), PalError> {
    let wide = os_str_to_wide_null(path.as_os_str());
    // SAFETY: `wide` is a null-terminated UTF-16 path.
    let attrs = unsafe { GetFileAttributesW(wide.as_ptr()) };
    if attrs != INVALID_FILE_ATTRIBUTES && (attrs & FILE_ATTRIBUTE_REPARSE_POINT) != 0 {
        return Err(PalError::InvalidArgument(format!(
            "refusing to touch reparse point '{}'",
            path.display()
        )));
    }
    Ok(())
}

/// Atomically replaces `dst` with `src` using `MoveFileExW(..., MOVEFILE_REPLACE_EXISTING)`.
pub(crate) fn move_file_replace(src: &Path, dst: &Path) -> Result<(), PalError> {
    let wide_src = os_str_to_wide_null(src.as_os_str());
    let wide_dst = os_str_to_wide_null(dst.as_os_str());
    // SAFETY: Both paths are null-terminated UTF-16 strings.
    let ok = unsafe {
        MoveFileExW(
            wide_src.as_ptr(),
            wide_dst.as_ptr(),
            MOVEFILE_REPLACE_EXISTING,
        )
    };
    if ok == 0 {
        // SAFETY: Reads thread-local Win32 error set by `MoveFileExW`.
        let err = unsafe { GetLastError() };
        return Err(map_win32_error(err, None, "MoveFileExW"));
    }
    Ok(())
}
