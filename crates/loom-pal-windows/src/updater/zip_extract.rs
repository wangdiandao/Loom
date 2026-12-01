//! Minimal, path-traversal-hardened ZIP extractor for portable Loom updates.
//!
//! Reads the End of Central Directory (EOCD) and Central Directory entries directly,
//! supports Stored (`0`) and Deflate (`8`, via `flate2`) entries, validates entry names
//! against path traversal and Windows drive prefixes, and verifies both uncompressed size
//! and IEEE CRC-32 before returning success.

use std::fs::{self, File};
use std::io::{Read, Seek, SeekFrom, Write};
use std::path::Path;

use flate2::Crc;
use flate2::read::DeflateDecoder;
use loom_pal_api::PalError;

const EOCD_SIGNATURE: u32 = 0x0605_4b50;
const CENTRAL_DIR_SIGNATURE: u32 = 0x0201_4b50;
const LOCAL_FILE_SIGNATURE: u32 = 0x0403_4b50;

const EOCD_MIN_LEN: usize = 22;
const MAX_EOCD_SEARCH_LEN: usize = EOCD_MIN_LEN + u16::MAX as usize;
const CENTRAL_DIR_HEADER_LEN: usize = 46;
const LOCAL_FILE_HEADER_LEN: usize = 30;

const METHOD_STORED: u16 = 0;
const METHOD_DEFLATE: u16 = 8;

/// Maximum permitted uncompressed output size for a single extracted executable (512 MiB).
const MAX_EXTRACTED_BYTES: u64 = 512 * 1024 * 1024;
/// Maximum permitted Central Directory table size (16 MiB).
const MAX_CENTRAL_DIR_BYTES: usize = 16 * 1024 * 1024;
/// Streaming copy buffer size (32 KiB).
const EXTRACT_BUF_LEN: usize = 32 * 1024;

#[derive(Debug, Clone)]
struct CentralDirEntry {
    name: String,
    compression_method: u16,
    crc32: u32,
    compressed_size: u64,
    uncompressed_size: u64,
    local_header_offset: u64,
}

/// Extracts `target_name` (matched case-insensitively) from `zip_path` into `dest_path`.
///
/// Validates all scanned ZIP entry names against path traversal (`..`, `\`, leading `/`,
/// drive prefixes, or NUL bytes), verifies uncompressed byte length and CRC-32, and
/// removes any partial file at `dest_path` if extraction fails.
pub(crate) fn extract_single_file_from_zip(
    zip_path: &Path,
    target_name: &str,
    dest_path: &Path,
) -> Result<(), PalError> {
    if !is_safe_zip_entry_name(target_name) {
        return Err(PalError::InvalidArgument(format!(
            "unsafe ZIP target entry name '{target_name}'"
        )));
    }

    let mut file = File::open(zip_path)?;
    let file_len = file.metadata()?.len();
    let (cd_offset, cd_size, entry_count) = locate_central_directory(&mut file, file_len)?;
    let entries = read_central_directory(&mut file, cd_offset, cd_size, entry_count)?;

    let target_entry = entries
        .iter()
        .find(|entry| entry.name.eq_ignore_ascii_case(target_name))
        .ok_or_else(|| PalError::OsError {
            code: -1,
            message: format!(
                "ZIP archive '{}' does not contain '{target_name}'",
                zip_path.display()
            ),
        })?;

    if target_entry.uncompressed_size > MAX_EXTRACTED_BYTES {
        return Err(PalError::OsError {
            code: -1,
            message: format!(
                "ZIP entry '{}' uncompressed size ({}) exceeds safety limit",
                target_entry.name, target_entry.uncompressed_size
            ),
        });
    }

    let data_offset = resolve_local_data_offset(&mut file, target_entry, cd_offset)?;
    let data_end = data_offset
        .checked_add(target_entry.compressed_size)
        .ok_or_else(|| PalError::OsError {
            code: -1,
            message: "ZIP entry compressed size overflow".into(),
        })?;
    if data_end > cd_offset {
        return Err(PalError::OsError {
            code: -1,
            message: "ZIP entry data overlaps Central Directory".into(),
        });
    }

    file.seek(SeekFrom::Start(data_offset))?;
    let limited = file.take(target_entry.compressed_size);

    let extract_res = match target_entry.compression_method {
        METHOD_STORED => {
            if target_entry.compressed_size != target_entry.uncompressed_size {
                Err(PalError::OsError {
                    code: -1,
                    message: "stored ZIP entry has mismatched compressed and uncompressed sizes"
                        .into(),
                })
            } else {
                stream_verified_to_file(
                    limited,
                    dest_path,
                    target_entry.uncompressed_size,
                    target_entry.crc32,
                )
            }
        }
        METHOD_DEFLATE => {
            let decoder = DeflateDecoder::new(limited);
            stream_verified_to_file(
                decoder,
                dest_path,
                target_entry.uncompressed_size,
                target_entry.crc32,
            )
        }
        _ => Err(PalError::Unsupported(
            "unsupported ZIP compression method (only Stored and Deflate are supported)",
        )),
    };

    if extract_res.is_err() {
        let _ = fs::remove_file(dest_path);
    }
    extract_res
}

