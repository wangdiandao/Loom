//! Reactive GPUI [`UpdateController`] entity orchestrating software update checks,
//! verified artifact downloads, cancellation, skip-version persistence, and apply handoff.

use std::path::PathBuf;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::Duration;

use crossbeam_channel::TryRecvError;
use gpui_kit::{Context, Entity, EventEmitter, Task};
use loom_pal::PalError;
use loom_types::{
    InstallKind, LanguagePreference, PreparedUpdate, SemVer, UPDATE_MANIFEST_SCHEMA_VERSION,
    UpdateDownloadProgress, UpdateInfo, UpdateManifest, UpdateState,
};
use parking_lot::Mutex;

use crate::bootstrap;
use crate::bridge::{UiCommands, UiStore};

/// Default startup delay before running the silent automatic update check.
pub(crate) const DEFAULT_STARTUP_CHECK_DELAY: Duration = Duration::from_millis(2000);

/// UI progress refresh cadence while streaming an update artifact.
const DOWNLOAD_PROGRESS_POLL_INTERVAL: Duration = Duration::from_millis(80);

/// Events emitted by [`UpdateController`] for shell dialogs, notifications, and settings views.
#[derive(Debug, Clone)]
pub(crate) enum UpdateControllerEvent {
    /// The underlying [`UpdateState`] or skipped-version state changed.
    StateChanged,
    /// A newer version should be presented in the Update Available CHANGELOG dialog.
    ShowUpdateDialog(UpdateInfo),
    /// A manual check confirmed the running version is already up to date.
    NotifyUpToDate {
        /// Latest version reported by the remote manifest.
        latest_version: String,
    },
    /// A manual check failed with a user-facing error message.
    NotifyCheckFailed {
        /// Human-readable error summary.
        message: String,
    },
}

/// Outcome of evaluating a fetched manifest payload against the running version.
enum ManifestEvaluation {
    Newer(UpdateInfo),
    UpToDate { latest_version: String },
    Error(String),
}

/// Evaluates raw `update-manifest.json` bytes against `current_version`, `install_kind`, and `language`.
fn evaluate_manifest_bytes(
    bytes: &[u8],
    current_version: &str,
    install_kind: InstallKind,
    language: LanguagePreference,
) -> ManifestEvaluation {
    let manifest: UpdateManifest = match serde_json::from_slice(bytes) {
        Ok(m) => m,
        Err(err) => {
            return ManifestEvaluation::Error(
                rust_i18n::t!("update.err_invalid_manifest", error = err.to_string()).into_owned(),
            );
        }
    };

    if manifest.schema_version != UPDATE_MANIFEST_SCHEMA_VERSION {
        return ManifestEvaluation::Error(
            rust_i18n::t!(
                "update.err_unsupported_schema",
                version = manifest.schema_version
            )
            .into_owned(),
        );
    }

    let Some(latest_ver) = SemVer::parse(&manifest.version) else {
        return ManifestEvaluation::Error(
            rust_i18n::t!(
                "update.err_invalid_version",
                version = manifest.version.as_str()
            )
            .into_owned(),
        );
    };
    let Some(current_ver) = SemVer::parse(current_version) else {
        return ManifestEvaluation::Error(
            rust_i18n::t!("update.err_invalid_version", version = current_version).into_owned(),
        );
    };

    if latest_ver > current_ver {
        let latest_str = latest_ver.to_string();
        let release_url = if manifest.release_url.trim().is_empty() {
            format!(
                "{}/releases/tag/v{latest_str}",
                loom_pal::updater::REPOSITORY_URL
            )
        } else {
            manifest.release_url.clone()
        };
        let notes = manifest.localized_notes(language).to_owned();
        let artifact = manifest.select_artifact(install_kind).cloned();
        ManifestEvaluation::Newer(UpdateInfo {
            current_version: current_ver.to_string(),
            latest_version: latest_str,
            published_at: manifest.published_at,
            release_url,
            notes,
            artifact,
            install_kind,
        })
    } else {
        ManifestEvaluation::UpToDate {
            latest_version: latest_ver.to_string(),
        }
    }
}

