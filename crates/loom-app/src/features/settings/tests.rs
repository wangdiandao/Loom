//! Unit and GPUI integration tests for the Settings vertical feature slice.

use std::sync::Arc;

use gpui_kit::component::{ActiveTheme as _, WindowExt as _};
use gpui_kit::{AppContext as _, TestAppContext, VisualTestContext};
use loom_config::{AppSettings, ConfigStore};
use loom_engine::EngineCoordinator;
use loom_pal::{NativeBackend, PlatformBackend};
use loom_types::{
    AccentColorPreference, AdminStartupStatus, BackgroundPerfSampling, InstallKind,
    LaunchAtStartupStatus, PerformanceChartMode, PreparedUpdate, TaskManagerReplacementState,
    TaskManagerReplacementStatus, ThemePreference, UpdateDownloadProgress, UpdateInfo, UpdateState,
};
use loom_ui_kit::hsla_to_rgb_u8;

use crate::bridge::{UiCommands, UiStore, UpdateController};

use super::SettingsView;
use super::options::{
    AdminStartupPresentation, LaunchAtStartupPresentation, StatusTone,
    TaskMgrReplacementPresentation, parse_custom_accent_hex,
};

#[test]
fn custom_accent_hex_validation_accepts_valid_and_rejects_malformed() {
    assert_eq!(
        parse_custom_accent_hex("#8764B8"),
        Some(AccentColorPreference::custom(0x87, 0x64, 0xB8))
    );
    assert_eq!(
        parse_custom_accent_hex("  0078d4 "),
        Some(AccentColorPreference::custom(0x00, 0x78, 0xD4))
    );
    assert_eq!(
        parse_custom_accent_hex("#0af"),
        Some(AccentColorPreference::custom(0x00, 0xAA, 0xFF))
    );
    assert_eq!(parse_custom_accent_hex(""), None);
    assert_eq!(parse_custom_accent_hex("#GGGGGG"), None);
    assert_eq!(parse_custom_accent_hex("#12345"), None);
    assert_eq!(parse_custom_accent_hex("not-a-color"), None);
}