/// Validates that a ZIP entry name has no path traversal, backslashes, leading `/`, drive prefix,
/// or control characters.
pub(crate) fn is_safe_zip_entry_name(name: &str) -> bool {
    if name.is_empty() || name.starts_with('/') || name.ends_with('/') {
        return false;
    }
    if name.contains('\\') || name.contains(':') || name.bytes().any(|b| b < 0x20 || b == 0x7F) {
        return false;
    }
    for segment in name.split('/') {
        if segment.is_empty() || segment == "." || segment == ".." {
            return false;
        }
    }
    true
}

fn locate_central_directory(
    file: &mut File,
    file_len: u64,
) -> Result<(u64, usize, usize), PalError> {
    if file_len < EOCD_MIN_LEN as u64 {
        return Err(PalError::OsError {
            code: -1,
            message: "ZIP archive is truncated (smaller than EOCD record)".into(),
        });
    }

    let search_len = (file_len as usize).min(MAX_EOCD_SEARCH_LEN);
    let search_start = file_len - search_len as u64;
    file.seek(SeekFrom::Start(search_start))?;
    let mut tail = vec![0u8; search_len];
    file.read_exact(&mut tail)?;

    for pos in (0..=tail.len() - EOCD_MIN_LEN).rev() {
        if read_u32_le(&tail, pos) != EOCD_SIGNATURE {
            continue;
        }
        let comment_len = usize::from(read_u16_le(&tail, pos + 20));
        if pos + EOCD_MIN_LEN + comment_len != tail.len() {
            continue;
        }

        let disk_number = read_u16_le(&tail, pos + 4);
        let cd_disk = read_u16_le(&tail, pos + 6);
        if disk_number != 0 || cd_disk != 0 {
            return Err(PalError::OsError {
                code: -1,
                message: "multi-disk ZIP archives are not supported".into(),
            });
        }

        let entry_count = read_u16_le(&tail, pos + 10);
        let cd_size = read_u32_le(&tail, pos + 12);
        let cd_offset = read_u32_le(&tail, pos + 16);
        if entry_count == u16::MAX || cd_size == u32::MAX || cd_offset == u32::MAX {
            return Err(PalError::OsError {
                code: -1,
                message: "ZIP64 archives are not supported".into(),
            });
        }

        let eocd_abs_offset = search_start + pos as u64;
        let cd_end = u64::from(cd_offset)
            .checked_add(u64::from(cd_size))
            .ok_or_else(|| PalError::OsError {
                code: -1,
                message: "ZIP Central Directory offset overflow".into(),
            })?;
        if cd_end > eocd_abs_offset {
            return Err(PalError::OsError {
                code: -1,
                message: "ZIP Central Directory extends past EOCD record".into(),
            });
        }
        if (cd_size as usize) > MAX_CENTRAL_DIR_BYTES {
            return Err(PalError::OsError {
                code: -1,
                message: "ZIP Central Directory exceeds safety limit".into(),
            });
        }

        return Ok((
            u64::from(cd_offset),
            cd_size as usize,
            usize::from(entry_count),
        ));
    }

    Err(PalError::OsError {
        code: -1,
        message: "invalid ZIP archive: End of Central Directory record not found".into(),
    })
}

