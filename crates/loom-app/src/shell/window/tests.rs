use std::cell::Cell;
use std::rc::Rc;
use std::sync::Arc;

use gpui_kit::component::TitleBar;
use gpui_kit::component::sidebar::SidebarToggleButton;
use gpui_kit::{
    AppContext as _, Capslock, Context, Focusable as _, InteractiveElement as _, IntoElement,
    Modifiers, ModifiersChangedEvent, MouseButton, MouseDownEvent, ParentElement as _,
    PlatformInput, Render, TestAppContext, VisualTestContext, Window, div, point, px,
};
use loom_config::{AppSettings, ConfigStore};
use loom_engine::EngineCoordinator;
use loom_pal::{NativeBackend, PlatformBackend as _};
use loom_types::RefreshSpeed;

use crate::bridge::UiStore;
use crate::shell::Route;

use super::AppShell;
use super::shortcuts::{route_for_ctrl_digit, should_hold_ctrl_freeze};

struct TitleBarToggleHarness {
    collapsed: Rc<Cell<bool>>,
}

impl Render for TitleBarToggleHarness {
    fn render(&mut self, _window: &mut Window, _cx: &mut Context<Self>) -> impl IntoElement {
        let collapsed = self.collapsed.get();
        let flag = self.collapsed.clone();
        TitleBar::new().child(
            div()
                .on_mouse_down(MouseButton::Left, |_, _, cx| {
                    cx.stop_propagation();
                })
                .child(
                    SidebarToggleButton::new()
                        .collapsed(collapsed)
                        .accessibility_label("Toggle sidebar")
                        .on_click(move |_, _, _| {
                            flag.set(!collapsed);
                        }),
                ),
        )
    }
}

#[test]
fn ctrl_digit_mapping_and_hold_ctrl_freeze_guards() {
    assert_eq!(route_for_ctrl_digit("1"), Some(Route::Processes));
    assert_eq!(route_for_ctrl_digit("2"), Some(Route::Performance));
    assert_eq!(route_for_ctrl_digit("3"), Some(Route::AppHistory));
    assert_eq!(route_for_ctrl_digit("4"), Some(Route::Startup));
    assert_eq!(route_for_ctrl_digit("5"), Some(Route::Users));
    assert_eq!(route_for_ctrl_digit("6"), Some(Route::Details));
    assert_eq!(route_for_ctrl_digit("7"), Some(Route::Services));
    assert_eq!(route_for_ctrl_digit("8"), Some(Route::Settings));
    assert_eq!(route_for_ctrl_digit("9"), None);

    let ctrl = Modifiers {
        control: true,
        ..Modifiers::default()
    };
    let ctrl_shift = Modifiers {
        control: true,
        shift: true,
        ..Modifiers::default()
    };
    assert!(should_hold_ctrl_freeze(
        ctrl,
        false,
        false,
        Route::Processes
    ));
    assert!(should_hold_ctrl_freeze(ctrl, false, false, Route::Details));
    assert!(should_hold_ctrl_freeze(ctrl, false, false, Route::Users));
    assert!(should_hold_ctrl_freeze(
        ctrl,
        false,
        false,
        Route::AppHistory
    ));
    assert!(!should_hold_ctrl_freeze(
        ctrl,
        false,
        false,
        Route::Performance
    ));
    assert!(!should_hold_ctrl_freeze(ctrl, false, false, Route::Startup));
    assert!(!should_hold_ctrl_freeze(
        ctrl,
        false,
        false,
        Route::Services
    ));
    assert!(!should_hold_ctrl_freeze(
        ctrl,
        false,
        false,
        Route::Settings
    ));
    assert!(!should_hold_ctrl_freeze(
        ctrl,
        true,
        false,
        Route::Processes
    ));
    assert!(!should_hold_ctrl_freeze(
        ctrl,
        false,
        true,
        Route::Processes
    ));
    assert!(!should_hold_ctrl_freeze(
        ctrl_shift,
        false,
        false,
        Route::Processes
    ));
    assert!(!should_hold_ctrl_freeze(
        Modifiers::default(),
        false,
        false,
        Route::Processes
    ));
}