#[test]
fn admin_startup_and_taskmgr_presentations_handle_all_status_variants() {
    let _locale_guard = crate::i18n::locale_test_lock();
    // Launch at startup presentation variants: loading, disabled, ready, system-disabled, repair, busy.
    let auto_loading = LaunchAtStartupPresentation::from_status(None, false);
    assert!(!auto_loading.checked);
    assert!(!auto_loading.needs_repair);
    assert!(auto_loading.switch_disabled);
    assert!(auto_loading.description.is_none());
    assert!(auto_loading.badge_label.is_none());

    let auto_ready = LaunchAtStartupPresentation::from_status(
        Some(&LaunchAtStartupStatus {
            supported: true,
            enabled: true,
            ready: true,
            disabled_by_system: false,
            error: None,
        }),
        false,
    );
    assert!(auto_ready.checked);
    assert!(!auto_ready.needs_repair);
    assert!(!auto_ready.switch_disabled);
    assert!(auto_ready.description.is_none());
    assert_eq!(auto_ready.tone, StatusTone::Muted);
    assert!(auto_ready.badge_label.is_none());

    let auto_sys_disabled = LaunchAtStartupPresentation::from_status(
        Some(&LaunchAtStartupStatus {
            supported: true,
            enabled: false,
            ready: false,
            disabled_by_system: true,
            error: None,
        }),
        false,
    );
    assert!(!auto_sys_disabled.checked);
    assert!(!auto_sys_disabled.needs_repair);
    assert!(!auto_sys_disabled.switch_disabled);
    assert_eq!(
        auto_sys_disabled.description.as_deref(),
        Some(crate::i18n::tr("settings.launch_at_startup_system_disabled_desc").as_str())
    );

    let auto_repair = LaunchAtStartupPresentation::from_status(
        Some(&LaunchAtStartupStatus {
            supported: true,
            enabled: true,
            ready: false,
            disabled_by_system: false,
            error: None,
        }),
        false,
    );
    assert!(auto_repair.checked);
    assert!(auto_repair.needs_repair);
    assert!(!auto_repair.switch_disabled);
    assert_eq!(auto_repair.tone, StatusTone::Warning);
    assert!(auto_repair.badge_label.is_some());

    let auto_busy = LaunchAtStartupPresentation::from_status(
        Some(&LaunchAtStartupStatus {
            supported: true,
            enabled: true,
            ready: true,
            disabled_by_system: false,
            error: None,
        }),
        true,
    );
    assert!(auto_busy.switch_disabled);

    // Loading (None) disables switches cleanly with no spurious badges.
    let admin_loading = AdminStartupPresentation::from_status(None, false);
    assert!(!admin_loading.checked);
    assert!(admin_loading.switch_disabled);
    assert!(admin_loading.description.is_none());
    assert!(admin_loading.badge_label.is_none());

    // Admin startup enabled but broken scheduled task -> warning + repair CTA.
    let admin_repair = AdminStartupPresentation::from_status(
        Some(&AdminStartupStatus {
            supported: true,
            eligible: true,
            elevated: false,
            enabled: true,
            ready: false,
            unprotected_path: false,
            can_drop_elevation: false,
            error: None,
        }),
        false,
    );
    assert!(admin_repair.checked);
    assert!(admin_repair.needs_repair);
    assert!(!admin_repair.switch_disabled);
    assert_eq!(admin_repair.tone, StatusTone::Warning);
    assert!(admin_repair.badge_label.is_some());

    // IFEO conflict -> danger badge & detail message, switch disabled.
    let tm_conflict = TaskMgrReplacementPresentation::from_status(
        Some(&TaskManagerReplacementStatus {
            state: TaskManagerReplacementState::Conflict,
            can_enable: false,
            can_restore: false,
            unprotected_path: false,
            conflict_detail: Some("ProcessHacker.exe".to_owned()),
            recovery_path: None,
        }),
        false,
    );
    assert!(!tm_conflict.checked);
    assert!(tm_conflict.switch_disabled);
    assert!(!tm_conflict.show_restore);
    assert_eq!(tm_conflict.tone, StatusTone::Danger);
    assert!(
        tm_conflict
            .description
            .as_deref()
            .is_some_and(|d| d.contains("ProcessHacker.exe"))
    );

    // IFEO revoked with restore capability -> warning badge & restore CTA.
    let tm_revoked = TaskMgrReplacementPresentation::from_status(
        Some(&TaskManagerReplacementStatus {
            state: TaskManagerReplacementState::Revoked,
            can_enable: true,
            can_restore: true,
            unprotected_path: false,
            conflict_detail: None,
            recovery_path: None,
        }),
        false,
    );
    assert!(tm_revoked.show_restore);
    assert_eq!(tm_revoked.tone, StatusTone::Warning);
    assert!(tm_revoked.badge_label.is_some());

    // Unprotected install path keeps switches interactive without inline warning copy;
    // clicking to enable shows the protected-directory dialog instead.
    let admin_unprotected = AdminStartupPresentation::from_status(
        Some(&AdminStartupStatus {
            supported: true,
            eligible: true,
            elevated: false,
            enabled: false,
            ready: false,
            unprotected_path: true,
            can_drop_elevation: false,
            error: None,
        }),
        false,
    );
    assert!(!admin_unprotected.checked);
    assert!(!admin_unprotected.switch_disabled);
    assert!(admin_unprotected.description.is_none());

    let tm_unprotected = TaskMgrReplacementPresentation::from_status(
        Some(&TaskManagerReplacementStatus {
            state: TaskManagerReplacementState::Disabled,
            can_enable: false,
            can_restore: false,
            unprotected_path: true,
            conflict_detail: None,
            recovery_path: None,
        }),
        false,
    );
    assert!(!tm_unprotected.checked);
    assert!(!tm_unprotected.switch_disabled);
    assert!(tm_unprotected.description.is_none());
}