fn read_central_directory(
    file: &mut File,
    cd_offset: u64,
    cd_size: usize,
    expected_entries: usize,
) -> Result<Vec<CentralDirEntry>, PalError> {
    file.seek(SeekFrom::Start(cd_offset))?;
    let mut cd_buf = vec![0u8; cd_size];
    file.read_exact(&mut cd_buf)?;

    let mut entries = Vec::with_capacity(expected_entries.min(1024));
    let mut cursor = 0usize;

    for _ in 0..expected_entries {
        if cursor + CENTRAL_DIR_HEADER_LEN > cd_buf.len() {
            return Err(PalError::OsError {
                code: -1,
                message: "truncated ZIP Central Directory entry".into(),
            });
        }
        if read_u32_le(&cd_buf, cursor) != CENTRAL_DIR_SIGNATURE {
            return Err(PalError::OsError {
                code: -1,
                message: "corrupt ZIP Central Directory signature".into(),
            });
        }

        let flags = read_u16_le(&cd_buf, cursor + 8);
        if (flags & 0x0001) != 0 {
            return Err(PalError::OsError {
                code: -1,
                message: "encrypted ZIP entries are not supported".into(),
            });
        }

        let compression_method = read_u16_le(&cd_buf, cursor + 10);
        let crc32 = read_u32_le(&cd_buf, cursor + 16);
        let compressed_size = u64::from(read_u32_le(&cd_buf, cursor + 20));
        let uncompressed_size = u64::from(read_u32_le(&cd_buf, cursor + 24));
        let name_len = usize::from(read_u16_le(&cd_buf, cursor + 28));
        let extra_len = usize::from(read_u16_le(&cd_buf, cursor + 30));
        let comment_len = usize::from(read_u16_le(&cd_buf, cursor + 32));
        let local_header_offset = u64::from(read_u32_le(&cd_buf, cursor + 42));

        let name_start = cursor + CENTRAL_DIR_HEADER_LEN;
        let name_end = name_start + name_len;
        let next_cursor = name_end
            .checked_add(extra_len)
            .and_then(|v| v.checked_add(comment_len))
            .ok_or_else(|| PalError::OsError {
                code: -1,
                message: "ZIP Central Directory entry length overflow".into(),
            })?;
        if next_cursor > cd_buf.len() {
            return Err(PalError::OsError {
                code: -1,
                message: "truncated ZIP Central Directory variable fields".into(),
            });
        }

        let raw_name =
            std::str::from_utf8(&cd_buf[name_start..name_end]).map_err(|_| PalError::OsError {
                code: -1,
                message: "ZIP archive contains non-UTF-8 entry filename".into(),
            })?;

        // Directory entries end with `/`; validate their stem too and reject all traversal patterns.
        let is_dir = raw_name.ends_with('/');
        let check_name = raw_name.strip_suffix('/').unwrap_or(raw_name);
        if (!is_dir || !check_name.is_empty()) && !is_safe_zip_entry_name(check_name) {
            return Err(PalError::InvalidArgument(format!(
                "ZIP archive contains unsafe entry path '{raw_name}'"
            )));
        }

        if !is_dir {
            entries.push(CentralDirEntry {
                name: raw_name.to_owned(),
                compression_method,
                crc32,
                compressed_size,
                uncompressed_size,
                local_header_offset,
            });
        }

        cursor = next_cursor;
    }

    Ok(entries)
}