#[gpui_kit::test]
fn titlebar_sidebar_toggle_stops_mousedown_propagation_and_toggles_on_click(
    cx: &mut TestAppContext,
) {
    cx.update(gpui_kit::init);
    let collapsed = Rc::new(Cell::new(false));
    let view = cx.new(|_| TitleBarToggleHarness {
        collapsed: collapsed.clone(),
    });
    let window = cx.update(|cx| {
        cx.open_window(Default::default(), |window, cx| {
            cx.new(|cx| gpui_kit::base::Root::new(view.clone(), window, cx))
        })
        .unwrap()
    });
    let mut vcx = VisualTestContext::from_window(window.into(), cx);
    vcx.update(|window, cx| window.draw(cx).clear(cx));

    // Center of SidebarToggleButton inside TitleBar (left padding 12px + half of 24px = 24px, y = 17px).
    let at = point(px(24.), px(17.));
    let down_result = vcx.update(|window, cx| {
        window.dispatch_event(
            PlatformInput::MouseDown(MouseDownEvent {
                button: MouseButton::Left,
                position: at,
                modifiers: Modifiers::default(),
                click_count: 1,
                first_mouse: false,
            }),
            cx,
        )
    });
    assert!(
        !down_result.propagate,
        "left mouse-down on TitleBar SidebarToggleButton must stop propagation so Windows HTCAPTION does not swallow release"
    );

    vcx.simulate_mouse_up(at, MouseButton::Left, Modifiers::default());
    assert!(
        collapsed.get(),
        "clicking SidebarToggleButton must toggle collapsed state"
    );
}

#[gpui_kit::test]
fn shell_hotkeys_route_navigation_pause_search_esc_and_ctrl_freeze(cx: &mut TestAppContext) {
    cx.update(gpui_kit::init);
    let dir = tempfile::tempdir().expect("create temp dir");
    let config_store = ConfigStore::new(dir.path().join("settings.toml"));
    let settings = AppSettings {
        refresh_speed: RefreshSpeed::High500Ms,
        ..AppSettings::default()
    };
    let backend = NativeBackend::initialize().expect("init native backend");
    let coordinator =
        Arc::new(EngineCoordinator::new(backend, settings.clone()).expect("start coordinator"));
    let store = cx.new(|cx| UiStore::new(Arc::clone(&coordinator), config_store, settings, cx));

    let mut shell_entity = None;
    let window = cx.update(|cx| {
        cx.open_window(Default::default(), |window, cx| {
            let shell = cx.new(|cx| AppShell::new(store.clone(), Route::Processes, window, cx));
            shell_entity = Some(shell.clone());
            cx.new(|cx| gpui_kit::base::Root::new(shell, window, cx))
        })
        .unwrap()
    });
    let shell = shell_entity.expect("AppShell created");
    let mut vcx = VisualTestContext::from_window(window.into(), cx);
    vcx.update(|window, cx| window.draw(cx).clear(cx));

    for (stroke, expected) in [
        ("ctrl-2", Route::Performance),
        ("ctrl-3", Route::AppHistory),
        ("ctrl-4", Route::Startup),
        ("ctrl-5", Route::Users),
        ("ctrl-6", Route::Details),
        ("ctrl-7", Route::Services),
        ("ctrl-8", Route::Settings),
        ("ctrl-1", Route::Processes),
    ] {
        vcx.simulate_keystrokes(stroke);
        vcx.update(|window, cx| window.draw(cx).clear(cx));
        assert_eq!(
            shell.read_with(&vcx, |s, _| s.current_route()),
            expected,
            "shortcut `{stroke}` must navigate to {expected:?}"
        );
    }

    vcx.simulate_keystrokes("p");
    assert_eq!(
        store.read_with(&vcx, |s, _| s.settings().refresh_speed),
        RefreshSpeed::Paused
    );
    vcx.simulate_keystrokes("p");
    assert_eq!(
        store.read_with(&vcx, |s, _| s.settings().refresh_speed),
        RefreshSpeed::High500Ms
    );

    vcx.simulate_keystrokes("f5");
    assert_eq!(
        shell.read_with(&vcx, |s, _| s.current_route()),
        Route::Processes
    );

    let snap_before_ctrl = coordinator.snapshot();
    let perf_rev_before_ctrl = snap_before_ctrl.revisions.performance;
    let proc_ts_before_ctrl = snap_before_ctrl.processes.timestamp;
    vcx.update(|window, cx| {
        window.dispatch_event(
            PlatformInput::ModifiersChanged(ModifiersChangedEvent {
                modifiers: Modifiers {
                    control: true,
                    ..Modifiers::default()
                },
                capslock: Capslock::default(),
            }),
            cx,
        );
    });
    assert!(store.read_with(&vcx, |s, _| s.is_order_frozen()));

    // Holding Ctrl must only freeze sort order; live background sampling must keep advancing.
    let deadline = std::time::Instant::now() + std::time::Duration::from_secs(2);
    let mut advanced = false;
    while std::time::Instant::now() < deadline {
        let snap = coordinator.snapshot();
        if snap.revisions.performance > perf_rev_before_ctrl
            && snap.processes.timestamp > proc_ts_before_ctrl
        {
            advanced = true;
            break;
        }
        std::thread::sleep(std::time::Duration::from_millis(25));
    }
    assert!(
        advanced,
        "live process & performance snapshots must keep sampling while Ctrl holds sort order frozen"
    );

    // Navigating to a non-table route (Performance) while holding Ctrl immediately clears order freeze.
    vcx.simulate_keystrokes("ctrl-2");
    vcx.update(|window, cx| window.draw(cx).clear(cx));
    assert_eq!(
        shell.read_with(&vcx, |s, _| s.current_route()),
        Route::Performance
    );
    assert!(
        !store.read_with(&vcx, |s, _| s.is_order_frozen()),
        "Performance view must not hold sort-order freeze active"
    );

    // Navigating back to Processes while Ctrl is still held re-engages sort-order freeze.
    vcx.simulate_keystrokes("ctrl-1");
    vcx.update(|window, cx| window.draw(cx).clear(cx));
    assert_eq!(
        shell.read_with(&vcx, |s, _| s.current_route()),
        Route::Processes
    );
    assert!(store.read_with(&vcx, |s, _| s.is_order_frozen()));

    vcx.update(|window, cx| {
        window.dispatch_event(
            PlatformInput::ModifiersChanged(ModifiersChangedEvent {
                modifiers: Modifiers::default(),
                capslock: Capslock::default(),
            }),
            cx,
        );
    });
    assert!(!store.read_with(&vcx, |s, _| s.is_order_frozen()));

    vcx.simulate_keystrokes("/");
    vcx.update(|window, cx| {
        window.draw(cx).clear(cx);
        assert!(
            shell
                .read(cx)
                .search_input
                .focus_handle(cx)
                .is_focused(window)
        );
        shell.update(cx, |s, cx| s.apply_search_example("pid:1234", window, cx));
        window.draw(cx).clear(cx);
    });
    assert_eq!(
        store.read_with(&vcx, |s, _| s.search_query().to_owned()),
        "pid:1234"
    );

    vcx.simulate_keystrokes("p");
    assert_eq!(
        store.read_with(&vcx, |s, _| s.settings().refresh_speed),
        RefreshSpeed::High500Ms
    );

    vcx.simulate_keystrokes("escape");
    assert_eq!(
        store.read_with(&vcx, |s, _| s.search_query().to_owned()),
        ""
    );

    coordinator.shutdown();
}

