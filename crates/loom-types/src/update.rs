//! Cross-platform software update domain types, SemVer comparison, and manifest schema.

use std::cmp::Ordering;
use std::collections::BTreeMap;
use std::fmt;
use std::path::PathBuf;

use serde::{Deserialize, Serialize};

use crate::LanguagePreference;

/// Current supported `update-manifest.json` schema version.
pub const UPDATE_MANIFEST_SCHEMA_VERSION: u32 = 1;

/// Lightweight semantic version (`major.minor.patch[-prerelease]`) with SemVer 2.0.0 ordering.
///
/// Build metadata (`+...`) is ignored during precedence comparisons per SemVer 2.0.0.
#[derive(Debug, Clone, PartialEq, Eq, Hash)]
pub struct SemVer {
    /// Major version component.
    pub major: u64,
    /// Minor version component.
    pub minor: u64,
    /// Patch version component.
    pub patch: u64,
    /// Optional dot-separated pre-release identifiers (e.g., `"rc.1"`).
    pub prerelease: Option<String>,
}

impl SemVer {
    /// Parses a semantic version string, optionally prefixed with `v` or `V`.
    pub fn parse(raw: &str) -> Option<Self> {
        let trimmed = raw.trim();
        let trimmed = trimmed
            .strip_prefix('v')
            .or_else(|| trimmed.strip_prefix('V'))
            .unwrap_or(trimmed);
        if trimmed.is_empty() {
            return None;
        }

        // Ignore optional `+build` metadata.
        let without_build = trimmed.split('+').next()?;
        let (core, pre) = match without_build.split_once('-') {
            Some((c, p)) => {
                if p.is_empty() || p.split('.').any(|seg| seg.is_empty()) {
                    return None;
                }
                (c, Some(p.to_owned()))
            }
            None => (without_build, None),
        };

        let mut parts = core.split('.');
        let major = parse_numeric_ident(parts.next()?)?;
        let minor = parse_numeric_ident(parts.next()?)?;
        let patch = parse_numeric_ident(parts.next()?)?;
        if parts.next().is_some() {
            return None;
        }

        Some(Self {
            major,
            minor,
            patch,
            prerelease: pre,
        })
    }

    /// Returns `true` if `self` is a pre-release version.
    #[inline]
    pub const fn is_prerelease(&self) -> bool {
        self.prerelease.is_some()
    }
}

fn parse_numeric_ident(raw: &str) -> Option<u64> {
    if raw.is_empty() || !raw.bytes().all(|b| b.is_ascii_digit()) {
        return None;
    }
    if raw.len() > 1 && raw.starts_with('0') {
        return None;
    }
    raw.parse::<u64>().ok()
}

fn compare_prerelease(a: &str, b: &str) -> Ordering {
    let mut a_parts = a.split('.');
    let mut b_parts = b.split('.');
    loop {
        match (a_parts.next(), b_parts.next()) {
            (None, None) => return Ordering::Equal,
            (None, Some(_)) => return Ordering::Less,
            (Some(_), None) => return Ordering::Greater,
            (Some(ai), Some(bi)) => {
                if ai == bi {
                    continue;
                }
                let a_num = ai
                    .bytes()
                    .all(|c| c.is_ascii_digit())
                    .then(|| ai.parse::<u128>().ok())
                    .flatten();
                let b_num = bi
                    .bytes()
                    .all(|c| c.is_ascii_digit())
                    .then(|| bi.parse::<u128>().ok())
                    .flatten();
                let ord = match (a_num, b_num) {
                    (Some(an), Some(bn)) => an.cmp(&bn),
                    (Some(_), None) => Ordering::Less,
                    (None, Some(_)) => Ordering::Greater,
                    (None, None) => ai.cmp(bi),
                };
                if ord != Ordering::Equal {
                    return ord;
                }
            }
        }
    }
}

impl Ord for SemVer {
    fn cmp(&self, other: &Self) -> Ordering {
        self.major
            .cmp(&other.major)
            .then_with(|| self.minor.cmp(&other.minor))
            .then_with(|| self.patch.cmp(&other.patch))
            .then_with(|| match (&self.prerelease, &other.prerelease) {
                (None, None) => Ordering::Equal,
                (None, Some(_)) => Ordering::Greater,
                (Some(_), None) => Ordering::Less,
                (Some(a), Some(b)) => compare_prerelease(a, b),
            })
    }
}