fn resolve_local_data_offset(
    file: &mut File,
    entry: &CentralDirEntry,
    cd_offset: u64,
) -> Result<u64, PalError> {
    if entry
        .local_header_offset
        .saturating_add(LOCAL_FILE_HEADER_LEN as u64)
        > cd_offset
    {
        return Err(PalError::OsError {
            code: -1,
            message: "ZIP local file header offset is out of bounds".into(),
        });
    }

    file.seek(SeekFrom::Start(entry.local_header_offset))?;
    let mut header = [0u8; LOCAL_FILE_HEADER_LEN];
    file.read_exact(&mut header)?;

    if read_u32_le(&header, 0) != LOCAL_FILE_SIGNATURE {
        return Err(PalError::OsError {
            code: -1,
            message: "corrupt ZIP local file header signature".into(),
        });
    }

    let name_len = u64::from(read_u16_le(&header, 26));
    let extra_len = u64::from(read_u16_le(&header, 28));
    entry
        .local_header_offset
        .checked_add(LOCAL_FILE_HEADER_LEN as u64)
        .and_then(|v| v.checked_add(name_len))
        .and_then(|v| v.checked_add(extra_len))
        .ok_or_else(|| PalError::OsError {
            code: -1,
            message: "ZIP local file data offset overflow".into(),
        })
}

fn stream_verified_to_file<R: Read>(
    mut reader: R,
    dest_path: &Path,
    expected_size: u64,
    expected_crc32: u32,
) -> Result<(), PalError> {
    let mut out = File::create(dest_path)?;
    let mut crc = Crc::new();
    let mut buf = [0u8; EXTRACT_BUF_LEN];
    let mut total_written: u64 = 0;

    loop {
        let n = reader.read(&mut buf)?;
        if n == 0 {
            break;
        }
        total_written = total_written.saturating_add(n as u64);
        if total_written > expected_size {
            return Err(PalError::OsError {
                code: -1,
                message: format!("ZIP entry expanded beyond declared size ({expected_size} bytes)"),
            });
        }
        crc.update(&buf[..n]);
        out.write_all(&buf[..n])?;
    }

    out.flush()?;
    drop(out);

    if total_written != expected_size {
        return Err(PalError::OsError {
            code: -1,
            message: format!(
                "ZIP entry size mismatch: expected {expected_size} bytes, extracted {total_written}"
            ),
        });
    }

    let actual_crc = crc.sum();
    if actual_crc != expected_crc32 {
        return Err(PalError::OsError {
            code: -1,
            message: format!(
                "ZIP entry CRC-32 mismatch: expected 0x{expected_crc32:08x}, got 0x{actual_crc:08x}"
            ),
        });
    }

    Ok(())
}

#[inline]
fn read_u16_le(buf: &[u8], offset: usize) -> u16 {
    u16::from_le_bytes([buf[offset], buf[offset + 1]])
}

#[inline]
fn read_u32_le(buf: &[u8], offset: usize) -> u32 {
    u32::from_le_bytes([
        buf[offset],
        buf[offset + 1],
        buf[offset + 2],
        buf[offset + 3],
    ])
}

