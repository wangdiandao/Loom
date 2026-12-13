//! Windows native software update backend (WinHTTP + CNG SHA-256 + safe ZIP + atomic swap).
//!
//! Uses exclusively OS-native primitives (`winhttp.dll`, `bcrypt.dll`, `shell32.dll`,
//! `kernel32.dll`, `advapi32.dll`) plus `flate2` for portable ZIP deflate decompression,
//! keeping Loom free of `tokio`, `reqwest`, or bundled OpenSSL/ring stacks.

mod apply;
mod install_kind;
pub(crate) mod sha256;
mod winhttp;
mod zip_extract;

#[cfg(test)]
mod tests;

pub use apply::{
    apply_prepared_update, handle_post_update_cleanup_args, open_external_url,
    reveal_in_file_manager,
};
pub use install_kind::detect_install_kind;
pub use winhttp::{download_and_verify, fetch_manifest};