impl PartialOrd for SemVer {
    fn partial_cmp(&self, other: &Self) -> Option<Ordering> {
        Some(self.cmp(other))
    }
}

impl fmt::Display for SemVer {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match &self.prerelease {
            Some(pre) => write!(f, "{}.{}.{}-{pre}", self.major, self.minor, self.patch),
            None => write!(f, "{}.{}.{}", self.major, self.minor, self.patch),
        }
    }
}

/// Detected installation footprint of the running Loom binary.
#[derive(Debug, Default, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub enum InstallKind {
    /// Installed per-machine via the official NSIS installer (`Program Files\Loom`).
    Installed,
    /// Extracted portable binary running outside a registered system installation.
    #[default]
    Portable,
    /// Local development / Cargo `target\` build (in-place overwrite disabled).
    DevBuild,
}

impl InstallKind {
    /// Returns the preferred artifact key in [`UpdateManifest::artifacts`] for Windows x64.
    #[inline]
    pub const fn windows_x64_artifact_key(self) -> &'static str {
        match self {
            Self::Installed => "windows-x64-setup",
            Self::Portable | Self::DevBuild => "windows-x64-portable",
        }
    }
}

/// Single downloadable release artifact descriptor inside [`UpdateManifest`].
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct UpdateArtifact {
    /// Canonical artifact file name (e.g., `"loom-0.2.0-windows-x64-setup.exe"`).
    pub filename: String,
    /// Direct HTTPS download URL.
    pub url: String,
    /// Expected lowercase 64-character hex SHA-256 digest.
    pub sha256: String,
    /// Expected file size in bytes.
    #[serde(default)]
    pub size: u64,
}

/// Deserialized `update-manifest.json` published alongside each GitHub Release.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct UpdateManifest {
    /// Manifest schema version (currently [`UPDATE_MANIFEST_SCHEMA_VERSION`] = `1`).
    #[serde(default = "default_manifest_schema_version")]
    pub schema_version: u32,
    /// Semantic version string without leading `'v'` (e.g., `"0.2.0"`).
    pub version: String,
    /// ISO-8601 publication timestamp or release date (e.g., `"2026-12-10"`).
    #[serde(default)]
    pub published_at: String,
    /// Human-browsable GitHub Release URL.
    #[serde(default)]
    pub release_url: String,
    /// Default Markdown changelog notes.
    #[serde(default)]
    pub notes: String,
    /// Optional English Markdown changelog notes.
    #[serde(default)]
    pub notes_en: Option<String>,
    /// Optional Simplified Chinese Markdown changelog notes.
    #[serde(default)]
    pub notes_zh: Option<String>,
    /// Map of target artifact keys (e.g., `"windows-x64-setup"`, `"windows-x64-portable"`).
    #[serde(default)]
    pub artifacts: BTreeMap<String, UpdateArtifact>,
}

const fn default_manifest_schema_version() -> u32 {
    UPDATE_MANIFEST_SCHEMA_VERSION
}

impl UpdateManifest {
    /// Selects the most appropriate localized changelog notes for `language`.
    pub fn localized_notes(&self, language: LanguagePreference) -> &str {
        let preferred = match language {
            LanguagePreference::ZhCn => self.notes_zh.as_deref(),
            LanguagePreference::EnUs => self.notes_en.as_deref(),
        };
        if let Some(text) = preferred
            && !text.trim().is_empty()
        {
            return text;
        }
        if !self.notes.trim().is_empty() {
            return &self.notes;
        }
        self.notes_en
            .as_deref()
            .or(self.notes_zh.as_deref())
            .unwrap_or("")
    }

    /// Selects the artifact matching `install_kind` for the current platform architecture.
    pub fn select_artifact(&self, install_kind: InstallKind) -> Option<&UpdateArtifact> {
        let primary = install_kind.windows_x64_artifact_key();
        self.artifacts
            .get(primary)
            .or_else(|| self.artifacts.get("windows-x64-setup"))
            .or_else(|| self.artifacts.get("windows-x64-portable"))
    }
}