/// Returns `true` if two semantic version strings refer to the same release version.
fn versions_match(a: &str, b: &str) -> bool {
    match (SemVer::parse(a), SemVer::parse(b)) {
        (Some(sa), Some(sb)) => sa == sb,
        _ => a.trim().eq_ignore_ascii_case(b.trim()),
    }
}

/// Application-wide software update controller shared between [`crate::shell::AppShell`],
/// [`crate::features::SettingsView`], and the Update Available CHANGELOG dialog.
pub(crate) struct UpdateController {
    store: Entity<UiStore>,
    manifest_url: String,
    install_kind: InstallKind,
    current_version: String,
    state: UpdateState,
    startup_check_delay: Duration,
    startup_check_triggered: bool,
    auto_check_in_flight: bool,
    dialog_open: Arc<AtomicBool>,
    download_cancel: Option<Arc<AtomicBool>>,
    active_task: Option<Task<()>>,
    startup_task: Option<Task<()>>,
}

impl EventEmitter<UpdateControllerEvent> for UpdateController {}

impl UpdateController {
    /// Creates a new [`UpdateController`] configured for `manifest_url`, `install_kind`, and `current_version`.
    pub(crate) fn new(
        store: Entity<UiStore>,
        manifest_url: String,
        install_kind: InstallKind,
        current_version: String,
    ) -> Self {
        Self {
            store,
            manifest_url,
            install_kind,
            current_version,
            state: UpdateState::Idle,
            startup_check_delay: DEFAULT_STARTUP_CHECK_DELAY,
            startup_check_triggered: false,
            auto_check_in_flight: false,
            dialog_open: Arc::new(AtomicBool::new(false)),
            download_cancel: None,
            active_task: None,
            startup_task: None,
        }
    }

    /// Creates a test-configured [`UpdateController`] that never hits external hosts automatically.
    #[cfg(test)]
    pub(crate) fn new_for_test(store: Entity<UiStore>) -> Self {
        Self::new(
            store,
            "http://127.0.0.1:0/update-manifest.json".to_owned(),
            InstallKind::Portable,
            env!("CARGO_PKG_VERSION").to_owned(),
        )
        .disable_startup_check()
    }

    /// Overrides the deferred startup auto-check delay (used by debug CLI flags and tests).
    #[cfg(any(debug_assertions, test))]
    pub(crate) fn with_startup_delay(mut self, delay: Duration) -> Self {
        self.startup_check_delay = delay;
        self
    }

    /// Marks the startup auto-check as already handled (e.g., `--start-in-tray` headless boot).
    pub(crate) fn disable_startup_check(mut self) -> Self {
        self.startup_check_triggered = true;
        self
    }

    /// Returns the current [`UpdateState`].
    #[inline]
    pub(crate) fn state(&self) -> &UpdateState {
        &self.state
    }

    /// Returns the detected [`InstallKind`] of this Loom binary.
    #[inline]
    pub(crate) const fn install_kind(&self) -> InstallKind {
        self.install_kind
    }

    /// Returns the running Loom semantic version string (e.g., `"0.1.0"`).
    #[inline]
    pub(crate) fn current_version(&self) -> &str {
        &self.current_version
    }

    /// Returns `true` when an update is known to be available, downloading, verifying, ready, or applying.
    #[inline]
    pub(crate) fn has_available_update(&self) -> bool {
        matches!(
            self.state,
            UpdateState::Available(_)
                | UpdateState::Downloading { .. }
                | UpdateState::Verifying { .. }
                | UpdateState::ReadyToInstall { .. }
                | UpdateState::Applying { .. }
        )
    }