#[gpui_kit::test]
fn settings_view_diagnostic_toggles_persist_and_reload_cleanly(cx: &mut TestAppContext) {
    cx.update(gpui_kit::init);

    let dir = tempfile::tempdir().expect("create temp config dir");
    let config_path = dir.path().join("settings.toml");
    let config_store = ConfigStore::new(config_path.clone());
    let settings = AppSettings::default();
    assert!(settings.webview2_host_grouping);
    assert!(settings.show_leak_warnings);
    assert!(!settings.hide_windows_system_processes);

    let backend = NativeBackend::initialize().expect("initialize native backend");
    let coordinator =
        Arc::new(EngineCoordinator::new(backend, settings.clone()).expect("start coordinator"));
    let store = cx.new(|cx| UiStore::new(coordinator.clone(), config_store, settings, cx));
    let updater = cx.new(|_| UpdateController::new_for_test(store.clone()));

    let mut settings_view_handle = None;
    let window = cx.update(|cx| {
        cx.open_window(Default::default(), |window, cx| {
            let view = cx.new(|cx| SettingsView::new(store.clone(), updater.clone(), window, cx));
            settings_view_handle = Some(view.clone());
            cx.new(|cx| gpui_kit::base::Root::new(view, window, cx))
        })
        .expect("open settings test window")
    });
    let settings_view = settings_view_handle.expect("SettingsView constructed");

    let mut vcx = VisualTestContext::from_window(window.into(), cx);
    vcx.update(|window, cx| window.draw(cx).clear(cx));

    // Flip all 3 additive v1 toggles via SettingsView.
    vcx.update(|_window, cx| {
        settings_view.update(cx, |view, cx| {
            view.set_webview2_host_grouping(false, cx);
            view.set_show_leak_warnings(false, cx);
            view.set_hide_system_processes(true, cx);
        });
    });

    // Verify in-memory UiStore state updated immediately.
    vcx.update(|_window, cx| {
        let s = store.read(cx).settings();
        assert!(!s.webview2_host_grouping);
        assert!(!s.show_leak_warnings);
        assert!(s.hide_windows_system_processes);
    });

    // Verify persisted settings.toml reloads identically.
    let reloaded = ConfigStore::new(config_path)
        .load()
        .expect("reload persisted settings.toml");
    assert!(!reloaded.webview2_host_grouping);
    assert!(!reloaded.show_leak_warnings);
    assert!(reloaded.hide_windows_system_processes);

    // On platforms advertising TASK_MANAGER_REPLACEMENT / ADMIN_STARTUP / LAUNCH_AT_STARTUP (Windows),
    // SettingsView must query read-only status asynchronously on mount without panicking.
    let caps = NativeBackend::CAPABILITIES;
    if caps.contains(loom_types::CapabilityFlags::TASK_MANAGER_REPLACEMENT)
        || caps.contains(loom_types::CapabilityFlags::ADMIN_STARTUP)
        || caps.contains(loom_types::CapabilityFlags::LAUNCH_AT_STARTUP)
    {
        let deadline = std::time::Instant::now() + std::time::Duration::from_secs(3);
        while std::time::Instant::now() < deadline {
            vcx.run_until_parked();
            let ready = vcx.update(|_, cx| {
                let v = settings_view.read(cx);
                (!caps.contains(loom_types::CapabilityFlags::TASK_MANAGER_REPLACEMENT)
                    || v.taskmgr_status.is_some())
                    && (!caps.contains(loom_types::CapabilityFlags::ADMIN_STARTUP)
                        || v.admin_status.is_some())
                    && (!caps.contains(loom_types::CapabilityFlags::LAUNCH_AT_STARTUP)
                        || v.autostart_status.is_some())
            });
            if ready {
                break;
            }
            std::thread::sleep(std::time::Duration::from_millis(10));
        }
        if caps.contains(loom_types::CapabilityFlags::LAUNCH_AT_STARTUP) {
            let status = vcx.update(|_, cx| settings_view.read(cx).autostart_status.clone());
            assert!(
                status.is_some(),
                "SettingsView should resolve read-only LaunchAtStartupStatus on mount"
            );
        }
        if caps.contains(loom_types::CapabilityFlags::TASK_MANAGER_REPLACEMENT) {
            let status = vcx.update(|_, cx| settings_view.read(cx).taskmgr_status.clone());
            assert!(
                status.is_some(),
                "SettingsView should resolve read-only TaskManagerReplacementStatus on mount"
            );
        }
        if caps.contains(loom_types::CapabilityFlags::ADMIN_STARTUP) {
            let status = vcx.update(|_, cx| settings_view.read(cx).admin_status.clone());
            assert!(
                status.is_some(),
                "SettingsView should resolve read-only AdminStartupStatus on mount"
            );
        }
        vcx.update(|window, cx| window.draw(cx).clear(cx));
    }

    drop(settings_view);
    vcx.update(|window, _| window.remove_window());
    vcx.run_until_parked();
    coordinator.shutdown();
}