#[gpui_kit::test]
fn titlebar_search_box_position_stays_fixed_during_ctrl_freeze_and_pause(cx: &mut TestAppContext) {
    cx.update(gpui_kit::init);
    let dir = tempfile::tempdir().expect("create temp dir");
    let config_store = ConfigStore::new(dir.path().join("settings.toml"));
    let settings = AppSettings {
        refresh_speed: RefreshSpeed::High500Ms,
        ..AppSettings::default()
    };
    let backend = NativeBackend::initialize().expect("init native backend");
    let coordinator =
        Arc::new(EngineCoordinator::new(backend, settings.clone()).expect("start coordinator"));
    let store = cx.new(|cx| UiStore::new(Arc::clone(&coordinator), config_store, settings, cx));

    for width in [1200.0_f32, 760.0_f32] {
        let mut shell_entity = None;
        let window_options = gpui_kit::WindowOptions {
            window_bounds: Some(gpui_kit::WindowBounds::Windowed(gpui_kit::Bounds::new(
                point(px(0.), px(0.)),
                gpui_kit::size(px(width), px(700.)),
            ))),
            ..Default::default()
        };
        let window = cx.update(|cx| {
            cx.open_window(window_options, |window, cx| {
                let shell = cx.new(|cx| AppShell::new(store.clone(), Route::Processes, window, cx));
                shell_entity = Some(shell.clone());
                cx.new(|cx| gpui_kit::base::Root::new(shell, window, cx))
            })
            .unwrap()
        });
        let shell = shell_entity.expect("AppShell created");
        let mut vcx = VisualTestContext::from_window(window.into(), cx);
        vcx.update(|window, cx| window.draw(cx).clear(cx));

        let baseline = shell.read_with(&vcx, |s, _| s.search_input_bounds.get());
        let right_bounds = shell.read_with(&vcx, |s, _| s.titlebar_right_slot_bounds.get());
        assert!(
            baseline.size.width > px(100.0),
            "search input should have non-trivial width at window width {width}"
        );
        assert!(
            baseline.right() < right_bounds.left(),
            "search input ({baseline:?}) must not overlap right slot ({right_bounds:?}) at window width {width}"
        );
        assert!(
            right_bounds.right() <= px(width) - px(96.0),
            "right TitleBar slot ({right_bounds:?}) must leave room for Windows caption controls at window width {width}"
        );

        // Hold Ctrl -> shows `Sort frozen (Ctrl)` badge in the right TitleBar slot.
        vcx.update(|window, cx| {
            window.dispatch_event(
                PlatformInput::ModifiersChanged(ModifiersChangedEvent {
                    modifiers: Modifiers {
                        control: true,
                        ..Modifiers::default()
                    },
                    capslock: Capslock::default(),
                }),
                cx,
            );
            window.draw(cx).clear(cx);
        });
        assert!(store.read_with(&vcx, |s, _| s.is_order_frozen()));
        let frozen_bounds = shell.read_with(&vcx, |s, _| s.search_input_bounds.get());
        assert_eq!(
            frozen_bounds, baseline,
            "Hold-Ctrl freeze badge must not shift or resize search input at window width {width}"
        );

        // Release Ctrl -> returns to baseline.
        vcx.update(|window, cx| {
            window.dispatch_event(
                PlatformInput::ModifiersChanged(ModifiersChangedEvent {
                    modifiers: Modifiers::default(),
                    capslock: Capslock::default(),
                }),
                cx,
            );
            window.draw(cx).clear(cx);
        });
        assert_eq!(
            shell.read_with(&vcx, |s, _| s.search_input_bounds.get()),
            baseline,
            "releasing Ctrl must preserve baseline search input bounds at window width {width}"
        );

        // Toggle Pause -> shows `Paused` button in the right TitleBar slot.
        vcx.simulate_keystrokes("p");
        vcx.update(|window, cx| window.draw(cx).clear(cx));
        assert_eq!(
            store.read_with(&vcx, |s, _| s.settings().refresh_speed),
            RefreshSpeed::Paused
        );
        let paused_bounds = shell.read_with(&vcx, |s, _| s.search_input_bounds.get());
        assert_eq!(
            paused_bounds, baseline,
            "Paused badge must not shift or resize search input at window width {width}"
        );

        // Restore live refresh before next width iteration.
        vcx.simulate_keystrokes("p");
        vcx.update(|window, cx| window.draw(cx).clear(cx));
    }

    coordinator.shutdown();
}