/// Verified metadata describing an available update newer than the running Loom build.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct UpdateInfo {
    /// Currently running Loom semantic version (e.g., `"0.1.0"`).
    pub current_version: String,
    /// Latest available Loom semantic version (e.g., `"0.2.0"`).
    pub latest_version: String,
    /// Release date or timestamp string.
    pub published_at: String,
    /// Browser URL for the GitHub Release page.
    pub release_url: String,
    /// Changelog notes (Markdown text) to render inside the update dialog.
    pub notes: String,
    /// Selected downloadable artifact for the detected [`InstallKind`], if published.
    pub artifact: Option<UpdateArtifact>,
    /// Detected local installation footprint.
    pub install_kind: InstallKind,
}

/// Live streaming download progress snapshot emitted while fetching an update artifact.
#[derive(Debug, Default, Clone, Copy, PartialEq, Eq)]
pub struct UpdateDownloadProgress {
    /// Bytes written to disk so far.
    pub downloaded_bytes: u64,
    /// Expected total bytes from manifest or `Content-Length`, if known.
    pub total_bytes: Option<u64>,
    /// Smoothed download throughput in bytes per second.
    pub speed_bytes_per_sec: u64,
}

impl UpdateDownloadProgress {
    /// Returns completion percentage clamped to `0.0..=100.0`, or `None` when total size is unknown.
    #[inline]
    pub fn percent(&self) -> Option<f32> {
        let total = self.total_bytes.filter(|&t| t > 0)?;
        let pct = (self.downloaded_bytes as f64 / total as f64) * 100.0;
        Some((pct as f32).clamp(0.0, 100.0))
    }
}

/// Downloaded and SHA-256-verified update payload ready to apply.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PreparedUpdate {
    /// Target Loom version string (e.g., `"0.2.0"`).
    pub version: String,
    /// Verified local file path inside `%LOCALAPPDATA%\Loom\updates\`.
    pub artifact_path: PathBuf,
    /// Verified lowercase hex SHA-256 digest.
    pub sha256: String,
    /// Local installation footprint governing how the update is applied.
    pub install_kind: InstallKind,
}

/// High-level update lifecycle state shared between the update controller and UI views.
#[derive(Debug, Default, Clone, PartialEq, Eq)]
pub enum UpdateState {
    /// No check has run in this session yet.
    #[default]
    Idle,
    /// Querying the remote release manifest in the background.
    Checking,
    /// Running version is equal to or newer than the latest published release.
    UpToDate {
        /// Latest version reported by the manifest.
        latest_version: String,
    },
    /// A newer version is available and ready to review or download.
    Available(UpdateInfo),
    /// Actively streaming the selected artifact to disk.
    Downloading {
        /// Target update metadata.
        info: UpdateInfo,
        /// Latest download progress metrics.
        progress: UpdateDownloadProgress,
    },
    /// Download finished; computing and validating SHA-256 integrity.
    Verifying {
        /// Target update metadata.
        info: UpdateInfo,
    },
    /// Artifact downloaded and verified; waiting for user confirmation to install & restart.
    ReadyToInstall {
        /// Target update metadata.
        info: UpdateInfo,
        /// Verified local payload.
        prepared: PreparedUpdate,
    },
    /// Handing off to the installer or atomic portable swap and exiting gracefully.
    Applying {
        /// Target update metadata.
        info: UpdateInfo,
    },
    /// Checking, downloading, verifying, or applying failed with a human-readable message.
    Error {
        /// Localized or diagnostic error summary.
        message: String,
        /// Optional update metadata preserved so the user can retry download/install directly.
        info: Option<UpdateInfo>,
    },
}

impl UpdateState {
    /// Returns the associated [`UpdateInfo`] if the state represents an active update flow.
    pub fn update_info(&self) -> Option<&UpdateInfo> {
        match self {
            Self::Available(info)
            | Self::Downloading { info, .. }
            | Self::Verifying { info }
            | Self::ReadyToInstall { info, .. }
            | Self::Applying { info } => Some(info),
            Self::Error { info, .. } => info.as_ref(),
            Self::Idle | Self::Checking | Self::UpToDate { .. } => None,
        }
    }