#[gpui_kit::test]
fn settings_view_accent_color_defaults_to_system_switches_live_and_persists(
    cx: &mut TestAppContext,
) {
    cx.update(gpui_kit::init);

    let dir = tempfile::tempdir().expect("create temp accent config dir");
    let config_path = dir.path().join("settings.toml");
    let config_store = ConfigStore::new(config_path.clone());
    let settings = AppSettings {
        theme: ThemePreference::Light,
        ..AppSettings::default()
    };
    assert_eq!(settings.accent_color, AccentColorPreference::System);

    let backend = NativeBackend::initialize().expect("initialize native backend");
    let coordinator =
        Arc::new(EngineCoordinator::new(backend, settings.clone()).expect("start coordinator"));
    let store = cx.new(|cx| UiStore::new(coordinator.clone(), config_store, settings, cx));
    let updater = cx.new(|_| UpdateController::new_for_test(store.clone()));

    let mut settings_view_handle = None;
    let window = cx.update(|cx| {
        cx.open_window(Default::default(), |window, cx| {
            crate::bridge::apply_theme(
                ThemePreference::Light,
                AccentColorPreference::System,
                Some(window),
                cx,
            );
            let view = cx.new(|cx| SettingsView::new(store.clone(), updater.clone(), window, cx));
            settings_view_handle = Some(view.clone());
            cx.new(|cx| gpui_kit::base::Root::new(view, window, cx))
        })
        .expect("open accent settings test window")
    });
    let settings_view = settings_view_handle.expect("SettingsView constructed");

    let mut vcx = VisualTestContext::from_window(window.into(), cx);
    vcx.update(|window, cx| window.draw(cx).clear(cx));

    // Reject malformed hex strings without mutating active preference.
    vcx.update(|window, cx| {
        settings_view.update(cx, |view, cx| {
            assert!(!view.apply_custom_accent_hex("not-hex", window, cx));
        });
        assert_eq!(
            store.read(cx).settings().accent_color,
            AccentColorPreference::System
        );
    });

    // Choose a custom violet accent color (#8764B8) and verify live theme + persistence.
    let violet = AccentColorPreference::custom(0x87, 0x64, 0xB8);
    vcx.update(|window, cx| {
        settings_view.update(cx, |view, cx| {
            assert!(view.apply_custom_accent_hex("#8764B8", window, cx));
        });
    });
    vcx.update(|window, cx| {
        window.draw(cx).clear(cx);
        assert_eq!(store.read(cx).settings().accent_color, violet);
        let picker_rgb = settings_view
            .read(cx)
            .accent_color_picker
            .read(cx)
            .value()
            .map(hsla_to_rgb_u8);
        assert_eq!(picker_rgb, Some((0x87, 0x64, 0xB8)));
        // Active GPUI theme primary must adopt the violet hue (~265 deg).
        let primary_h_deg = cx.theme().primary.h * 360.0;
        assert!(
            (primary_h_deg - 265.0).abs() < 5.0,
            "expected violet primary hue near 265 deg, got {primary_h_deg:.1}"
        );
    });

    let reloaded_custom = ConfigStore::new(config_path.clone())
        .load()
        .expect("reload custom accent settings.toml");
    assert_eq!(reloaded_custom.accent_color, violet);

    // Toggle back to Follow System and verify persistence + remember last custom on re-disable.
    vcx.update(|window, cx| {
        settings_view.update(cx, |view, cx| {
            view.set_follow_system_accent(true, window, cx);
        });
    });
    vcx.update(|window, cx| {
        window.draw(cx).clear(cx);
        assert_eq!(
            store.read(cx).settings().accent_color,
            AccentColorPreference::System
        );
    });
    let reloaded_sys = ConfigStore::new(config_path)
        .load()
        .expect("reload system accent settings.toml");
    assert_eq!(reloaded_sys.accent_color, AccentColorPreference::System);

    vcx.update(|window, cx| {
        settings_view.update(cx, |view, cx| {
            view.set_follow_system_accent(false, window, cx);
        });
        assert_eq!(store.read(cx).settings().accent_color, violet);
    });

    drop(settings_view);
    vcx.update(|window, _| window.remove_window());
    vcx.run_until_parked();
    coordinator.shutdown();
}