#[gpui_kit::test]
fn shell_opens_update_dialog_on_event_without_duplicate_stacking_and_updates_sidebar_indicator(
    cx: &mut TestAppContext,
) {
    use gpui_kit::component::WindowExt as _;
    use loom_types::{InstallKind, UpdateInfo, UpdateState};

    use crate::bridge::UpdateController;

    cx.update(gpui_kit::init);
    let dir = tempfile::tempdir().expect("create temp dir");
    let config_store = ConfigStore::new(dir.path().join("settings.toml"));
    let settings = AppSettings::default();
    let backend = NativeBackend::initialize().expect("init native backend");
    let coordinator =
        Arc::new(EngineCoordinator::new(backend, settings.clone()).expect("start coordinator"));
    let store = cx.new(|cx| UiStore::new(Arc::clone(&coordinator), config_store, settings, cx));
    let updater = cx.new(|_| UpdateController::new_for_test(store.clone()));

    let mut shell_entity = None;
    let window = cx.update(|cx| {
        cx.open_window(Default::default(), |window, cx| {
            let shell = cx.new(|cx| {
                AppShell::new_with_accent(
                    store.clone(),
                    updater.clone(),
                    Route::Processes,
                    None,
                    window,
                    cx,
                )
            });
            shell_entity = Some(shell.clone());
            cx.new(|cx| gpui_kit::base::Root::new(shell, window, cx))
        })
        .unwrap()
    });
    let _shell = shell_entity.expect("AppShell created");
    let mut vcx = VisualTestContext::from_window(window.into(), cx);
    vcx.update(|window, cx| window.draw(cx).clear(cx));

    assert!(!updater.read_with(&vcx, |u, _| u.has_available_update()));

    let info = UpdateInfo {
        current_version: "0.1.0".to_owned(),
        latest_version: "0.2.0".to_owned(),
        published_at: "2026-12-10".to_owned(),
        release_url: "https://github.com/wangdiandao/Loom/releases/tag/v0.2.0".to_owned(),
        notes: "### Added\n- Auto update".to_owned(),
        artifact: None,
        install_kind: InstallKind::Installed,
    };

    vcx.update(|_window, cx| {
        updater.update(cx, |u, cx| {
            u.inject_state_for_test(UpdateState::Available(info), cx);
            u.request_open_dialog(cx);
            // Second request while already open must be ignored cleanly.
            u.request_open_dialog(cx);
        });
    });

    vcx.update(|window, cx| {
        window.draw(cx).clear(cx);
        assert!(updater.read(cx).has_available_update());
        assert!(window.has_active_dialog(cx));
        window.close_dialog(cx);
        window.draw(cx).clear(cx);
        assert!(!window.has_active_dialog(cx));
    });

    // After closing, the dialog slot must be released so a subsequent open succeeds cleanly.
    vcx.update(|_window, cx| {
        updater.update(cx, |u, cx| {
            u.request_open_dialog(cx);
        });
    });
    vcx.update(|window, cx| {
        window.draw(cx).clear(cx);
        assert!(window.has_active_dialog(cx));
        window.close_dialog(cx);
        window.draw(cx).clear(cx);
        assert!(!window.has_active_dialog(cx));
    });

    coordinator.shutdown();
}