    /// Returns `true` when an update check or transfer is actively running.
    #[inline]
    pub const fn is_busy(&self) -> bool {
        matches!(
            self,
            Self::Checking
                | Self::Downloading { .. }
                | Self::Verifying { .. }
                | Self::Applying { .. }
        )
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn semver_parsing_and_ordering_follow_semver_2() {
        let v010 = SemVer::parse("0.1.0").expect("0.1.0");
        let v010_v = SemVer::parse("v0.1.0").expect("v0.1.0");
        let v011 = SemVer::parse("0.1.1").expect("0.1.1");
        let v020_rc1 = SemVer::parse("0.2.0-rc.1").expect("0.2.0-rc.1");
        let v020_rc2 = SemVer::parse("0.2.0-rc.2").expect("0.2.0-rc.2");
        let v020_rc10 = SemVer::parse("0.2.0-rc.10").expect("0.2.0-rc.10");
        let v020 = SemVer::parse("0.2.0").expect("0.2.0");
        let v020_meta = SemVer::parse("0.2.0+build.42").expect("0.2.0+build.42");

        assert_eq!(v010, v010_v);
        assert_eq!(v020, v020_meta);
        assert!(v010 < v011);
        assert!(v011 < v020_rc1);
        assert!(v020_rc1 < v020_rc2);
        assert!(v020_rc2 < v020_rc10);
        assert!(v020_rc10 < v020);
        assert!(v020_rc1.is_prerelease());
        assert!(!v020.is_prerelease());
        assert_eq!(v020_rc1.to_string(), "0.2.0-rc.1");

        assert_eq!(SemVer::parse(""), None);
        assert_eq!(SemVer::parse("01.0.0"), None);
        assert_eq!(SemVer::parse("1.2"), None);
        assert_eq!(SemVer::parse("1.2.3.4"), None);
        assert_eq!(SemVer::parse("1.2.3-"), None);
    }

    #[test]
    fn manifest_selects_localized_notes_and_install_kind_artifact() {
        let mut artifacts = BTreeMap::new();
        artifacts.insert(
            "windows-x64-setup".to_owned(),
            UpdateArtifact {
                filename: "loom-0.2.0-windows-x64-setup.exe".to_owned(),
                url: "https://github.com/wangdiandao/Loom/releases/download/v0.2.0/loom-0.2.0-windows-x64-setup.exe".to_owned(),
                sha256: "a".repeat(64),
                size: 1000,
            },
        );
        artifacts.insert(
            "windows-x64-portable".to_owned(),
            UpdateArtifact {
                filename: "loom-0.2.0-windows-x64-portable.zip".to_owned(),
                url: "https://github.com/wangdiandao/Loom/releases/download/v0.2.0/loom-0.2.0-windows-x64-portable.zip".to_owned(),
                sha256: "b".repeat(64),
                size: 900,
            },
        );

        let manifest = UpdateManifest {
            schema_version: 1,
            version: "0.2.0".to_owned(),
            published_at: "2026-12-10".to_owned(),
            release_url: "https://github.com/wangdiandao/Loom/releases/tag/v0.2.0".to_owned(),
            notes: "Default notes".to_owned(),
            notes_en: Some("English notes".to_owned()),
            notes_zh: Some("中文更新日志".to_owned()),
            artifacts,
        };

        assert_eq!(
            manifest.localized_notes(LanguagePreference::ZhCn),
            "中文更新日志"
        );
        assert_eq!(
            manifest.localized_notes(LanguagePreference::EnUs),
            "English notes"
        );
        assert_eq!(
            manifest
                .select_artifact(InstallKind::Installed)
                .expect("installed artifact")
                .filename,
            "loom-0.2.0-windows-x64-setup.exe"
        );
        assert_eq!(
            manifest
                .select_artifact(InstallKind::Portable)
                .expect("portable artifact")
                .filename,
            "loom-0.2.0-windows-x64-portable.zip"
        );
    }

    #[test]
    fn progress_percent_clamps_cleanly() {
        assert_eq!(UpdateDownloadProgress::default().percent(), None);
        let half = UpdateDownloadProgress {
            downloaded_bytes: 500,
            total_bytes: Some(1000),
            speed_bytes_per_sec: 100,
        };
        assert_eq!(half.percent(), Some(50.0));
        let over = UpdateDownloadProgress {
            downloaded_bytes: 1500,
            total_bytes: Some(1000),
            speed_bytes_per_sec: 100,
        };
        assert_eq!(over.percent(), Some(100.0));
    }
}
