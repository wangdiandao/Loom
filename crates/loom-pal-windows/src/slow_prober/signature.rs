//! Offline Authenticode & Windows catalog signature verification (`wintrust.dll` + `crypt32.dll`).
//!
//! Strictly observes Loom's anti-hang & zero-network red lines:
//! - Dynamically loads `wintrust.dll` via [`OwnedModule::load`] (`LOAD_LIBRARY_SEARCH_SYSTEM32`)
//!   so `wintrust.dll` stays off Loom's startup import table and cannot be sideloaded.
//! - Every `WinVerifyTrust` invocation sets `WTD_UI_NONE`, `WTD_REVOKE_NONE`, and
//!   `WTD_CACHE_ONLY_URL_RETRIEVAL | WTD_REVOCATION_CHECK_NONE` — guaranteeing zero outbound
//!   CRL/OCSP/AIA network traffic.
//! - Callers must bypass UNC / `DRIVE_REMOTE` paths before calling into this module and run
//!   verification inside the slow-lane [`crate::CircuitBreaker`].

use std::ffi::c_void;
use std::mem::{size_of, transmute};
use std::ptr;
use std::sync::{Arc, OnceLock};

use loom_types::SignatureStatus;
use windows_sys::Win32::Foundation::{
    CERT_E_EXPIRED, CERT_E_REVOKED, CERT_E_UNTRUSTEDROOT, CRYPT_E_BAD_MSG, CRYPT_E_HASH_VALUE,
    CRYPT_E_SECURITY_SETTINGS, FALSE, GENERIC_READ, HANDLE, HWND, INVALID_HANDLE_VALUE,
    TRUST_E_BAD_DIGEST, TRUST_E_EXPLICIT_DISTRUST, TRUST_E_FAIL, TRUST_E_NOSIGNATURE,
    TRUST_E_PROVIDER_UNKNOWN, TRUST_E_SUBJECT_FORM_UNKNOWN, TRUST_E_SUBJECT_NOT_TRUSTED,
};
use windows_sys::Win32::Security::Cryptography::Catalog::CATALOG_INFO;
use windows_sys::Win32::Security::Cryptography::{
    BCRYPT_SHA1_ALGORITHM, BCRYPT_SHA256_ALGORITHM, CERT_NAME_SIMPLE_DISPLAY_TYPE,
    CERT_STRONG_SIGN_PARA, CertGetNameStringW,
};
use windows_sys::Win32::Security::WinTrust::{
    CRYPT_PROVIDER_DATA, CRYPT_PROVIDER_SGNR, DRIVER_ACTION_VERIFY,
    WINTRUST_ACTION_GENERIC_VERIFY_V2, WINTRUST_CATALOG_INFO, WINTRUST_DATA, WINTRUST_DATA_0,
    WINTRUST_FILE_INFO, WTD_CACHE_ONLY_URL_RETRIEVAL, WTD_CHOICE_CATALOG, WTD_CHOICE_FILE,
    WTD_REVOCATION_CHECK_NONE, WTD_REVOKE_NONE, WTD_STATEACTION_CLOSE, WTD_STATEACTION_VERIFY,
    WTD_UI_NONE,
};
use windows_sys::Win32::Storage::FileSystem::{
    CreateFileW, FILE_ATTRIBUTE_NORMAL, FILE_SHARE_DELETE, FILE_SHARE_READ, FILE_SHARE_WRITE,
    OPEN_EXISTING,
};
use windows_sys::core::{BOOL, GUID, PCWSTR};

use crate::handle::{OwnedHandle, OwnedModule, decode_wide_nul_nonempty, to_wide_null};

/// Mandatory offline-only provider flags passed to every `WinVerifyTrust` call.
const OFFLINE_PROV_FLAGS: u32 = WTD_CACHE_ONLY_URL_RETRIEVAL | WTD_REVOCATION_CHECK_NONE;

type FnWinVerifyTrust = unsafe extern "system" fn(HWND, *mut GUID, *mut c_void) -> i32;
type FnWTHelperProvDataFromStateData =
    unsafe extern "system" fn(HANDLE) -> *mut CRYPT_PROVIDER_DATA;