#[gpui_kit::test]
fn shell_handles_jump_to_process_and_open_process_inspector_intents(cx: &mut TestAppContext) {
    use std::cell::Cell;
    use std::rc::Rc;

    use loom_types::ProcessKey;

    use crate::shell::nav::NavigationIntent;

    cx.update(gpui_kit::init);
    let dir = tempfile::tempdir().expect("create temp dir");
    let config_store = ConfigStore::new(dir.path().join("settings.toml"));
    let settings = AppSettings {
        refresh_speed: RefreshSpeed::Paused,
        ..AppSettings::default()
    };
    let backend = NativeBackend::initialize().expect("init native backend");
    let coordinator =
        Arc::new(EngineCoordinator::new(backend, settings.clone()).expect("start coordinator"));
    let store = cx.new(|cx| UiStore::new(Arc::clone(&coordinator), config_store, settings, cx));

    let mut shell_entity = None;
    let window = cx.update(|cx| {
        cx.open_window(Default::default(), |window, cx| {
            let shell = cx.new(|cx| AppShell::new(store.clone(), Route::Performance, window, cx));
            shell_entity = Some(shell.clone());
            cx.new(|cx| gpui_kit::base::Root::new(shell, window, cx))
        })
        .unwrap()
    });
    let shell = shell_entity.expect("AppShell created");
    let mut vcx = VisualTestContext::from_window(window.into(), cx);
    vcx.update(|window, cx| window.draw(cx).clear(cx));

    let opened_key = Rc::new(Cell::new(None));
    let opened_key_cb = Rc::clone(&opened_key);
    let target = ProcessKey::new(4321, 99_000);

    vcx.update(|window, cx| {
        shell.update(cx, |s, cx| {
            s.set_inspector_opener(Some(Rc::new(move |key, _store, _shell, _window, _cx| {
                opened_key_cb.set(Some(key));
            })));
            s.handle_intent(NavigationIntent::JumpToProcess(target), window, cx);
        });
        window.draw(cx).clear(cx);
    });

    assert_eq!(
        shell.read_with(&vcx, |s, _| s.current_route()),
        Route::Processes
    );
    assert_eq!(
        shell.read_with(&vcx, |s, _| s.pending_jump_process()),
        Some(target)
    );
    assert_eq!(
        store.read_with(&vcx, |s, _| s.search_query().to_owned()),
        "pid:4321"
    );

    vcx.update(|window, cx| {
        shell.update(cx, |s, cx| {
            s.handle_intent(NavigationIntent::OpenProcessInspector(target), window, cx);
        });
        window.draw(cx).clear(cx);
    });

    assert_eq!(opened_key.get(), Some(target));
    assert_eq!(
        shell.read_with(&vcx, |s, _| s.inspected_process()),
        Some(target)
    );

    coordinator.shutdown();
}