    /// Atomically claims the update dialog slot, returning `Some(flag)` if the dialog was not
    /// already open, or `None` to prevent duplicate stacked update dialogs.
    #[inline]
    pub(crate) fn try_acquire_dialog_slot(&self) -> Option<Arc<AtomicBool>> {
        self.dialog_open
            .compare_exchange(false, true, Ordering::AcqRel, Ordering::Acquire)
            .ok()
            .map(|_| Arc::clone(&self.dialog_open))
    }

    /// Schedules the one-shot deferred startup update check after first frame paint.
    ///
    /// No-ops if already triggered in this session or if `auto_check_updates` is disabled.
    pub(crate) fn schedule_startup_check_once(&mut self, cx: &mut Context<Self>) {
        if self.startup_check_triggered {
            return;
        }
        self.startup_check_triggered = true;

        if !self.store.read(cx).settings().auto_check_updates {
            return;
        }

        let delay = self.startup_check_delay;
        self.startup_task = Some(cx.spawn(async move |weak, cx| {
            if !delay.is_zero() {
                cx.background_executor().timer(delay).await;
            }
            let _ = weak.update(cx, |this, cx| {
                this.startup_task = None;
                if this.store.read(cx).settings().auto_check_updates {
                    this.check_for_updates(false, cx);
                }
            });
        }));
    }

    /// Emits [`UpdateControllerEvent::ShowUpdateDialog`] if an active [`UpdateInfo`] is available.
    pub(crate) fn request_open_dialog(&mut self, cx: &mut Context<Self>) {
        if let Some(info) = self.state.update_info().cloned() {
            cx.emit(UpdateControllerEvent::ShowUpdateDialog(info));
        }
    }

    /// Checks the configured manifest URL for a newer Loom release.
    ///
    /// - Manual checks (`manual == true`) surface `Checking` state, emit `ShowUpdateDialog` even
    ///   for previously skipped versions, and emit `NotifyUpToDate` / `NotifyCheckFailed`.
    /// - Automatic checks (`manual == false`) suppress `ShowUpdateDialog` for skipped versions and
    ///   keep network/parse failures silent in debug logs.
    pub(crate) fn check_for_updates(&mut self, manual: bool, cx: &mut Context<Self>) {
        if self.state.is_busy() {
            if manual && let Some(info) = self.state.update_info().cloned() {
                cx.emit(UpdateControllerEvent::ShowUpdateDialog(info));
            }
            return;
        }
        if !manual && (self.auto_check_in_flight || self.state != UpdateState::Idle) {
            return;
        }

        if manual {
            self.auto_check_in_flight = false;
            self.state = UpdateState::Checking;
            cx.emit(UpdateControllerEvent::StateChanged);
            cx.notify();
        } else {
            self.auto_check_in_flight = true;
        }

        let url = self.manifest_url.clone();
        let current_version = self.current_version.clone();
        let install_kind = self.install_kind;

        self.active_task = Some(cx.spawn(async move |weak, cx| {
            let fetch_result = cx
                .background_executor()
                .spawn(async move { loom_pal::updater::fetch_manifest(&url) })
                .await;

            let _ = weak.update(cx, |this, cx| {
                this.active_task = None;
                this.auto_check_in_flight = false;

                match fetch_result {
                    Ok(bytes) => {
                        let (language, skipped_version) = {
                            let s = this.store.read(cx).settings();
                            (s.language, s.skipped_update_version.clone())
                        };

                        match evaluate_manifest_bytes(
                            &bytes,
                            &current_version,
                            install_kind,
                            language,
                        ) {
                            ManifestEvaluation::Newer(info) => {
                                let is_skipped = skipped_version.as_deref().is_some_and(|skip| {
                                    versions_match(skip, &info.latest_version)
                                });
                                this.state = UpdateState::Available(info.clone());
                                cx.emit(UpdateControllerEvent::StateChanged);
                                if manual || !is_skipped {
                                    cx.emit(UpdateControllerEvent::ShowUpdateDialog(info));
                                }
                                cx.notify();
                            }
                            ManifestEvaluation::UpToDate { latest_version } => {
                                this.state = UpdateState::UpToDate {
                                    latest_version: latest_version.clone(),
                                };
                                cx.emit(UpdateControllerEvent::StateChanged);
                                if manual {
                                    cx.emit(UpdateControllerEvent::NotifyUpToDate {
                                        latest_version,
                                    });
                                }
                                cx.notify();
                            }
                            ManifestEvaluation::Error(message) => {
                                if manual {
                                    this.state = UpdateState::Error {
                                        message: message.clone(),
                                        info: None,
                                    };
                                    cx.emit(UpdateControllerEvent::StateChanged);
                                    cx.emit(UpdateControllerEvent::NotifyCheckFailed { message });
                                    cx.notify();
                                } else {
                                    tracing::debug!(
                                        error = %message,
                                        "automatic startup update manifest evaluation failed silently"
                                    );
                                }
                            }
                        }
                    }
                    Err(err) => {
                        let message = err.to_string();
                        if manual {
                            this.state = UpdateState::Error {
                                message: message.clone(),
                                info: None,
                            };
                            cx.emit(UpdateControllerEvent::StateChanged);
                            cx.emit(UpdateControllerEvent::NotifyCheckFailed { message });
                            cx.notify();
                        } else {
                            tracing::debug!(
                                error = %message,
                                "automatic startup update check failed silently"
                            );
                        }
                    }
                }
            });
        }));
    }