type FnWTHelperGetProvSignerFromChain =
    unsafe extern "system" fn(*mut CRYPT_PROVIDER_DATA, u32, BOOL, u32) -> *mut CRYPT_PROVIDER_SGNR;
type FnCryptCATAdminAcquireContext2 = unsafe extern "system" fn(
    *mut isize,
    *const GUID,
    PCWSTR,
    *const CERT_STRONG_SIGN_PARA,
    u32,
) -> BOOL;
type FnCryptCATAdminCalcHashFromFileHandle2 =
    unsafe extern "system" fn(isize, HANDLE, *mut u32, *mut u8, u32) -> BOOL;
type FnCryptCATAdminEnumCatalogFromHash =
    unsafe extern "system" fn(isize, *const u8, u32, u32, *mut isize) -> isize;
type FnCryptCATCatalogInfoFromContext =
    unsafe extern "system" fn(isize, *mut CATALOG_INFO, u32) -> BOOL;
type FnCryptCATAdminReleaseCatalogContext = unsafe extern "system" fn(isize, isize, u32) -> BOOL;
type FnCryptCATAdminReleaseContext = unsafe extern "system" fn(isize, u32) -> BOOL;

/// Lazily loaded `wintrust.dll` function table pinned strictly to `%SystemRoot%\System32`.
struct WinTrustApi {
    _module: OwnedModule,
    win_verify_trust: FnWinVerifyTrust,
    prov_data_from_state_data: FnWTHelperProvDataFromStateData,
    get_prov_signer_from_chain: FnWTHelperGetProvSignerFromChain,
    cat_acquire_context2: Option<FnCryptCATAdminAcquireContext2>,
    cat_calc_hash2: Option<FnCryptCATAdminCalcHashFromFileHandle2>,
    cat_enum_from_hash: Option<FnCryptCATAdminEnumCatalogFromHash>,
    cat_info_from_context: Option<FnCryptCATCatalogInfoFromContext>,
    cat_release_catalog_context: Option<FnCryptCATAdminReleaseCatalogContext>,
    cat_release_context: Option<FnCryptCATAdminReleaseContext>,
}

// SAFETY: `OwnedModule` is `Send + Sync` and all function pointers are immutable process-wide
// addresses inside `wintrust.dll` kept alive by `_module` for the entire lifetime of `OnceLock`.
unsafe impl Send for WinTrustApi {}
unsafe impl Sync for WinTrustApi {}

fn wintrust_api() -> Option<&'static WinTrustApi> {
    static API: OnceLock<Option<WinTrustApi>> = OnceLock::new();
    API.get_or_init(|| {
        let module = OwnedModule::load("wintrust.dll").ok()?;

        // SAFETY: Every resolved export matches the exact Win32 ABI signature in `wintrust.h` / `mscat.h`.
        let win_verify_trust: FnWinVerifyTrust =
            unsafe { transmute(module.proc_addr(b"WinVerifyTrust\0")?) };
        let prov_data_from_state_data: FnWTHelperProvDataFromStateData =
            unsafe { transmute(module.proc_addr(b"WTHelperProvDataFromStateData\0")?) };
        let get_prov_signer_from_chain: FnWTHelperGetProvSignerFromChain =
            unsafe { transmute(module.proc_addr(b"WTHelperGetProvSignerFromChain\0")?) };

        let cat_acquire_context2 = module
            .proc_addr(b"CryptCATAdminAcquireContext2\0")
            .map(|p| unsafe { transmute::<*const c_void, FnCryptCATAdminAcquireContext2>(p) });
        let cat_calc_hash2 = module
            .proc_addr(b"CryptCATAdminCalcHashFromFileHandle2\0")
            .map(|p| unsafe {
                transmute::<*const c_void, FnCryptCATAdminCalcHashFromFileHandle2>(p)
            });
        let cat_enum_from_hash = module
            .proc_addr(b"CryptCATAdminEnumCatalogFromHash\0")
            .map(|p| unsafe { transmute::<*const c_void, FnCryptCATAdminEnumCatalogFromHash>(p) });
        let cat_info_from_context = module
            .proc_addr(b"CryptCATCatalogInfoFromContext\0")
            .map(|p| unsafe { transmute::<*const c_void, FnCryptCATCatalogInfoFromContext>(p) });
        let cat_release_catalog_context = module
            .proc_addr(b"CryptCATAdminReleaseCatalogContext\0")
            .map(|p| unsafe {
                transmute::<*const c_void, FnCryptCATAdminReleaseCatalogContext>(p)
            });
        let cat_release_context = module
            .proc_addr(b"CryptCATAdminReleaseContext\0")
            .map(|p| unsafe { transmute::<*const c_void, FnCryptCATAdminReleaseContext>(p) });

        Some(WinTrustApi {
            _module: module,
            win_verify_trust,
            prov_data_from_state_data,
            get_prov_signer_from_chain,
            cat_acquire_context2,
            cat_calc_hash2,
            cat_enum_from_hash,
            cat_info_from_context,
            cat_release_catalog_context,
            cat_release_context,
        })
    })
    .as_ref()
}