/// Builds an in-memory ZIP archive containing `(name, payload, deflate)` entries.
#[cfg(test)]
pub(crate) fn build_test_zip(entries: &[(&str, &[u8], bool)]) -> Vec<u8> {
    use flate2::Compression;
    use flate2::write::DeflateEncoder;

    let mut archive = Vec::new();
    let mut central_dir = Vec::new();

    for &(name, data, use_deflate) in entries {
        let mut crc = Crc::new();
        crc.update(data);
        let crc32 = crc.sum();

        let (method, compressed): (u16, Vec<u8>) = if use_deflate {
            let mut enc = DeflateEncoder::new(Vec::new(), Compression::default());
            enc.write_all(data).expect("deflate write");
            (METHOD_DEFLATE, enc.finish().expect("deflate finish"))
        } else {
            (METHOD_STORED, data.to_vec())
        };

        let local_offset = archive.len() as u32;
        let name_bytes = name.as_bytes();

        // Local file header (30 bytes + name)
        archive.extend_from_slice(&LOCAL_FILE_SIGNATURE.to_le_bytes());
        archive.extend_from_slice(&20u16.to_le_bytes()); // version needed
        archive.extend_from_slice(&0u16.to_le_bytes()); // flags
        archive.extend_from_slice(&method.to_le_bytes());
        archive.extend_from_slice(&0u16.to_le_bytes()); // mod time
        archive.extend_from_slice(&0u16.to_le_bytes()); // mod date
        archive.extend_from_slice(&crc32.to_le_bytes());
        archive.extend_from_slice(&(compressed.len() as u32).to_le_bytes());
        archive.extend_from_slice(&(data.len() as u32).to_le_bytes());
        archive.extend_from_slice(&(name_bytes.len() as u16).to_le_bytes());
        archive.extend_from_slice(&0u16.to_le_bytes()); // extra len
        archive.extend_from_slice(name_bytes);
        archive.extend_from_slice(&compressed);

        // Central directory header (46 bytes + name)
        central_dir.extend_from_slice(&CENTRAL_DIR_SIGNATURE.to_le_bytes());
        central_dir.extend_from_slice(&20u16.to_le_bytes()); // version made by
        central_dir.extend_from_slice(&20u16.to_le_bytes()); // version needed
        central_dir.extend_from_slice(&0u16.to_le_bytes()); // flags
        central_dir.extend_from_slice(&method.to_le_bytes());
        central_dir.extend_from_slice(&0u16.to_le_bytes()); // mod time
        central_dir.extend_from_slice(&0u16.to_le_bytes()); // mod date
        central_dir.extend_from_slice(&crc32.to_le_bytes());
        central_dir.extend_from_slice(&(compressed.len() as u32).to_le_bytes());
        central_dir.extend_from_slice(&(data.len() as u32).to_le_bytes());
        central_dir.extend_from_slice(&(name_bytes.len() as u16).to_le_bytes());
        central_dir.extend_from_slice(&0u16.to_le_bytes()); // extra len
        central_dir.extend_from_slice(&0u16.to_le_bytes()); // comment len
        central_dir.extend_from_slice(&0u16.to_le_bytes()); // disk start
        central_dir.extend_from_slice(&0u16.to_le_bytes()); // internal attrs
        central_dir.extend_from_slice(&0u32.to_le_bytes()); // external attrs
        central_dir.extend_from_slice(&local_offset.to_le_bytes());
        central_dir.extend_from_slice(name_bytes);
    }

    let cd_offset = archive.len() as u32;
    let cd_size = central_dir.len() as u32;
    archive.extend_from_slice(&central_dir);

    // End of Central Directory (22 bytes)
    archive.extend_from_slice(&EOCD_SIGNATURE.to_le_bytes());
    archive.extend_from_slice(&0u16.to_le_bytes()); // disk number
    archive.extend_from_slice(&0u16.to_le_bytes()); // cd disk
    archive.extend_from_slice(&(entries.len() as u16).to_le_bytes());
    archive.extend_from_slice(&(entries.len() as u16).to_le_bytes());
    archive.extend_from_slice(&cd_size.to_le_bytes());
    archive.extend_from_slice(&cd_offset.to_le_bytes());
    archive.extend_from_slice(&0u16.to_le_bytes()); // comment len

    archive
}

#[cfg(test)]
mod tests {
    use std::path::PathBuf;
    use std::sync::atomic::{AtomicU64, Ordering};

    use super::*;