    /// Streams the selected update artifact into `%LOCALAPPDATA%\Loom\updates\` and verifies SHA-256.
    pub(crate) fn start_download(&mut self, info: UpdateInfo, cx: &mut Context<Self>) {
        if self.state.is_busy() {
            return;
        }

        let Some(artifact) = info.artifact.clone() else {
            if let Err(err) = loom_pal::updater::open_external_url(&info.release_url) {
                self.state = UpdateState::Error {
                    message: err.to_string(),
                    info: Some(info),
                };
                cx.emit(UpdateControllerEvent::StateChanged);
                cx.notify();
            }
            return;
        };

        let cancel = Arc::new(AtomicBool::new(false));
        self.download_cancel = Some(Arc::clone(&cancel));

        let initial_progress = UpdateDownloadProgress {
            downloaded_bytes: 0,
            total_bytes: (artifact.size > 0).then_some(artifact.size),
            speed_bytes_per_sec: 0,
        };
        self.state = UpdateState::Downloading {
            info: info.clone(),
            progress: initial_progress,
        };
        cx.emit(UpdateControllerEvent::StateChanged);
        cx.notify();

        let shared_progress = Arc::new(Mutex::new(initial_progress));
        let progress_for_worker = Arc::clone(&shared_progress);
        let cancel_for_worker = Arc::clone(&cancel);
        let artifact_for_worker = artifact.clone();
        let dest_dir = loom_config::default_updates_dir();

        let (result_tx, result_rx) = crossbeam_channel::bounded::<Result<PathBuf, PalError>>(1);
        let spawn_res = std::thread::Builder::new()
            .name("loom-update-dl".to_owned())
            .spawn(move || {
                let res = loom_pal::updater::download_and_verify(
                    &artifact_for_worker,
                    &dest_dir,
                    &cancel_for_worker,
                    |progress| {
                        *progress_for_worker.lock() = progress;
                    },
                );
                let _ = result_tx.send(res);
            });

        if let Err(err) = spawn_res {
            self.download_cancel = None;
            self.state = UpdateState::Error {
                message: err.to_string(),
                info: Some(info),
            };
            cx.emit(UpdateControllerEvent::StateChanged);
            cx.notify();
            return;
        }

        self.active_task = Some(cx.spawn(async move |weak, cx| {
            let mut last_progress = initial_progress;
            let mut entered_verifying = false;

            loop {
                match result_rx.try_recv() {
                    Ok(outcome) => {
                        let _ = weak.update(cx, |this, cx| {
                            this.active_task = None;
                            this.download_cancel = None;
                            match outcome {
                                Ok(artifact_path) => {
                                    let prepared = PreparedUpdate {
                                        version: info.latest_version.clone(),
                                        artifact_path,
                                        sha256: artifact.sha256.clone(),
                                        install_kind: info.install_kind,
                                    };
                                    this.state = UpdateState::ReadyToInstall { info, prepared };
                                }
                                Err(PalError::Cancelled) => {
                                    this.state = UpdateState::Available(info);
                                }
                                Err(err) => {
                                    if cancel.load(Ordering::Acquire) {
                                        this.state = UpdateState::Available(info);
                                    } else {
                                        this.state = UpdateState::Error {
                                            message: err.to_string(),
                                            info: Some(info),
                                        };
                                    }
                                }
                            }
                            cx.emit(UpdateControllerEvent::StateChanged);
                            cx.notify();
                        });
                        break;
                    }
                    Err(TryRecvError::Disconnected) => {
                        let _ = weak.update(cx, |this, cx| {
                            this.active_task = None;
                            this.download_cancel = None;
                            this.state = UpdateState::Error {
                                message: "Update download worker terminated unexpectedly"
                                    .to_owned(),
                                info: Some(info),
                            };
                            cx.emit(UpdateControllerEvent::StateChanged);
                            cx.notify();
                        });
                        break;
                    }
                    Err(TryRecvError::Empty) => {
                        let latest = *shared_progress.lock();
                        let reached_total = latest
                            .total_bytes
                            .is_some_and(|total| total > 0 && latest.downloaded_bytes >= total);

                        if reached_total && !entered_verifying {
                            entered_verifying = true;
                            let info_clone = info.clone();
                            let keep_going = weak
                                .update(cx, |this, cx| {
                                    this.state = UpdateState::Verifying { info: info_clone };
                                    cx.emit(UpdateControllerEvent::StateChanged);
                                    cx.notify();
                                })
                                .is_ok();
                            if !keep_going {
                                cancel.store(true, Ordering::Release);
                                break;
                            }
                        } else if !entered_verifying && latest != last_progress {
                            last_progress = latest;
                            let info_clone = info.clone();
                            let keep_going = weak
                                .update(cx, |this, cx| {
                                    this.state = UpdateState::Downloading {
                                        info: info_clone,
                                        progress: latest,
                                    };
                                    cx.emit(UpdateControllerEvent::StateChanged);
                                    cx.notify();
                                })
                                .is_ok();
                            if !keep_going {
                                cancel.store(true, Ordering::Release);
                                break;
                            }
                        }
                    }
                }

                cx.background_executor()
                    .timer(DOWNLOAD_PROGRESS_POLL_INTERVAL)
                    .await;
            }
        }));
    }