/// RAII guard closing a `WinVerifyTrust` `WTD_STATEACTION_VERIFY` state handle on drop.
struct WinTrustStateGuard<'a> {
    api: &'a WinTrustApi,
    action_id: GUID,
    wtd: WINTRUST_DATA,
}

impl Drop for WinTrustStateGuard<'_> {
    fn drop(&mut self) {
        if !self.wtd.hWVTStateData.is_null() {
            self.wtd.dwStateAction = WTD_STATEACTION_CLOSE;
            // SAFETY: Releases the state data allocated by the paired `WTD_STATEACTION_VERIFY` call.
            unsafe {
                (self.api.win_verify_trust)(
                    INVALID_HANDLE_VALUE,
                    &mut self.action_id,
                    (&mut self.wtd as *mut WINTRUST_DATA).cast::<c_void>(),
                );
            }
        }
    }
}

/// RAII owner of a `HCATADMIN` context returned by `CryptCATAdminAcquireContext2`.
struct OwnedCatAdmin<'a> {
    release_fn: FnCryptCATAdminReleaseContext,
    handle: isize,
    _marker: std::marker::PhantomData<&'a WinTrustApi>,
}

impl Drop for OwnedCatAdmin<'_> {
    fn drop(&mut self) {
        if self.handle != 0 {
            // SAFETY: Releases an exclusively owned `HCATADMIN` context.
            unsafe {
                (self.release_fn)(self.handle, 0);
            }
        }
    }
}

/// RAII owner of a `HCATINFO` catalog enumeration handle.
struct OwnedCatInfo<'a> {
    release_fn: FnCryptCATAdminReleaseCatalogContext,
    cat_admin: isize,
    cat_info: isize,
    _marker: std::marker::PhantomData<&'a WinTrustApi>,
}

impl Drop for OwnedCatInfo<'_> {
    fn drop(&mut self) {
        if self.cat_info != 0 {
            // SAFETY: Releases an exclusively owned `HCATINFO` bound to `cat_admin`.
            unsafe {
                (self.release_fn)(self.cat_admin, self.cat_info, 0);
            }
        }
    }
}

/// Pure helper mapping a `WinVerifyTrust` status / `HRESULT` code into [`SignatureStatus`].
pub(super) const fn map_wintrust_status(status: i32) -> SignatureStatus {
    match status {
        0 => SignatureStatus::Verified,
        TRUST_E_NOSIGNATURE | TRUST_E_SUBJECT_FORM_UNKNOWN | TRUST_E_PROVIDER_UNKNOWN => {
            SignatureStatus::Unsigned
        }
        TRUST_E_EXPLICIT_DISTRUST
        | CERT_E_REVOKED
        | TRUST_E_SUBJECT_NOT_TRUSTED
        | CRYPT_E_SECURITY_SETTINGS => SignatureStatus::Distrusted,
        TRUST_E_BAD_DIGEST | CERT_E_UNTRUSTEDROOT | CERT_E_EXPIRED | TRUST_E_FAIL
        | CRYPT_E_HASH_VALUE | CRYPT_E_BAD_MSG => SignatureStatus::Invalid,
        _ => SignatureStatus::Invalid,
    }
}