#[gpui_kit::test]
fn settings_protected_dir_click_opens_dialog_and_chart_mode_persists(cx: &mut TestAppContext) {
    cx.update(gpui_kit::init);

    let dir = tempfile::tempdir().expect("create temp settings dir");
    let config_path = dir.path().join("settings.toml");
    let config_store = ConfigStore::new(config_path.clone());
    let settings = AppSettings::default();
    assert_eq!(
        settings.performance_chart_mode,
        PerformanceChartMode::Classic
    );

    let backend = NativeBackend::initialize().expect("initialize native backend");
    let coordinator =
        Arc::new(EngineCoordinator::new(backend, settings.clone()).expect("start coordinator"));
    let store = cx.new(|cx| UiStore::new(coordinator.clone(), config_store, settings, cx));
    let updater = cx.new(|_| UpdateController::new_for_test(store.clone()));

    let mut settings_view_handle = None;
    let window = cx.update(|cx| {
        cx.open_window(Default::default(), |window, cx| {
            let view = cx.new(|cx| SettingsView::new(store.clone(), updater.clone(), window, cx));
            settings_view_handle = Some(view.clone());
            cx.new(|cx| gpui_kit::base::Root::new(view, window, cx))
        })
        .expect("open protected-dir settings test window")
    });
    let settings_view = settings_view_handle.expect("SettingsView constructed");

    let mut vcx = VisualTestContext::from_window(window.into(), cx);
    vcx.update(|window, cx| window.draw(cx).clear(cx));

    // Clicking either privileged switch ON when running from an unprotected path opens a dialog,
    // does not enter busy state, and keeps the switch OFF.
    vcx.update(|window, cx| {
        settings_view.update(cx, |view, cx| {
            view.admin_status = Some(AdminStartupStatus {
                supported: true,
                eligible: true,
                elevated: false,
                enabled: false,
                ready: false,
                unprotected_path: true,
                can_drop_elevation: false,
                error: None,
            });
            view.taskmgr_status = Some(TaskManagerReplacementStatus {
                state: TaskManagerReplacementState::Disabled,
                can_enable: false,
                can_restore: false,
                unprotected_path: true,
                conflict_detail: None,
                recovery_path: None,
            });

            view.set_admin_startup(true, window, cx);
            assert!(!view.admin_busy);
            assert!(!view.admin_status.as_ref().unwrap().enabled);
        });
        assert!(window.has_active_dialog(cx));
        window.close_dialog(cx);
        assert!(!window.has_active_dialog(cx));

        settings_view.update(cx, |view, cx| {
            view.set_task_manager_replacement(true, window, cx);
            assert!(!view.taskmgr_busy);
            assert_eq!(
                view.taskmgr_status.as_ref().unwrap().state,
                TaskManagerReplacementState::Disabled
            );
        });
        assert!(window.has_active_dialog(cx));
        window.close_dialog(cx);
    });

    // Switching Performance chart mode, background perf sampling, and close-window action persists
    // and reloads cleanly.
    vcx.update(|window, cx| {
        UiCommands::set_performance_chart_mode(&store, PerformanceChartMode::Smooth, cx);
        UiCommands::set_background_perf_sampling(&store, BackgroundPerfSampling::Normal2S, cx);
        UiCommands::set_close_to_tray(&store, true, cx);
        window.draw(cx).clear(cx);
        assert_eq!(
            store.read(cx).settings().performance_chart_mode,
            PerformanceChartMode::Smooth
        );
        assert_eq!(
            store.read(cx).settings().background_perf_sampling,
            BackgroundPerfSampling::Normal2S
        );
        assert!(store.read(cx).settings().close_to_tray);
    });
    let reloaded = ConfigStore::new(config_path)
        .load()
        .expect("reload performance section settings.toml");
    assert_eq!(
        reloaded.performance_chart_mode,
        PerformanceChartMode::Smooth
    );
    assert_eq!(
        reloaded.background_perf_sampling,
        BackgroundPerfSampling::Normal2S
    );
    assert!(reloaded.close_to_tray);

    drop(settings_view);
    vcx.update(|window, _| window.remove_window());
    vcx.run_until_parked();
    coordinator.shutdown();
}