    /// Cancels an active artifact download cleanly.
    pub(crate) fn cancel_download(&mut self, cx: &mut Context<Self>) {
        if let Some(cancel) = &self.download_cancel {
            cancel.store(true, Ordering::Release);
            cx.notify();
        }
    }

    /// Applies the downloaded and SHA-256-verified update and gracefully exits Loom on success.
    pub(crate) fn apply_update(&mut self, cx: &mut Context<Self>) {
        let UpdateState::ReadyToInstall { info, prepared } = self.state.clone() else {
            return;
        };

        self.state = UpdateState::Applying { info: info.clone() };
        cx.emit(UpdateControllerEvent::StateChanged);
        cx.notify();

        self.active_task = Some(cx.spawn(async move |weak, cx| {
            let apply_res = cx
                .background_executor()
                .spawn(async move {
                    loom_pal::updater::apply_prepared_update(&prepared, Some("settings"))
                })
                .await;

            let _ = weak.update(cx, |this, cx| {
                this.active_task = None;
                match apply_res {
                    Ok(()) => {
                        bootstrap::quit_for_update(cx);
                    }
                    Err(err) => {
                        this.state = UpdateState::Error {
                            message: err.to_string(),
                            info: Some(info),
                        };
                        cx.emit(UpdateControllerEvent::StateChanged);
                        cx.notify();
                    }
                }
            });
        }));
    }

