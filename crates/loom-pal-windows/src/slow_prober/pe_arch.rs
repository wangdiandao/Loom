//! Safe, bounded local PE header and Load Configuration `CHPEMetadataPointer` parser.
//!
//! Used exclusively to distinguish ARM64EC (`IMAGE_FILE_MACHINE_AMD64` with non-zero
//! `IMAGE_LOAD_CONFIG_DIRECTORY64::CHPEMetadataPointer`) from pure emulated x64 (and, on
//! Windows 10 ARM64 where `ProcessMachineTypeInfo` is unavailable, from native ARM64)
//! without ever loading the target binary as a module (`LoadLibrary` is strictly forbidden)
//! and without ever slurping full executables into memory.

use std::fs::File;
use std::io::{Read, Seek, SeekFrom};

use windows_sys::Win32::System::SystemInformation::IMAGE_FILE_MACHINE;

/// Minimum DOS header size (`sizeof(IMAGE_DOS_HEADER)`).
const DOS_HEADER_SIZE: usize = 0x40;
/// Offset of `e_lfanew` inside `IMAGE_DOS_HEADER`.
const DOS_E_LFANEW_OFFSET: usize = 0x3C;
/// Combined size of `PE\0\0` signature (4 bytes) and COFF `IMAGE_FILE_HEADER` (20 bytes).
const NT_FILE_HEADER_TOTAL_SIZE: usize = 24;
/// Optional header magic for 32-bit PE32 images.
const PE32_MAGIC: u16 = 0x010B;
/// Optional header magic for 64-bit PE32+ images.
const PE32_PLUS_MAGIC: u16 = 0x020B;
/// Fixed-portion size of `IMAGE_OPTIONAL_HEADER64` before `DataDirectory[0]`.
const PE32_PLUS_FIXED_OPT_HEADER_SIZE: usize = 0x70;
/// Offset of `NumberOfRvaAndSizes` inside `IMAGE_OPTIONAL_HEADER64`.
const PE32_PLUS_NUM_RVA_AND_SIZES_OFFSET: usize = 0x6C;
/// Data directory index for `IMAGE_DIRECTORY_ENTRY_LOAD_CONFIG`.
const IMAGE_DIRECTORY_ENTRY_LOAD_CONFIG: u32 = 10;
/// Byte offset of `DataDirectory[10]` inside `IMAGE_OPTIONAL_HEADER64` (`0x70 + 10 * 8`).
const PE32_PLUS_LOAD_CONFIG_DIR_OFFSET: usize = 0xC0;
/// End offset (exclusive) of `DataDirectory[10]` inside `IMAGE_OPTIONAL_HEADER64`.
const PE32_PLUS_LOAD_CONFIG_DIR_END: usize = 0xC8;
/// Size of one COFF `IMAGE_SECTION_HEADER`.
const SECTION_HEADER_SIZE: usize = 40;
/// Upper bound on COFF section count accepted by the bounded stack parser.
pub(super) const MAX_PE_SECTIONS: usize = 96;
/// Byte offset of `CHPEMetadataPointer` inside `IMAGE_LOAD_CONFIG_DIRECTORY64`.
pub(super) const CHPE_METADATA_POINTER_OFFSET: u32 = 0xC8;
/// Minimum `IMAGE_LOAD_CONFIG_DIRECTORY64::Size` required to contain `CHPEMetadataPointer`.
pub(super) const MIN_LOAD_CONFIG_SIZE_FOR_CHPE: u32 = 0xD0;

/// Architecture metadata extracted from a local PE executable header on disk.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) struct PeImageArchInfo {
    /// COFF `IMAGE_FILE_HEADER::Machine` value.
    pub(super) machine: IMAGE_FILE_MACHINE,
    /// `true` if `IMAGE_LOAD_CONFIG_DIRECTORY64::CHPEMetadataPointer` is present and non-zero.
    pub(super) has_chpe_metadata: bool,
}

/// RAII guard that temporarily disables WOW64 filesystem redirection on 32-bit builds so
/// paths like `C:\Windows\System32\...` open the true 64-bit image instead of `SysWOW64`.
#[cfg(target_pointer_width = "32")]
struct Wow64FsRedirectionGuard {
    old_value: *mut std::ffi::c_void,
    disabled: bool,
}

#[cfg(target_pointer_width = "32")]
impl Wow64FsRedirectionGuard {
    fn disable() -> Self {
        let mut old_value = std::ptr::null_mut();
        // SAFETY: `old_value` receives the opaque cookie required by `Wow64RevertWow64FsRedirection`.
        let disabled = unsafe {
            windows_sys::Win32::Storage::FileSystem::Wow64DisableWow64FsRedirection(&mut old_value)
        } != 0;
        Self {
            old_value,
            disabled,
        }
    }
}