/// Formats a binary catalog hash into an uppercase hex member tag expected by `WINTRUST_CATALOG_INFO`.
pub(super) fn format_catalog_member_tag(hash: &[u8]) -> String {
    const HEX: &[u8; 16] = b"0123456789ABCDEF";
    let mut out = String::with_capacity(hash.len() * 2);
    for &b in hash {
        out.push(HEX[(b >> 4) as usize] as char);
        out.push(HEX[(b & 0x0F) as usize] as char);
    }
    out
}

/// Verifies a local executable's embedded Authenticode or Windows catalog signature strictly offline.
///
/// Never performs network I/O (`WTD_CACHE_ONLY_URL_RETRIEVAL | WTD_REVOCATION_CHECK_NONE` and
/// `WTD_REVOKE_NONE`). Callers must skip UNC / `DRIVE_REMOTE` paths beforehand.
pub(super) fn verify_file_signature_offline(exe_path: &str) -> (SignatureStatus, Option<Arc<str>>) {
    let trimmed = exe_path.trim();
    if trimmed.is_empty() {
        return (SignatureStatus::Unknown, None);
    }

    let Some(api) = wintrust_api() else {
        return (SignatureStatus::Unknown, None);
    };

    let wide_path = to_wide_null(trimmed);

    // 1. Embedded Authenticode signature verification.
    let (embedded_status, embedded_signer) = verify_embedded_signature(api, &wide_path);
    if embedded_status != SignatureStatus::Unsigned {
        return (embedded_status, embedded_signer);
    }

    // 2. Windows catalog signature fallback (standard for inbox Windows binaries like notepad/svchost).
    if let Some((cat_status, cat_signer)) = verify_catalog_signature(api, &wide_path) {
        return (cat_status, cat_signer);
    }

    (SignatureStatus::Unsigned, None)
}

fn verify_embedded_signature(
    api: &WinTrustApi,
    wide_path: &[u16],
) -> (SignatureStatus, Option<Arc<str>>) {
    let mut file_info = WINTRUST_FILE_INFO {
        cbStruct: size_of::<WINTRUST_FILE_INFO>() as u32,
        pcwszFilePath: wide_path.as_ptr(),
        hFile: ptr::null_mut(),
        pgKnownSubject: ptr::null_mut(),
    };

    let mut action_id = WINTRUST_ACTION_GENERIC_VERIFY_V2;
    let mut wtd = WINTRUST_DATA {
        cbStruct: size_of::<WINTRUST_DATA>() as u32,
        pPolicyCallbackData: ptr::null_mut(),
        pSIPClientData: ptr::null_mut(),
        dwUIChoice: WTD_UI_NONE,
        fdwRevocationChecks: WTD_REVOKE_NONE,
        dwUnionChoice: WTD_CHOICE_FILE,
        Anonymous: WINTRUST_DATA_0 {
            pFile: &mut file_info,
        },
        dwStateAction: WTD_STATEACTION_VERIFY,
        hWVTStateData: ptr::null_mut(),
        pwszURLReference: ptr::null_mut(),
        dwProvFlags: OFFLINE_PROV_FLAGS,
        dwUIContext: 0,
        pSignatureSettings: ptr::null_mut(),
    };

    // SAFETY: `action_id`, `wtd`, and `file_info` remain live for the duration of `WinVerifyTrust`,
    // and `WTD_CACHE_ONLY_URL_RETRIEVAL | WTD_REVOCATION_CHECK_NONE` forbids any network calls.
    let raw_status = unsafe {
        (api.win_verify_trust)(
            INVALID_HANDLE_VALUE,
            &mut action_id,
            (&mut wtd as *mut WINTRUST_DATA).cast::<c_void>(),
        )
    };

    let state_guard = WinTrustStateGuard {
        api,
        action_id,
        wtd,
    };

    let status = map_wintrust_status(raw_status);
    let signer = if status != SignatureStatus::Unsigned {
        extract_signer_cn(api, state_guard.wtd.hWVTStateData)
    } else {
        None
    };

    drop(state_guard);
    (status, signer)
}

