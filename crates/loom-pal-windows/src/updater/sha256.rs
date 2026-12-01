//! Streaming Windows CNG (`bcrypt.dll`) SHA-256 hasher with RAII handle guards.

use std::fs::File;
use std::io::Read;
use std::mem::size_of;
use std::path::Path;
use std::ptr;

use loom_pal_api::PalError;
use windows_sys::Win32::Security::Cryptography::{
    BCRYPT_ALG_HANDLE, BCRYPT_HASH_HANDLE, BCRYPT_HASH_LENGTH, BCRYPT_OBJECT_LENGTH,
    BCRYPT_SHA256_ALGORITHM, BCryptCloseAlgorithmProvider, BCryptCreateHash, BCryptDestroyHash,
    BCryptFinishHash, BCryptGetProperty, BCryptHashData, BCryptOpenAlgorithmProvider,
};

/// Expected SHA-256 digest length in bytes.
const SHA256_DIGEST_LEN: usize = 32;

/// Buffer size for streaming whole-file SHA-256 verification.
const FILE_HASH_BUFFER_LEN: usize = 64 * 1024;

/// RAII owner of a Windows CNG `BCRYPT_ALG_HANDLE`.
struct OwnedAlgHandle(BCRYPT_ALG_HANDLE);

impl Drop for OwnedAlgHandle {
    fn drop(&mut self) {
        if !self.0.is_null() {
            // SAFETY: `self.0` is an exclusively owned algorithm provider opened via `BCryptOpenAlgorithmProvider`.
            unsafe {
                BCryptCloseAlgorithmProvider(self.0, 0);
            }
        }
    }
}

/// RAII owner of a Windows CNG `BCRYPT_HASH_HANDLE`.
struct OwnedHashHandle(BCRYPT_HASH_HANDLE);

impl Drop for OwnedHashHandle {
    fn drop(&mut self) {
        if !self.0.is_null() {
            // SAFETY: `self.0` is an exclusively owned hash handle created via `BCryptCreateHash`.
            unsafe {
                BCryptDestroyHash(self.0);
            }
        }
    }
}

/// Streaming Windows CNG SHA-256 hasher.
///
/// Field declaration order guarantees `hash` is destroyed via `BCryptDestroyHash` BEFORE
/// `_object_buf` is deallocated and BEFORE `_alg` is closed via `BCryptCloseAlgorithmProvider`.
pub(crate) struct CngSha256 {
    hash: OwnedHashHandle,
    _object_buf: Box<[u8]>,
    _alg: OwnedAlgHandle,
}

impl CngSha256 {
    /// Initializes a fresh streaming SHA-256 hash context using Windows CNG (`bcrypt.dll`).
    pub(crate) fn new() -> Result<Self, PalError> {
        let mut alg_raw: BCRYPT_ALG_HANDLE = ptr::null_mut();
        // SAFETY: `BCRYPT_SHA256_ALGORITHM` is a null-terminated static UTF-16 algorithm ID.
        let status = unsafe {
            BCryptOpenAlgorithmProvider(&mut alg_raw, BCRYPT_SHA256_ALGORITHM, ptr::null(), 0)
        };
        if status < 0 || alg_raw.is_null() {
            return Err(ntstatus_error(
                status,
                "BCryptOpenAlgorithmProvider(SHA256)",
            ));
        }
        let alg = OwnedAlgHandle(alg_raw);

        let object_len = query_u32_property(alg.0, BCRYPT_OBJECT_LENGTH, "BCRYPT_OBJECT_LENGTH")?;
        let hash_len = query_u32_property(alg.0, BCRYPT_HASH_LENGTH, "BCRYPT_HASH_LENGTH")?;
        if hash_len as usize != SHA256_DIGEST_LEN {
            return Err(PalError::OsError {
                code: -1,
                message: format!(
                    "unexpected CNG SHA-256 digest length: expected {SHA256_DIGEST_LEN}, got {hash_len}"
                ),
            });
        }

        let mut object_buf = vec![0u8; object_len as usize].into_boxed_slice();
        let mut hash_raw: BCRYPT_HASH_HANDLE = ptr::null_mut();
        // SAFETY: `alg.0` is valid and `object_buf` is heap-allocated with fixed address for the
        // entire lifetime of `hash_raw` (dropped after `OwnedHashHandle`).
        let status = unsafe {
            BCryptCreateHash(
                alg.0,
                &mut hash_raw,
                object_buf.as_mut_ptr(),
                object_len,
                ptr::null_mut(),
                0,
                0,
            )
        };
        if status < 0 || hash_raw.is_null() {
            return Err(ntstatus_error(status, "BCryptCreateHash(SHA256)"));
        }

        Ok(Self {
            hash: OwnedHashHandle(hash_raw),
            _object_buf: object_buf,
            _alg: alg,
        })
    }

    /// Feeds `data` into the streaming SHA-256 calculation.
    pub(crate) fn update(&mut self, data: &[u8]) -> Result<(), PalError> {
        if data.is_empty() {
            return Ok(());
        }
        for chunk in data.chunks(u32::MAX as usize) {
            // SAFETY: `self.hash.0` is a valid active CNG hash handle and `chunk` is readable
            // for `chunk.len()` bytes. CNG does not mutate the input buffer.
            let status = unsafe {
                BCryptHashData(
                    self.hash.0,
                    chunk.as_ptr().cast_mut(),
                    chunk.len() as u32,
                    0,
                )
            };
            if status < 0 {
                return Err(ntstatus_error(status, "BCryptHashData"));
            }
        }
        Ok(())
    }