    fn unique_temp_dir(label: &str) -> PathBuf {
        static COUNTER: AtomicU64 = AtomicU64::new(0);
        let n = COUNTER.fetch_add(1, Ordering::Relaxed);
        let dir =
            std::env::temp_dir().join(format!("loom-zip-test-{label}-{}-{n}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(&dir).expect("create temp dir");
        dir
    }

    #[test]
    fn extracts_stored_and_deflate_entries_case_insensitively() {
        let dir = unique_temp_dir("stored-deflate");

        // 1. Stored ZIP
        let stored_payload = b"MZ\x90\x00LOOM-STORED-BINARY-PAYLOAD";
        let stored_zip = dir.join("stored.zip");
        let stored_out = dir.join("stored-out.exe");
        fs::write(
            &stored_zip,
            build_test_zip(&[
                ("README.md", b"hello", false),
                ("Loom-App.EXE", stored_payload, false),
            ]),
        )
        .expect("write stored zip");

        extract_single_file_from_zip(&stored_zip, "loom-app.exe", &stored_out)
            .expect("extract stored");
        assert_eq!(fs::read(&stored_out).expect("read stored"), stored_payload);

        // 2. Deflate ZIP
        let deflate_payload = b"MZ\x90\x00LOOM-DEFLATE-BINARY-PAYLOAD-".repeat(256);
        let deflate_zip = dir.join("deflate.zip");
        let deflate_out = dir.join("deflate-out.exe");
        fs::write(
            &deflate_zip,
            build_test_zip(&[
                ("LICENSE", b"Apache-2.0", true),
                ("loom-app.exe", &deflate_payload, true),
            ]),
        )
        .expect("write deflate zip");

        extract_single_file_from_zip(&deflate_zip, "loom-app.exe", &deflate_out)
            .expect("extract deflate");
        assert_eq!(
            fs::read(&deflate_out).expect("read deflate"),
            deflate_payload
        );

        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn rejects_path_traversal_and_unsafe_entry_names() {
        let dir = unique_temp_dir("traversal");
        let bad_names = [
            "../loom-app.exe",
            "sub/../../loom-app.exe",
            r"sub\loom-app.exe",
            "/loom-app.exe",
            "C:loom-app.exe",
            "C:/loom-app.exe",
        ];

        for (idx, bad_name) in bad_names.iter().enumerate() {
            let zip_path = dir.join(format!("bad-{idx}.zip"));
            let out_path = dir.join(format!("out-{idx}.exe"));
            fs::write(&zip_path, build_test_zip(&[(bad_name, b"evil", false)]))
                .expect("write bad zip");

            let err = extract_single_file_from_zip(&zip_path, "loom-app.exe", &out_path)
                .expect_err("unsafe entry name must be rejected");
            assert!(
                matches!(err, PalError::InvalidArgument(_)),
                "expected InvalidArgument for '{bad_name}', got {err:?}"
            );
            assert!(!out_path.exists());
        }

        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn rejects_corrupt_crc32_and_cleans_up_partial_output() {
        let dir = unique_temp_dir("bad-crc");
        let mut bytes = build_test_zip(&[("loom-app.exe", b"valid-payload-bytes", false)]);
        // Corrupt the first byte of the stored file payload (right after 30-byte local header + 12-byte name).
        bytes[LOCAL_FILE_HEADER_LEN + "loom-app.exe".len()] ^= 0xFF;

        let zip_path = dir.join("corrupt.zip");
        let out_path = dir.join("corrupt.exe");
        fs::write(&zip_path, &bytes).expect("write corrupt zip");

        let err = extract_single_file_from_zip(&zip_path, "loom-app.exe", &out_path)
            .expect_err("corrupt CRC-32 must fail");
        assert!(matches!(err, PalError::OsError { .. }));
        assert!(
            !out_path.exists(),
            "partial extracted file must be removed on CRC-32 failure"
        );

        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn detects_io_errors_cleanly_for_missing_archive() {
        let missing = std::env::temp_dir().join("loom-nonexistent-archive-999999.zip");
        let dest = std::env::temp_dir().join("loom-nonexistent-out.exe");
        let err = extract_single_file_from_zip(&missing, "loom-app.exe", &dest)
            .expect_err("missing archive must fail");
        assert!(matches!(
            err,
            PalError::Io(ref io_err) if io_err.kind() == std::io::ErrorKind::NotFound
        ));
    }
}