#[cfg(target_pointer_width = "32")]
impl Drop for Wow64FsRedirectionGuard {
    fn drop(&mut self) {
        if self.disabled {
            // SAFETY: Paired with a successful `Wow64DisableWow64FsRedirection` on this thread.
            unsafe {
                windows_sys::Win32::Storage::FileSystem::Wow64RevertWow64FsRedirection(
                    self.old_value,
                );
            }
        }
    }
}

/// Opens `path` read-only without loading it as a module, disabling WOW64 filesystem
/// redirection only on 32-bit builds (64-bit targets take a direct zero-overhead fast path).
fn open_pe_file_readonly(path: &str) -> Option<File> {
    #[cfg(target_pointer_width = "32")]
    let _guard = Wow64FsRedirectionGuard::disable();

    File::open(path).ok()
}

/// Inspects a local PE executable file on disk using bounded reads only.
///
/// Callers MUST verify `path` is not a UNC or `DRIVE_REMOTE` network path before calling.
pub(super) fn inspect_pe_arch_from_path(path: &str) -> Option<PeImageArchInfo> {
    let mut file = open_pe_file_readonly(path)?;
    parse_pe_arch_info(&mut file)
}

/// Parses COFF machine type and PE32+ `IMAGE_LOAD_CONFIG_DIRECTORY64::CHPEMetadataPointer`
/// from any seekable reader using bounded stack buffers and checked arithmetic.
///
/// Returns `None` for non-PE inputs, malformed/truncated headers, oversized section tables,
/// or Load Configuration RVAs that fail section mapping.
pub(super) fn parse_pe_arch_info<R: Read + Seek>(reader: &mut R) -> Option<PeImageArchInfo> {
    let file_len = reader.seek(SeekFrom::End(0)).ok()?;
    if file_len < DOS_HEADER_SIZE as u64 {
        return None;
    }

    reader.seek(SeekFrom::Start(0)).ok()?;
    let mut dos_hdr = [0u8; DOS_HEADER_SIZE];
    reader.read_exact(&mut dos_hdr).ok()?;
    if &dos_hdr[0..2] != b"MZ" {
        return None;
    }

    let e_lfanew = u32::from_le_bytes(
        dos_hdr[DOS_E_LFANEW_OFFSET..DOS_E_LFANEW_OFFSET + 4]
            .try_into()
            .ok()?,
    );
    if e_lfanew < DOS_HEADER_SIZE as u32 || e_lfanew > i32::MAX as u32 {
        return None;
    }

    let nt_offset = u64::from(e_lfanew);
    let opt_offset = nt_offset.checked_add(NT_FILE_HEADER_TOTAL_SIZE as u64)?;
    if opt_offset > file_len {
        return None;
    }

    reader.seek(SeekFrom::Start(nt_offset)).ok()?;
    let mut nt_hdr = [0u8; NT_FILE_HEADER_TOTAL_SIZE];
    reader.read_exact(&mut nt_hdr).ok()?;
    if &nt_hdr[0..4] != b"PE\0\0" {
        return None;
    }

    let machine = u16::from_le_bytes([nt_hdr[4], nt_hdr[5]]);
    let num_sections = u16::from_le_bytes([nt_hdr[6], nt_hdr[7]]);
    let size_of_opt_header = u16::from_le_bytes([nt_hdr[20], nt_hdr[21]]);

    if usize::from(num_sections) > MAX_PE_SECTIONS || size_of_opt_header < 2 {
        return None;
    }

    let section_table_offset = opt_offset.checked_add(u64::from(size_of_opt_header))?;
    let section_table_bytes = usize::from(num_sections).checked_mul(SECTION_HEADER_SIZE)?;
    let section_table_end = section_table_offset.checked_add(section_table_bytes as u64)?;
    if section_table_end > file_len {
        return None;
    }

    // Read only up to the end of `DataDirectory[IMAGE_DIRECTORY_ENTRY_LOAD_CONFIG]`.
    let opt_read_len = usize::from(size_of_opt_header).min(PE32_PLUS_LOAD_CONFIG_DIR_END);
    let mut opt_buf = [0u8; PE32_PLUS_LOAD_CONFIG_DIR_END];
    reader.read_exact(&mut opt_buf[..opt_read_len]).ok()?;

    let magic = u16::from_le_bytes([opt_buf[0], opt_buf[1]]);
    match magic {
        PE32_MAGIC => {
            // 32-bit PE32 images never carry a 64-bit ARM64EC CHPE Load Configuration.
            return Some(PeImageArchInfo {
                machine,
                has_chpe_metadata: false,
            });
        }
        PE32_PLUS_MAGIC => {}
        _ => return None,
    }

    if usize::from(size_of_opt_header) < PE32_PLUS_FIXED_OPT_HEADER_SIZE {
        return None;
    }

    let num_rva_and_sizes = u32::from_le_bytes(
        opt_buf[PE32_PLUS_NUM_RVA_AND_SIZES_OFFSET..PE32_PLUS_NUM_RVA_AND_SIZES_OFFSET + 4]
            .try_into()
            .ok()?,
    );
    if num_rva_and_sizes <= IMAGE_DIRECTORY_ENTRY_LOAD_CONFIG
        || opt_read_len < PE32_PLUS_LOAD_CONFIG_DIR_END
    {
        return Some(PeImageArchInfo {
            machine,
            has_chpe_metadata: false,
        });
    }

    let load_config_rva = u32::from_le_bytes(
        opt_buf[PE32_PLUS_LOAD_CONFIG_DIR_OFFSET..PE32_PLUS_LOAD_CONFIG_DIR_OFFSET + 4]
            .try_into()
            .ok()?,
    );
    let load_config_dir_size = u32::from_le_bytes(
        opt_buf[PE32_PLUS_LOAD_CONFIG_DIR_OFFSET + 4..PE32_PLUS_LOAD_CONFIG_DIR_END]
            .try_into()
            .ok()?,
    );
    if load_config_rva == 0 || load_config_dir_size == 0 {
        return Some(PeImageArchInfo {
            machine,
            has_chpe_metadata: false,
        });
    }

    if num_sections == 0 {
        return None;
    }

    reader.seek(SeekFrom::Start(section_table_offset)).ok()?;
    let mut sections_buf = [0u8; MAX_PE_SECTIONS * SECTION_HEADER_SIZE];
    reader
        .read_exact(&mut sections_buf[..section_table_bytes])
        .ok()?;

    let (load_config_offset, available_in_section) =
        rva_to_file_offset(&sections_buf[..section_table_bytes], load_config_rva)?;

    if available_in_section < 4 || load_config_offset.checked_add(4)? > file_len {
        return None;
    }

    reader.seek(SeekFrom::Start(load_config_offset)).ok()?;
    let mut size_buf = [0u8; 4];
    reader.read_exact(&mut size_buf).ok()?;
    let load_config_size = u32::from_le_bytes(size_buf);

    if load_config_size < 4 {
        return None;
    }
    if load_config_size < MIN_LOAD_CONFIG_SIZE_FOR_CHPE {
        return Some(PeImageArchInfo {
            machine,
            has_chpe_metadata: false,
        });
    }

    if available_in_section < MIN_LOAD_CONFIG_SIZE_FOR_CHPE {
        return None;
    }

    let chpe_offset = load_config_offset.checked_add(u64::from(CHPE_METADATA_POINTER_OFFSET))?;
    let chpe_end = chpe_offset.checked_add(8)?;
    if chpe_end > file_len {
        return None;
    }

    reader.seek(SeekFrom::Start(chpe_offset)).ok()?;
    let mut chpe_buf = [0u8; 8];
    reader.read_exact(&mut chpe_buf).ok()?;
    let chpe_metadata_ptr = u64::from_le_bytes(chpe_buf);

    Some(PeImageArchInfo {
        machine,
        has_chpe_metadata: chpe_metadata_ptr != 0,
    })
}

/// Translates an image RVA to `(file_offset, remaining_file_backed_bytes_in_section)`.
fn rva_to_file_offset(section_table: &[u8], rva: u32) -> Option<(u64, u32)> {
    for section in section_table.as_chunks::<SECTION_HEADER_SIZE>().0 {
        let virtual_size = u32::from_le_bytes([section[8], section[9], section[10], section[11]]);
        let virtual_addr = u32::from_le_bytes([section[12], section[13], section[14], section[15]]);
        let raw_size = u32::from_le_bytes([section[16], section[17], section[18], section[19]]);
        let raw_ptr = u32::from_le_bytes([section[20], section[21], section[22], section[23]]);

        if raw_ptr == 0 || raw_size == 0 || rva < virtual_addr {
            continue;
        }

        let file_backed_span = if virtual_size != 0 {
            virtual_size.min(raw_size)
        } else {
            raw_size
        };

        let offset_in_section = rva - virtual_addr;
        if offset_in_section < file_backed_span {
            let file_offset = u64::from(raw_ptr).checked_add(u64::from(offset_in_section))?;
            let remaining = file_backed_span - offset_in_section;
            return Some((file_offset, remaining));
        }
    }
    None
}