fn verify_catalog_signature(
    api: &WinTrustApi,
    wide_path: &[u16],
) -> Option<(SignatureStatus, Option<Arc<str>>)> {
    let acquire = api.cat_acquire_context2?;
    let calc_hash = api.cat_calc_hash2?;
    let enum_cat = api.cat_enum_from_hash?;
    let cat_info_fn = api.cat_info_from_context?;
    let release_cat = api.cat_release_catalog_context?;
    let release_admin = api.cat_release_context?;

    // Open the target executable read-only with full sharing so locked running images can be hashed.
    // SAFETY: `wide_path` is a valid NUL-terminated UTF-16 local path.
    let raw_file = unsafe {
        CreateFileW(
            wide_path.as_ptr(),
            GENERIC_READ,
            FILE_SHARE_READ | FILE_SHARE_WRITE | FILE_SHARE_DELETE,
            ptr::null(),
            OPEN_EXISTING,
            FILE_ATTRIBUTE_NORMAL,
            ptr::null_mut(),
        )
    };
    let file_handle = OwnedHandle::from_raw(raw_file)?;

    // Try SHA-256 catalog first (Windows 10/11 standard), then SHA-1 for legacy inbox catalogs.
    for hash_alg in [BCRYPT_SHA256_ALGORITHM, BCRYPT_SHA1_ALGORITHM] {
        let mut cat_admin_raw: isize = 0;
        // SAFETY: `DRIVER_ACTION_VERIFY` and `hash_alg` are valid static constants.
        let ok = unsafe {
            acquire(
                &mut cat_admin_raw,
                &DRIVER_ACTION_VERIFY,
                hash_alg,
                ptr::null(),
                0,
            )
        };
        if ok == 0 || cat_admin_raw == 0 {
            continue;
        }
        let cat_admin = OwnedCatAdmin {
            release_fn: release_admin,
            handle: cat_admin_raw,
            _marker: std::marker::PhantomData,
        };

        let mut hash_len: u32 = 0;
        // First call discovers required hash buffer size.
        // SAFETY: Null buffer is documented for size discovery in `CryptCATAdminCalcHashFromFileHandle2`.
        let _ = unsafe {
            calc_hash(
                cat_admin.handle,
                file_handle.as_raw(),
                &mut hash_len,
                ptr::null_mut(),
                0,
            )
        };
        if hash_len == 0 || hash_len > 256 {
            continue;
        }

        let mut hash_buf = vec![0u8; hash_len as usize];
        // SAFETY: `hash_buf` has exact size `hash_len` bytes.
        let hashed = unsafe {
            calc_hash(
                cat_admin.handle,
                file_handle.as_raw(),
                &mut hash_len,
                hash_buf.as_mut_ptr(),
                0,
            )
        };
        if hashed == 0 || hash_len == 0 {
            continue;
        }
        hash_buf.truncate(hash_len as usize);

        // SAFETY: `hash_buf` holds `hash_len` valid hash bytes.
        let cat_info_raw = unsafe {
            enum_cat(
                cat_admin.handle,
                hash_buf.as_ptr(),
                hash_buf.len() as u32,
                0,
                ptr::null_mut(),
            )
        };
        if cat_info_raw == 0 {
            continue;
        }
        let cat_info_guard = OwnedCatInfo {
            release_fn: release_cat,
            cat_admin: cat_admin.handle,
            cat_info: cat_info_raw,
            _marker: std::marker::PhantomData,
        };

        let mut cat_info = CATALOG_INFO {
            cbStruct: size_of::<CATALOG_INFO>() as u32,
            wszCatalogFile: [0u16; 260],
        };
        // SAFETY: `cat_info` is initialized with `cbStruct` set.
        if unsafe { cat_info_fn(cat_info_guard.cat_info, &mut cat_info, 0) } == 0 {
            continue;
        }

        let member_tag_wide = to_wide_null(&format_catalog_member_tag(&hash_buf));
        let mut wtc = WINTRUST_CATALOG_INFO {
            cbStruct: size_of::<WINTRUST_CATALOG_INFO>() as u32,
            dwCatalogVersion: 0,
            pcwszCatalogFilePath: cat_info.wszCatalogFile.as_ptr(),
            pcwszMemberTag: member_tag_wide.as_ptr(),
            pcwszMemberFilePath: wide_path.as_ptr(),
            hMemberFile: file_handle.as_raw(),
            pbCalculatedFileHash: hash_buf.as_mut_ptr(),
            cbCalculatedFileHash: hash_buf.len() as u32,
            pcCatalogContext: ptr::null_mut(),
            hCatAdmin: cat_admin.handle,
        };

        let mut action_id = WINTRUST_ACTION_GENERIC_VERIFY_V2;
        let mut wtd = WINTRUST_DATA {
            cbStruct: size_of::<WINTRUST_DATA>() as u32,
            pPolicyCallbackData: ptr::null_mut(),
            pSIPClientData: ptr::null_mut(),
            dwUIChoice: WTD_UI_NONE,
            fdwRevocationChecks: WTD_REVOKE_NONE,
            dwUnionChoice: WTD_CHOICE_CATALOG,
            Anonymous: WINTRUST_DATA_0 { pCatalog: &mut wtc },
            dwStateAction: WTD_STATEACTION_VERIFY,
            hWVTStateData: ptr::null_mut(),
            pwszURLReference: ptr::null_mut(),
            dwProvFlags: OFFLINE_PROV_FLAGS,
            dwUIContext: 0,
            pSignatureSettings: ptr::null_mut(),
        };

        // SAFETY: All referenced catalog/hash/path buffers outlive `WinVerifyTrust`, and
        // `OFFLINE_PROV_FLAGS` + `WTD_REVOKE_NONE` prohibit any network calls.
        let raw_status = unsafe {
            (api.win_verify_trust)(
                INVALID_HANDLE_VALUE,
                &mut action_id,
                (&mut wtd as *mut WINTRUST_DATA).cast::<c_void>(),
            )
        };

        let state_guard = WinTrustStateGuard {
            api,
            action_id,
            wtd,
        };

        let status = map_wintrust_status(raw_status);
        let signer = if status != SignatureStatus::Unsigned {
            extract_signer_cn(api, state_guard.wtd.hWVTStateData)
        } else {
            None
        };

        drop(state_guard);
        return Some((status, signer));
    }

    None
}