#[gpui_kit::test]
fn settings_about_section_renders_all_update_states_and_persists_auto_check(
    cx: &mut TestAppContext,
) {
    cx.update(gpui_kit::init);

    let dir = tempfile::tempdir().expect("create temp about config dir");
    let config_path = dir.path().join("settings.toml");
    let config_store = ConfigStore::new(config_path.clone());
    let settings = AppSettings::default();
    assert!(settings.auto_check_updates);

    let backend = NativeBackend::initialize().expect("initialize native backend");
    let coordinator =
        Arc::new(EngineCoordinator::new(backend, settings.clone()).expect("start coordinator"));
    let store = cx.new(|cx| UiStore::new(coordinator.clone(), config_store, settings, cx));
    let updater = cx.new(|_| UpdateController::new_for_test(store.clone()));

    let mut settings_view_handle = None;
    let window = cx.update(|cx| {
        cx.open_window(Default::default(), |window, cx| {
            let view = cx.new(|cx| SettingsView::new(store.clone(), updater.clone(), window, cx));
            settings_view_handle = Some(view.clone());
            cx.new(|cx| gpui_kit::base::Root::new(view, window, cx))
        })
        .expect("open about settings test window")
    });
    let settings_view = settings_view_handle.expect("SettingsView constructed");

    let mut vcx = VisualTestContext::from_window(window.into(), cx);
    vcx.update(|window, cx| window.draw(cx).clear(cx));

    // Toggle auto_check_updates OFF and verify live store + settings.toml persistence.
    vcx.update(|window, cx| {
        settings_view.update(cx, |view, cx| {
            view.set_auto_check_updates(false, cx);
        });
        window.draw(cx).clear(cx);
        assert!(!store.read(cx).settings().auto_check_updates);
    });
    let reloaded = ConfigStore::new(config_path)
        .load()
        .expect("reload settings after auto_check_updates toggle");
    assert!(!reloaded.auto_check_updates);

    // Cycle through every UpdateState variant to verify About section renders cleanly in all states.
    let sample_info = UpdateInfo {
        current_version: "0.1.0".to_owned(),
        latest_version: "0.2.0".to_owned(),
        published_at: "2026-12-10".to_owned(),
        release_url: "https://github.com/wangdiandao/Loom/releases/tag/v0.2.0".to_owned(),
        notes: "### Added\n- Auto updater".to_owned(),
        artifact: None,
        install_kind: InstallKind::Installed,
    };
    let sample_prepared = PreparedUpdate {
        version: "0.2.0".to_owned(),
        artifact_path: dir.path().join("loom-0.2.0-setup.exe"),
        sha256: "a".repeat(64),
        install_kind: InstallKind::Installed,
    };

    let states = [
        UpdateState::Idle,
        UpdateState::Checking,
        UpdateState::UpToDate {
            latest_version: "0.1.0".to_owned(),
        },
        UpdateState::Available(sample_info.clone()),
        UpdateState::Downloading {
            info: sample_info.clone(),
            progress: UpdateDownloadProgress {
                downloaded_bytes: 5 * 1024 * 1024,
                total_bytes: Some(10 * 1024 * 1024),
                speed_bytes_per_sec: 2 * 1024 * 1024,
            },
        },
        UpdateState::Verifying {
            info: sample_info.clone(),
        },
        UpdateState::ReadyToInstall {
            info: sample_info.clone(),
            prepared: sample_prepared,
        },
        UpdateState::Applying {
            info: sample_info.clone(),
        },
        UpdateState::Error {
            message: "Network timeout".to_owned(),
            info: Some(sample_info),
        },
    ];

    for state in states {
        vcx.update(|window, cx| {
            updater.update(cx, |u, cx| {
                u.inject_state_for_test(state, cx);
            });
            window.draw(cx).clear(cx);
        });
    }

    drop(settings_view);
    vcx.update(|window, _| window.remove_window());
    vcx.run_until_parked();
    coordinator.shutdown();
}