    /// Finalizes the SHA-256 hash and returns the raw 32-byte digest.
    pub(crate) fn finish_bytes(self) -> Result<[u8; SHA256_DIGEST_LEN], PalError> {
        let mut digest = [0u8; SHA256_DIGEST_LEN];
        // SAFETY: `self.hash.0` is valid and `digest` has exact size `SHA256_DIGEST_LEN` (32).
        let status =
            unsafe { BCryptFinishHash(self.hash.0, digest.as_mut_ptr(), digest.len() as u32, 0) };
        if status < 0 {
            return Err(ntstatus_error(status, "BCryptFinishHash"));
        }
        Ok(digest)
    }

    /// Finalizes the SHA-256 hash and encodes it as a lowercase 64-character hexadecimal string.
    pub(crate) fn finish_hex(self) -> Result<String, PalError> {
        let digest = self.finish_bytes()?;
        Ok(encode_hex_lower(&digest))
    }

    /// Streams a file from disk through Windows CNG SHA-256 and returns the lowercase hex digest.
    pub(crate) fn hash_file(path: &Path) -> Result<String, PalError> {
        let mut file = File::open(path)?;
        let mut hasher = Self::new()?;
        let mut buf = [0u8; FILE_HASH_BUFFER_LEN];
        loop {
            let n = file.read(&mut buf)?;
            if n == 0 {
                break;
            }
            hasher.update(&buf[..n])?;
        }
        hasher.finish_hex()
    }
}

/// Returns `true` if `hex` is a syntactically valid 64-character hexadecimal SHA-256 digest.
#[inline]
pub(crate) fn is_valid_sha256_hex(hex: &str) -> bool {
    hex.len() == SHA256_DIGEST_LEN * 2 && hex.bytes().all(|b| b.is_ascii_hexdigit())
}

fn query_u32_property(
    alg: BCRYPT_ALG_HANDLE,
    property: *const u16,
    label: &str,
) -> Result<u32, PalError> {
    let mut value: u32 = 0;
    let mut written: u32 = 0;
    // SAFETY: `alg` is valid, `property` is a static null-terminated UTF-16 property name, and
    // `value` has exact size `size_of::<u32>()`.
    let status = unsafe {
        BCryptGetProperty(
            alg,
            property,
            (&mut value as *mut u32).cast::<u8>(),
            size_of::<u32>() as u32,
            &mut written,
            0,
        )
    };
    if status < 0 || written as usize != size_of::<u32>() {
        return Err(ntstatus_error(status, label));
    }
    Ok(value)
}

fn encode_hex_lower(bytes: &[u8]) -> String {
    const HEX: &[u8; 16] = b"0123456789abcdef";
    let mut out = String::with_capacity(bytes.len() * 2);
    for &byte in bytes {
        out.push(HEX[(byte >> 4) as usize] as char);
        out.push(HEX[(byte & 0x0F) as usize] as char);
    }
    out
}

fn ntstatus_error(status: i32, context: &str) -> PalError {
    PalError::OsError {
        code: status,
        message: format!("{context} failed with NTSTATUS 0x{:08X}", status as u32),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn cng_sha256_matches_standard_nist_test_vectors() {
        // Empty input vector
        let empty = CngSha256::new()
            .expect("create hasher")
            .finish_hex()
            .expect("finish empty");
        assert_eq!(
            empty,
            "e3b0c44298fc1c149afbf4c8996fb92427ae41e4649b934ca495991b7852b855"
        );

        // "abc" vector
        let mut abc = CngSha256::new().expect("create hasher");
        abc.update(b"abc").expect("update abc");
        assert_eq!(
            abc.finish_hex().expect("finish abc"),
            "ba7816bf8f01cfea414140de5dae2223b00361a396177a9cb410ff61f20015ad"
        );

        // Multi-chunk streaming vector
        let payload = b"abcdbcdecdefdefgefghfghighijhijkijkljklmklmnlmnomnopnopq";
        let mut streaming = CngSha256::new().expect("create streaming hasher");
        streaming.update(b"").expect("empty chunk");
        for chunk in payload.chunks(7) {
            streaming.update(chunk).expect("stream chunk");
        }
        assert_eq!(
            streaming.finish_hex().expect("finish streaming"),
            "248d6a61d20638b8e5c026930c3e6039a33ce45964ff2167f6ecedd419db06c1"
        );
    }

    #[test]
    fn cng_sha256_streaming_large_buffer_equals_single_shot() {
        let data: Vec<u8> = (0..131_072u32)
            .map(|i| ((i * 31 + 17) & 0xFF) as u8)
            .collect();

        let mut oneshot = CngSha256::new().expect("oneshot");
        oneshot.update(&data).expect("update oneshot");
        let expected = oneshot.finish_hex().expect("finish oneshot");

        let mut chunked = CngSha256::new().expect("chunked");
        for chunk in data.chunks(4093) {
            chunked.update(chunk).expect("update chunk");
        }
        let actual = chunked.finish_hex().expect("finish chunked");

        assert_eq!(actual, expected);
        assert!(is_valid_sha256_hex(&actual));
        assert!(!is_valid_sha256_hex("not-a-sha256"));
        assert!(!is_valid_sha256_hex(&"z".repeat(64)));
    }
}