/// Extracts the leaf signer's subject display name (`CN`) from an open `WinVerifyTrust` state handle.
fn extract_signer_cn(api: &WinTrustApi, state_data: HANDLE) -> Option<Arc<str>> {
    if state_data.is_null() {
        return None;
    }

    // SAFETY: `state_data` is an active `hWVTStateData` handle prior to `WTD_STATEACTION_CLOSE`.
    let prov_data = unsafe { (api.prov_data_from_state_data)(state_data) };
    if prov_data.is_null() {
        return None;
    }

    // SAFETY: Queries primary signer index 0 (non-countersigner) from valid `prov_data`.
    let signer = unsafe { (api.get_prov_signer_from_chain)(prov_data, 0, FALSE, 0) };
    if signer.is_null() {
        return None;
    }

    // SAFETY: `signer` is valid while `state_data` remains open; verify chain has at least 1 cert.
    let (cs_cert_chain, pas_cert_chain) =
        unsafe { ((*signer).csCertChain, (*signer).pasCertChain) };
    if cs_cert_chain == 0 || pas_cert_chain.is_null() {
        return None;
    }

    // SAFETY: Index 0 of `pasCertChain` is the leaf signer certificate.
    let leaf_cert = unsafe { (*pas_cert_chain).pCert };
    if leaf_cert.is_null() {
        return None;
    }

    let mut name_buf = [0u16; 256];
    // SAFETY: `leaf_cert` is a valid `CERT_CONTEXT` pointer and `name_buf` is writable for 256 u16s.
    let written = unsafe {
        CertGetNameStringW(
            leaf_cert,
            CERT_NAME_SIMPLE_DISPLAY_TYPE,
            0,
            ptr::null(),
            name_buf.as_mut_ptr(),
            name_buf.len() as u32,
        )
    };
    if written <= 1 {
        return None;
    }

    let end = (written as usize).min(name_buf.len());
    decode_wide_nul_nonempty(&name_buf[..end]).map(Arc::<str>::from)
}