    /// Persists `version` as skipped so automatic startup checks stay silent for this release.
    pub(crate) fn skip_version(&mut self, version: String, cx: &mut Context<Self>) {
        UiCommands::set_skipped_update_version(&self.store, Some(version), cx);
        cx.emit(UpdateControllerEvent::StateChanged);
        cx.notify();
    }

    /// Injects an arbitrary [`UpdateState`] for deterministic GPUI UI integration tests.
    #[cfg(test)]
    pub(crate) fn inject_state_for_test(&mut self, state: UpdateState, cx: &mut Context<Self>) {
        self.state = state;
        cx.emit(UpdateControllerEvent::StateChanged);
        cx.notify();
    }
}

#[cfg(test)]
mod tests {
    use loom_types::{InstallKind, LanguagePreference, UPDATE_MANIFEST_SCHEMA_VERSION};

    use super::{ManifestEvaluation, evaluate_manifest_bytes, versions_match};

    #[test]
    fn evaluate_manifest_bytes_detects_newer_up_to_date_and_errors() {
        let _locale_guard = crate::i18n::locale_test_lock();

        let json = serde_json::json!({
            "schema_version": UPDATE_MANIFEST_SCHEMA_VERSION,
            "version": "0.2.0",
            "published_at": "2026-12-10",
            "release_url": "https://github.com/wangdiandao/Loom/releases/tag/v0.2.0",
            "notes": "Default notes",
            "notes_zh": "### 新增功能\n- 自动更新",
            "notes_en": "### Added\n- Auto update",
            "artifacts": {
                "windows-x64-setup": {
                    "filename": "loom-0.2.0-windows-x64-setup.exe",
                    "url": "https://example.invalid/setup.exe",
                    "sha256": "a".repeat(64),
                    "size": 1024
                },
                "windows-x64-portable": {
                    "filename": "loom-0.2.0-windows-x64-portable.zip",
                    "url": "https://example.invalid/portable.zip",
                    "sha256": "b".repeat(64),
                    "size": 2048
                }
            }
        })
        .to_string();

        match evaluate_manifest_bytes(
            json.as_bytes(),
            "0.1.0",
            InstallKind::Installed,
            LanguagePreference::ZhCn,
        ) {
            ManifestEvaluation::Newer(info) => {
                assert_eq!(info.current_version, "0.1.0");
                assert_eq!(info.latest_version, "0.2.0");
                assert_eq!(info.notes, "### 新增功能\n- 自动更新");
                assert_eq!(
                    info.artifact.as_ref().map(|a| a.filename.as_str()),
                    Some("loom-0.2.0-windows-x64-setup.exe")
                );
            }
            _ => panic!("expected newer update"),
        }

        match evaluate_manifest_bytes(
            json.as_bytes(),
            "0.2.0",
            InstallKind::Portable,
            LanguagePreference::EnUs,
        ) {
            ManifestEvaluation::UpToDate { latest_version } => {
                assert_eq!(latest_version, "0.2.0");
            }
            _ => panic!("expected up-to-date"),
        }

        let bad_schema = serde_json::json!({
            "schema_version": 99,
            "version": "0.3.0"
        })
        .to_string();
        assert!(matches!(
            evaluate_manifest_bytes(
                bad_schema.as_bytes(),
                "0.1.0",
                InstallKind::Portable,
                LanguagePreference::EnUs,
            ),
            ManifestEvaluation::Error(_)
        ));

        assert!(versions_match("v0.2.0", "0.2.0"));
        assert!(versions_match("0.2.0", "0.2.0"));
        assert!(!versions_match("0.2.0", "0.2.1"));
    }
}