#[gpui_kit::test]
fn settings_view_lifecycle_tray_graph_and_process_rules_persist_and_render(
    cx: &mut TestAppContext,
) {
    let _locale_guard = crate::i18n::locale_test_lock();
    cx.update(gpui_kit::init);
    crate::i18n::apply_locale(loom_types::LanguagePreference::EnUs);

    let dir = tempfile::tempdir().expect("create temp si settings dir");
    let config_path = dir.path().join("settings.toml");
    let config_store = ConfigStore::new(config_path.clone());
    let settings = AppSettings::default();
    assert!(settings.highlight_process_lifecycle);
    assert_eq!(settings.tray_mini_graph, loom_types::TrayMiniGraphMode::Off);
    assert!(settings.process_rules.is_empty());

    let backend = NativeBackend::initialize().expect("initialize native backend");
    let coordinator =
        Arc::new(EngineCoordinator::new(backend, settings.clone()).expect("start coordinator"));
    let store = cx.new(|cx| UiStore::new(coordinator.clone(), config_store, settings, cx));
    let updater = cx.new(|_| UpdateController::new_for_test(store.clone()));

    let mut settings_view_handle = None;
    let window = cx.update(|cx| {
        cx.open_window(Default::default(), |window, cx| {
            let view = cx.new(|cx| SettingsView::new(store.clone(), updater.clone(), window, cx));
            settings_view_handle = Some(view.clone());
            cx.new(|cx| gpui_kit::base::Root::new(view, window, cx))
        })
        .expect("open si settings test window")
    });
    let settings_view = settings_view_handle.expect("SettingsView constructed");

    let mut vcx = VisualTestContext::from_window(window.into(), cx);
    vcx.update(|window, cx| window.draw(cx).clear(cx));

    let rule = loom_types::ProcessRule {
        exe_name_or_path: "ffmpeg.exe".to_owned(),
        priority: Some(loom_types::ProcessPriority::BelowNormal),
        io_priority: Some(loom_types::IoPriority::Low),
        page_priority: Some(loom_types::PagePriority::Low),
        efficiency_mode: Some(true),
        affinity_mask: None,
        note: Some("Background transcode".to_owned()),
        enabled: true,
    };

    vcx.update(|window, cx| {
        settings_view.update(cx, |view, cx| {
            view.set_highlight_process_lifecycle(false, cx);
        });
        UiCommands::set_tray_mini_graph(&store, loom_types::TrayMiniGraphMode::CpuAndMemory, cx);
        UiCommands::upsert_process_rule(&store, rule.clone(), cx);
        window.draw(cx).clear(cx);
    });

    let reloaded = ConfigStore::new(config_path.clone())
        .load()
        .expect("reload persisted settings.toml");
    assert!(!reloaded.highlight_process_lifecycle);
    assert_eq!(
        reloaded.tray_mini_graph,
        loom_types::TrayMiniGraphMode::CpuAndMemory
    );
    assert_eq!(reloaded.process_rules.len(), 1);
    assert_eq!(reloaded.process_rules[0].exe_name_or_path, "ffmpeg.exe");

    vcx.update(|window, cx| {
        UiCommands::remove_process_rule(&store, "FFMPEG.EXE", cx);
        UiCommands::set_tray_mini_graph(&store, loom_types::TrayMiniGraphMode::Off, cx);
        window.draw(cx).clear(cx);
    });
    let after_remove = ConfigStore::new(config_path)
        .load()
        .expect("reload after remove");
    assert!(after_remove.process_rules.is_empty());
    assert_eq!(
        after_remove.tray_mini_graph,
        loom_types::TrayMiniGraphMode::Off
    );

    drop(settings_view);
    vcx.update(|window, _| window.remove_window());
    vcx.run_until_parked();
    coordinator.shutdown();
}
