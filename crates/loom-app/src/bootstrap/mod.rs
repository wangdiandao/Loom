//! Progressive startup pipeline, two-stage tray dormancy, headless tray boot, and PAL window helpers.

mod assets;
mod cli;
mod signals;

use std::sync::Arc;
use std::time::Duration;

use gpui_kit::component::TitleBar;
use gpui_kit::{
    AnyWindowHandle, App, AppContext as _, BorrowAppContext as _, Bounds, Entity, Global,
    GraphicalEnvironment, QuitMode, Subscription, Task, Window, WindowBounds, WindowOptions,
    WindowingRequest, point, px, size,
};
use loom_config::{AppSettings, ConfigStore, WindowGeometry};
use loom_engine::{EngineCommand, EngineCoordinator};
use loom_pal::{
    GlobalHotkeyController, NativeBackend, PalError, PlatformBackend, SingleInstanceGuard,
};
use loom_types::CapabilityFlags;

use crate::bridge::{UiStore, UpdateController, apply_theme};
use crate::i18n;
use crate::shell::{AppShell, Route, TrayAction, TrayController, TrayEventSignal};
use crate::startup_trace;

use self::assets::LoomAssets;
pub(crate) use self::cli::LaunchArgs;
use self::signals::{ActivationWakeSignal, HotkeyWakeSignal};

/// Single-instance OS mutex identifier shared across normal launches of Loom.
const SINGLE_INSTANCE_ID: &str = "io.github.wangdiandao.loom.single-instance";

/// Idle window in Stage 1 shallow tray dormancy (`SW_HIDE`, instant `< 5 ms` wakeup) before
/// transitioning to Stage 2 deep headless dormancy (window teardown, `VSyncProvider` stop,
/// `DirectXDevices` release, dormant engine memory trim, EcoQoS, and working-set trim).
const DEEP_DORMANCY_DELAY: Duration = Duration::from_secs(20);

const DEFAULT_WINDOW_WIDTH: f32 = 1120.0;
const DEFAULT_WINDOW_HEIGHT: f32 = 720.0;
const MIN_WINDOW_WIDTH: f32 = 760.0;
const MIN_WINDOW_HEIGHT: f32 = 500.0;

/// Application-wide GPUI global managing the active window, tray icon, two-stage dormancy,
/// global hotkey, and exit policy.
struct AppRuntime {
    store: Entity<UiStore>,
    updater: Entity<UpdateController>,
    active_window: Option<AnyWindowHandle>,
    main_window_visible: bool,
    shallow_hidden_in_tray: bool,
    deep_dormant_headless: bool,
    waking_windowed: bool,
    deep_dormancy_task: Option<Task<()>>,
    active_route: Route,
    #[cfg(debug_assertions)]
    pending_open_about: bool,
    hiding_to_tray: bool,
    explicit_exit: bool,
    post_frame_initialized: bool,
    initial_hotkey: Option<String>,
    tray: Option<TrayController>,
    hotkey: Option<GlobalHotkeyController>,
    hotkey_signal: Option<HotkeyWakeSignal>,
    activation_signal: Option<ActivationWakeSignal>,
    _window_closed_sub: Option<Subscription>,
    single_instance: Option<SingleInstanceGuard>,
}

impl Global for AppRuntime {}

/// Launches the Loom desktop application using the progressive startup pipeline.
pub(crate) fn run(args: LaunchArgs, raw_args: Vec<String>) {
    // 1. Optional cross-UIPI single-instance mutex lock (bypassed when `--allow-multiple` is set).
    //    Pass `on_activate = None` here so we acquire only the named mutex without creating a
    //    hidden receiver window or thread on the cold-start critical path; the `WM_COPYDATA`
    //    receiver starts non-blockingly once the first UI frame paints (or immediately when
    //    booting headless into the tray).
    let activation_signal = ActivationWakeSignal::default();
    let single_instance = if args.allow_multiple {
        None
    } else {
        match SingleInstanceGuard::acquire_or_notify(SINGLE_INSTANCE_ID, &raw_args, None) {
            Ok(guard) if guard.is_single() => Some(guard),
            Ok(_) => {
                tracing::info!(
                    "another Loom instance is already running; forwarded activation and exiting"
                );
                return;
            }
            Err(err) => {
                tracing::warn!(%err, "single-instance lock failed; continuing startup");
                None
            }
        }
    };
    startup_trace::mark("single_instance_lock");

    // If this is a fresh cold start (no existing primary instance) and persistent administrator
    // startup is enabled on this account, hand off to the elevated scheduled-task broker before
    // initializing GPUI or the sampling engine.
    if !args.allow_multiple && loom_pal::admin::route(&raw_args) {
        drop(single_instance);
        return;
    }

    // Queue any Task Manager replacement readiness handshake passed to this fresh primary instance.
    let _ = loom_pal::taskmgr::queue_handshake_args(&raw_args);

    // 2. Synchronous, sub-millisecond settings load (< 1 ms).
    let config_store = match args.config_path {
        Some(path) => ConfigStore::new(path),
        None => ConfigStore::default_store(),
    };
    let (settings, load_err) = config_store.load_or_default();
    if let Some(err) = load_err {
        tracing::warn!(%err, path = %config_store.path().display(), "corrupt settings.toml; fell back to defaults");
    }
    startup_trace::mark("config_loaded");

    // 3. Apply initial localization immediately before creating UI or tray items.
    i18n::apply_locale(settings.language);

    let initial_route = args
        .restore_route
        .unwrap_or_else(|| Route::from_startup_page(settings.startup_page));
    let start_in_tray = args.start_in_tray;
    #[cfg(debug_assertions)]
    let manifest_url = args
        .update_manifest_url
        .unwrap_or_else(|| loom_pal::updater::DEFAULT_MANIFEST_URL.to_owned());
    #[cfg(not(debug_assertions))]
    let manifest_url = loom_pal::updater::DEFAULT_MANIFEST_URL.to_owned();
    #[cfg(debug_assertions)]
    let update_check_delay = args.update_check_delay_ms.map(Duration::from_millis);
    #[cfg(debug_assertions)]
    let open_about = args.open_about;
    #[cfg(debug_assertions)]
    let initial_route = if open_about {
        Route::Settings
    } else {
        initial_route
    };

    // 4. Spawn EngineCoordinator BEFORE opening the window so sampler construction, slow-pool
    //    creation, and Tick 0 execute on `loom-fast-sampler` in parallel with GPUI/DirectX init.
    //    When `--start-in-tray` is set, start the coordinator dormant (skipping Tick 0 until
    //    the user first wakes Loom).
    let engine_config = loom_engine::EngineConfig {
        gate_processes_by_lease: true,
        project_processes_on_boot: !start_in_tray && initial_route == Route::Processes,
        start_dormant: start_in_tray,
        ..loom_engine::EngineConfig::default()
    };
    let coordinator = match NativeBackend::initialize().and_then(|backend| {
        EngineCoordinator::with_config(backend, settings.clone(), engine_config)
    }) {
        Ok(coord) => Arc::new(coord),
        Err(err) => {
            tracing::error!(%err, "failed to initialize Loom native engine");
            std::process::exit(1);
        }
    };
    startup_trace::mark("engine_spawned");

    // 5. Launch GPUI Kit application event loop.
    //    Use `QuitMode::Explicit` so hiding/closing to tray can tear down GPUI windows and
    //    detach GPU/VSync cleanly while keeping the system tray alive.
    let app = gpui_kit::application()
        .with_assets(LoomAssets)
        .with_quit_mode(QuitMode::Explicit);
    let app = if start_in_tray {
        app.with_windowing(WindowingRequest::Headless)
    } else {
        app
    };

    app.run(move |cx| {
        startup_trace::mark("gpui_app_ready");
        gpui_kit::init(cx);
        startup_trace::mark("gpui_kit_init");

        let initial_hotkey = settings.global_hotkey.clone();
        let store = cx.new(|cx| {
            UiStore::new_with_dormancy(coordinator, config_store, settings, start_in_tray, cx)
        });
        let install_kind = loom_pal::updater::detect_install_kind();
        let updater = cx.new(|_| {
            let mut ctrl = UpdateController::new(
                store.clone(),
                manifest_url,
                install_kind,
                env!("CARGO_PKG_VERSION").to_owned(),
            );
            #[cfg(debug_assertions)]
            if let Some(delay) = update_check_delay {
                ctrl = ctrl.with_startup_delay(delay);
            }
            if start_in_tray {
                ctrl = ctrl.disable_startup_check();
            }
            ctrl
        });
        startup_trace::mark("store_created");

        cx.set_global(AppRuntime {
            store,
            updater,
            active_window: None,
            main_window_visible: false,
            shallow_hidden_in_tray: false,
            deep_dormant_headless: false,
            waking_windowed: false,
            deep_dormancy_task: None,
            active_route: initial_route,
            #[cfg(debug_assertions)]
            pending_open_about: open_about,
            hiding_to_tray: false,
            explicit_exit: false,
            post_frame_initialized: false,
            initial_hotkey,
            tray: None,
            hotkey: None,
            hotkey_signal: None,
            activation_signal: Some(activation_signal),
            _window_closed_sub: None,
            single_instance,
        });

        let closed_sub = cx.on_window_closed(|cx, closed_id| {
            handle_window_closed(cx, closed_id);
        });
        cx.update_global::<AppRuntime, _>(|runtime, _| {
            runtime._window_closed_sub = Some(closed_sub);
        });

        if start_in_tray {
            initialize_post_frame_shell(cx);
            if cx.global::<AppRuntime>().tray.is_some() {
                cx.update_global::<AppRuntime, _>(|runtime, _| {
                    runtime.deep_dormant_headless = true;
                });
                loom_pal::power::set_background_mode(true);
                loom_pal::power::trim_working_set();
                startup_trace::mark("headless_tray_ready");
                complete_taskmgr_handshakes(true, cx);
                loom_pal::admin::acknowledge(&raw_args);
                return;
            }
            // Fall back to windowed launch if the desktop session cannot host a tray icon.
            show_or_reopen_main_window(cx);
            complete_taskmgr_handshakes(true, cx);
            loom_pal::admin::acknowledge(&raw_args);
            return;
        }

        // Open the main window first (applying theme/accent once with `Some(window)`).
        // Single-instance receiver, Explorer tray icon, and global hotkey are deferred
        // strictly past first-frame paint via `window.on_next_frame` inside `open_main_window`.
        let open_task = open_main_window(cx);
        cx.spawn(async move |cx| {
            let res = open_task.await;
            cx.update(|cx| match res {
                Ok(()) => {
                    startup_trace::mark("main_window_opened");
                    // Complete any pending startup Task Manager readiness handshake and acknowledge
                    // any persistent administrator broker waiting for this window to appear.
                    complete_taskmgr_handshakes(false, cx);
                    loom_pal::admin::acknowledge(&raw_args);
                }
                Err(err) => {
                    tracing::error!(%err, "failed to open Loom main window");
                    cx.quit();
                }
            });
        })
        .detach();
    });
}

/// Completes non-critical desktop shell integrations strictly after the first frame has painted
/// (or immediately during headless `--start-in-tray` startup): starts the deferred cross-UIPI
/// `WM_COPYDATA` receiver, registers the system tray icon, and registers any configured global
/// wakeup hotkey.
fn initialize_post_frame_shell(cx: &mut App) {
    if !cx.has_global::<AppRuntime>() {
        return;
    }
    let (activation_signal, initial_hotkey) = {
        let runtime = cx.global_mut::<AppRuntime>();
        if runtime.explicit_exit || runtime.post_frame_initialized {
            return;
        }
        runtime.post_frame_initialized = true;
        let activation_signal = runtime.activation_signal.clone();
        if let (Some(guard), Some(wake_signal)) =
            (runtime.single_instance.as_mut(), activation_signal.clone())
            && let Err(err) = guard.start_activation_receiver(Arc::new(move |forwarded_args| {
                wake_signal.push(forwarded_args);
            }))
        {
            tracing::warn!(%err, "failed to start deferred single-instance activation receiver");
        }
        (activation_signal, runtime.initial_hotkey.take())
    };
    startup_trace::mark("post_frame_receiver_started");

    let (tray, tray_signal) = match TrayController::new() {
        Ok((controller, signal)) => (Some(controller), Some(signal)),
        Err(err) => {
            tracing::warn!(%err, "failed to initialize system tray icon");
            (None, None)
        }
    };
    startup_trace::mark("post_frame_tray_ready");

    let hotkey_signal = HotkeyWakeSignal::default();
    let trigger_signal = hotkey_signal.clone();
    let mut hotkey = GlobalHotkeyController::new(Arc::new(move || {
        trigger_signal.trigger();
    }));
    if NativeBackend::CAPABILITIES.contains(CapabilityFlags::GLOBAL_HOTKEY)
        && let Some(ref spec) = initial_hotkey
        && let Err(err) = hotkey.set_hotkey(Some(spec))
    {
        tracing::warn!(%err, hotkey = %spec, "failed to register configured global wakeup hotkey");
    }
    startup_trace::mark("post_frame_hotkey_ready");

    cx.update_global::<AppRuntime, _>(|runtime, _| {
        runtime.tray = tray;
        runtime.hotkey = Some(hotkey);
        runtime.hotkey_signal = Some(hotkey_signal.clone());
    });

    if let Some(signal) = tray_signal {
        spawn_tray_event_loop(signal, cx);
    }
    spawn_hotkey_event_loop(hotkey_signal, cx);
    if let Some(signal) = activation_signal {
        spawn_activation_event_loop(signal, cx);
    }
}

fn spawn_tray_event_loop(signal: TrayEventSignal, cx: &mut App) {
    cx.spawn(async move |cx| {
        while let Some(action) = signal.next().await {
            let should_continue = cx.update(|cx| match action {
                TrayAction::Show => {
                    show_or_reopen_main_window(cx);
                    true
                }
                TrayAction::Exit => {
                    quit_application(cx);
                    false
                }
            });
            if !should_continue {
                break;
            }
        }
    })
    .detach();
}

fn spawn_hotkey_event_loop(signal: HotkeyWakeSignal, cx: &mut App) {
    cx.spawn(async move |cx| {
        while signal.next().await {
            cx.update(|cx| {
                show_or_reopen_main_window(cx);
            });
        }
    })
    .detach();
}

fn spawn_activation_event_loop(signal: ActivationWakeSignal, cx: &mut App) {
    cx.spawn(async move |cx| {
        while let Some(args) = signal.next().await {
            cx.update(|cx| {
                let is_taskmgr_handshake = loom_pal::taskmgr::queue_handshake_args(&args);
                if is_taskmgr_handshake {
                    complete_taskmgr_handshakes(true, cx);
                } else if !LaunchArgs::parse_from(&args).start_in_tray {
                    show_or_reopen_main_window(cx);
                }
            });
        }
    })
    .detach();
}

fn complete_taskmgr_handshakes(wake_existing_window: bool, cx: &mut App) {
    let completions = loom_pal::taskmgr::complete_pending_handshakes();
    for completion in completions {
        if completion.should_show() {
            if wake_existing_window {
                show_or_reopen_main_window(cx);
            } else {
                loom_pal::window::restore_and_focus_main_window();
            }
        }
        completion.acknowledge();
    }
}

fn build_window_options(settings: &AppSettings) -> WindowOptions {
    let window_bounds = settings
        .window_geometry
        .filter(|g| g.width >= MIN_WINDOW_WIDTH as u32 && g.height >= MIN_WINDOW_HEIGHT as u32)
        .map(|g| {
            let bounds = Bounds::new(
                point(px(g.x as f32), px(g.y as f32)),
                size(px(g.width as f32), px(g.height as f32)),
            );
            if g.maximized {
                WindowBounds::Maximized(bounds)
            } else {
                WindowBounds::Windowed(bounds)
            }
        })
        .unwrap_or_else(|| {
            WindowBounds::Windowed(Bounds::new(
                point(px(120.), px(80.)),
                size(px(DEFAULT_WINDOW_WIDTH), px(DEFAULT_WINDOW_HEIGHT)),
            ))
        });

    WindowOptions {
        window_bounds: Some(window_bounds),
        window_min_size: Some(size(px(MIN_WINDOW_WIDTH), px(MIN_WINDOW_HEIGHT))),
        focus: true,
        show: true,
        ..TitleBar::window_options()
    }
}

fn sync_dormancy(cx: &mut App) {
    if !cx.has_global::<AppRuntime>() {
        return;
    }
    let (store, should_be_dormant) = {
        let runtime = cx.global::<AppRuntime>();
        let any_active_surface = runtime.active_window.is_some() && runtime.main_window_visible;
        (runtime.store.clone(), !any_active_surface)
    };
    store.update(cx, |store, cx| {
        store.set_window_dormant(should_be_dormant, cx);
    });
}

fn cancel_deep_dormancy_timer(cx: &mut App) {
    if cx.has_global::<AppRuntime>() {
        cx.update_global::<AppRuntime, _>(|runtime, _| {
            runtime.deep_dormancy_task = None;
        });
    }
}

fn schedule_deep_dormancy(cx: &mut App) {
    if !cx.has_global::<AppRuntime>() {
        return;
    }
    let task = cx.spawn(async move |cx| {
        cx.background_executor().timer(DEEP_DORMANCY_DELAY).await;
        cx.update(|cx| {
            transition_shallow_to_deep_dormancy(cx);
        });
    });
    cx.update_global::<AppRuntime, _>(|runtime, _| {
        runtime.deep_dormancy_task = Some(task);
    });
}

/// Transitions Stage 1 shallow tray dormancy (`SW_HIDE`) into Stage 2 deep headless dormancy
/// once [`DEEP_DORMANCY_DELAY`] elapses without user wakeup.
fn transition_shallow_to_deep_dormancy(cx: &mut App) {
    if !cx.has_global::<AppRuntime>() {
        return;
    }
    let window_to_close = {
        let runtime = cx.global_mut::<AppRuntime>();
        runtime.deep_dormancy_task = None;
        if runtime.explicit_exit
            || runtime.main_window_visible
            || !runtime.shallow_hidden_in_tray
            || runtime.waking_windowed
        {
            return;
        }
        runtime.shallow_hidden_in_tray = false;
        runtime.hiding_to_tray = true;
        runtime.active_window
    };

    if let Some(handle) = window_to_close {
        let removed = handle.update(cx, |_, window, _| {
            window.remove_window();
        });
        if removed.is_err() {
            cx.update_global::<AppRuntime, _>(|runtime, _| {
                runtime.active_window = None;
                runtime.hiding_to_tray = false;
            });
            cx.defer(enter_deep_tray_dormancy);
        }
    } else {
        cx.defer(enter_deep_tray_dormancy);
    }
}

/// Completes Stage 2 deep tray dormancy once zero GPUI windows remain open:
/// releases all window-scoped GPU resources (swap chain, DirectComposition target, texture
/// atlas, and mounted views), trims dormant engine caches, enables Windows EcoQoS + normal
/// priority, and flushes idle physical pages.
///
/// Note: once a windowed session has created the shared platform `DirectXDevices`, we keep it
/// warm instead of cycling `WindowingRequest::Headless` (`detach_gpu`) -> `Windowed` (`attach_gpu`),
/// because repeated `D3D11CreateDevice` calls leak ~100 driver worker threads and ~40 MB of
/// private commit per cycle on NVIDIA/DX11 drivers, whereas tearing down the window alone already
/// achieves `0 ms` CPU and ~5 MB working set with zero thread/memory growth across wake cycles.
/// Pure headless boot via `--start-in-tray` still starts with `WindowingRequest::Headless` so GPU
/// initialization is skipped completely (~1.9 MB WS, ~10 threads) until the first user wakeup.
fn enter_deep_tray_dormancy(cx: &mut App) {
    if !cx.has_global::<AppRuntime>() {
        return;
    }
    let store = {
        let runtime = cx.global_mut::<AppRuntime>();
        if runtime.explicit_exit
            || runtime.active_window.is_some()
            || runtime.main_window_visible
            || runtime.waking_windowed
        {
            return;
        }
        runtime.shallow_hidden_in_tray = false;
        runtime.deep_dormancy_task = None;
        runtime.deep_dormant_headless = true;
        runtime.store.clone()
    };

    store.update(cx, |store, _| {
        store.trim_dormant_memory();
    });
    loom_pal::power::set_background_mode(true);
    loom_pal::power::trim_working_set();

    // Trim working set a second time once `WindowsWindow::drop`'s async `DestroyWindow` finishes
    // releasing the swap chain, texture atlas, and DirectComposition surfaces.
    cx.spawn(async move |cx| {
        cx.background_executor()
            .timer(Duration::from_millis(200))
            .await;
        cx.update(|cx| {
            if cx.has_global::<AppRuntime>() {
                let runtime = cx.global::<AppRuntime>();
                if !runtime.explicit_exit
                    && runtime.active_window.is_none()
                    && !runtime.main_window_visible
                    && !runtime.waking_windowed
                {
                    loom_pal::power::trim_working_set();
                }
            }
        });
    })
    .detach();

    tracing::info!("Loom entered Stage 2 deep tray dormancy (window torn down, EcoQoS active)");
}

fn open_main_window(cx: &mut App) -> gpui_kit::Task<gpui_kit::Result<()>> {
    let (store, updater, route, settings) = {
        let runtime = cx.global_mut::<AppRuntime>();
        runtime.waking_windowed = true;
        let store = runtime.store.clone();
        let updater = runtime.updater.clone();
        let route = runtime.active_route;
        let settings = store.read(cx).settings().clone();
        (store, updater, route, settings)
    };
    #[cfg(debug_assertions)]
    let scroll_to_about = cx.update_global::<AppRuntime, _>(|runtime, _| {
        std::mem::take(&mut runtime.pending_open_about)
    });

    let options = build_window_options(&settings);
    let needs_post_frame = !cx.global::<AppRuntime>().post_frame_initialized;
    let updater_for_shell = updater.clone();
    let open_task = gpui_kit::open_window(options, cx, move |window, cx| {
        let initial_system_accent =
            apply_theme(settings.theme, settings.accent_color, Some(window), cx);
        if needs_post_frame {
            // Two-hop `on_next_frame`: first hop runs at Frame 0 start, second hop runs strictly
            // after Frame 0 has completed layout, paint, and swapchain presentation.
            window.on_next_frame(move |window, _cx| {
                startup_trace::mark("first_frame_begin");
                window.on_next_frame(move |_window, cx| {
                    startup_trace::mark("first_frame_painted");
                    initialize_post_frame_shell(cx);
                    schedule_startup_update_check(cx);
                });
            });
        }
        let shell = cx.new(|cx| {
            AppShell::new_with_accent(
                store,
                updater_for_shell,
                route,
                initial_system_accent,
                window,
                cx,
            )
        });
        #[cfg(debug_assertions)]
        if scroll_to_about {
            let weak_shell = shell.downgrade();
            window.on_next_frame(move |window, cx| {
                let _ = weak_shell.update(cx, |view, cx| {
                    view.open_about(window, cx);
                });
            });
        }
        shell
    });

    cx.spawn(async move |cx| {
        let res = open_task.await;
        cx.update(|cx| {
            if !cx.has_global::<AppRuntime>() {
                return res.map(|_| ());
            }
            match res {
                Ok((window_handle, _shell)) => {
                    let explicit_exit = cx.global::<AppRuntime>().explicit_exit;
                    if explicit_exit {
                        cx.update_global::<AppRuntime, _>(|runtime, _| {
                            runtime.waking_windowed = false;
                        });
                        let _ = window_handle.update(cx, |_, window, _| {
                            window.remove_window();
                        });
                        return Ok(());
                    }
                    cx.update_global::<AppRuntime, _>(|runtime, _| {
                        runtime.waking_windowed = false;
                        runtime.active_window = Some(window_handle);
                        runtime.main_window_visible = true;
                        runtime.shallow_hidden_in_tray = false;
                        runtime.deep_dormant_headless = false;
                        runtime.hiding_to_tray = false;
                        runtime.deep_dormancy_task = None;
                    });
                    Ok(())
                }
                Err(err) => {
                    cx.update_global::<AppRuntime, _>(|runtime, _| {
                        runtime.waking_windowed = false;
                    });
                    Err(err)
                }
            }
        })
    })
}

fn show_or_reopen_main_window(cx: &mut App) {
    if !cx.has_global::<AppRuntime>() {
        return;
    }

    cancel_deep_dormancy_timer(cx);

    let (existing, was_visible, waking_windowed, store) = {
        let runtime = cx.global::<AppRuntime>();
        if runtime.explicit_exit {
            return;
        }
        (
            runtime.active_window,
            runtime.main_window_visible,
            runtime.waking_windowed,
            runtime.store.clone(),
        )
    };

    // Always restore HIGH_PRIORITY_CLASS and clear EcoQoS before waking UI or sampling.
    loom_pal::power::set_background_mode(false);

    // Stage 1 instant wake path: main window is still mounted (hidden via SW_HIDE or minimized).
    if let Some(handle) = existing {
        loom_pal::window::restore_and_focus_main_window();
        let updated = handle.update(cx, |_, window, _| {
            window.activate_window();
        });
        if updated.is_ok() {
            cx.update_global::<AppRuntime, _>(|runtime, _| {
                runtime.main_window_visible = true;
                runtime.shallow_hidden_in_tray = false;
                runtime.deep_dormant_headless = false;
            });
            sync_dormancy(cx);
            if !was_visible {
                let _ = store.read(cx).dispatch_command(EngineCommand::ForceRefresh);
            }
            return;
        }
    }

    if waking_windowed {
        return;
    }

    // Stage 2 parallel wakeup pipeline:
    // Wake the fast-lane sampler and enqueue `ForceRefresh` BEFORE re-attaching GPU / creating
    // the window so fresh OS sampling overlaps completely with DirectX initialization.
    store.update(cx, |store, cx| {
        store.set_window_dormant(false, cx);
        let _ = store.dispatch_command(EngineCommand::ForceRefresh);
    });

    if cx.graphical_environment().is_none() {
        cx.update_global::<AppRuntime, _>(|runtime, _| {
            runtime.waking_windowed = true;
            runtime.deep_dormant_headless = false;
        });
        let attach_task =
            cx.request_windowing(WindowingRequest::Windowed(GraphicalEnvironment::detect()));
        cx.spawn(async move |cx| {
            let attach_res = attach_task.await;
            let open_task = cx.update(|cx| {
                if !cx.has_global::<AppRuntime>() {
                    return None;
                }
                if cx.global::<AppRuntime>().explicit_exit {
                    cx.update_global::<AppRuntime, _>(|runtime, _| {
                        runtime.waking_windowed = false;
                    });
                    return None;
                }
                match attach_res {
                    Ok(()) => Some(open_main_window(cx)),
                    Err(err) => {
                        cx.update_global::<AppRuntime, _>(|runtime, _| {
                            runtime.waking_windowed = false;
                        });
                        tracing::error!(
                            %err,
                            "failed to re-attach GPU from headless tray dormancy"
                        );
                        sync_dormancy(cx);
                        None
                    }
                }
            });
            let Some(open_task) = open_task else {
                return;
            };
            let open_res = open_task.await;
            cx.update(|cx| {
                if !cx.has_global::<AppRuntime>() || cx.global::<AppRuntime>().explicit_exit {
                    return;
                }
                match open_res {
                    Ok(()) => {
                        loom_pal::window::restore_and_focus_main_window();
                    }
                    Err(err) => {
                        tracing::error!(
                            %err,
                            "failed to reopen Loom window after GPU re-attach"
                        );
                        sync_dormancy(cx);
                    }
                }
            });
        })
        .detach();
    } else {
        let open_task = open_main_window(cx);
        cx.spawn(async move |cx| {
            let open_res = open_task.await;
            cx.update(|cx| {
                if !cx.has_global::<AppRuntime>() || cx.global::<AppRuntime>().explicit_exit {
                    return;
                }
                match open_res {
                    Ok(()) => {
                        loom_pal::window::restore_and_focus_main_window();
                    }
                    Err(err) => {
                        tracing::error!(%err, "failed to reopen Loom window from system tray");
                        sync_dormancy(cx);
                    }
                }
            });
        })
        .detach();
    }
}

fn handle_window_closed(cx: &mut App, closed_id: gpui_kit::WindowId) {
    if !cx.has_global::<AppRuntime>() {
        return;
    }

    let (matched, stay_in_tray) = {
        let runtime = cx.global_mut::<AppRuntime>();
        let matched = runtime
            .active_window
            .is_some_and(|handle| handle.window_id() == closed_id);
        if !matched {
            return;
        }
        runtime.active_window = None;
        runtime.main_window_visible = false;
        runtime.shallow_hidden_in_tray = false;
        runtime.deep_dormancy_task = None;
        let hiding = std::mem::take(&mut runtime.hiding_to_tray);
        let explicit_exit = runtime.explicit_exit;
        let has_tray = runtime.tray.is_some();
        let store = runtime.store.clone();
        let close_to_tray = store.read(cx).settings().close_to_tray;
        let stay_in_tray = !explicit_exit && has_tray && (close_to_tray || hiding);
        (matched, stay_in_tray)
    };

    if !matched {
        return;
    }

    if stay_in_tray {
        tracing::info!("Loom window closed to system tray; entering Stage 2 deep tray dormancy");
        sync_dormancy(cx);
        cx.defer(enter_deep_tray_dormancy);
    } else {
        quit_application(cx);
    }
}

/// Prepares and commits a platform privilege-switch broker handoff (blocking, run off the UI thread).
///
/// Returns `true` when the replacement broker is armed and waiting for this instance to exit.
pub(crate) fn prepare_and_commit_privilege_switch(restore_route: &str, elevated: bool) -> bool {
    loom_pal::admin::prepare_privilege_switch(restore_route, elevated)
        .and_then(loom_pal::admin::PreparedSwitch::commit)
        .is_ok()
}

/// Exits the current Loom instance cleanly so a prepared privilege-switch broker can take over.
pub(crate) fn quit_for_privilege_switch(cx: &mut App) {
    quit_application(cx);
}

/// Exits the current Loom instance cleanly so an already-launched update installer or portable
/// swap can complete without file locks or lingering tray icons.
pub(crate) fn quit_for_update(cx: &mut App) {
    quit_application(cx);
}

fn schedule_startup_update_check(cx: &mut App) {
    if !cx.has_global::<AppRuntime>() {
        return;
    }
    let updater = cx.global::<AppRuntime>().updater.clone();
    updater.update(cx, |u, cx| {
        u.schedule_startup_check_once(cx);
    });
}

fn quit_application(cx: &mut App) {
    if !cx.has_global::<AppRuntime>() {
        cx.quit();
        return;
    }

    let (store, active_window) = {
        let runtime = cx.global_mut::<AppRuntime>();
        runtime.explicit_exit = true;
        runtime.deep_dormancy_task = None;
        runtime.shallow_hidden_in_tray = false;
        runtime.deep_dormant_headless = false;
        runtime.waking_windowed = false;
        if let Some(signal) = runtime.hotkey_signal.take() {
            signal.close();
        }
        if let Some(signal) = runtime.activation_signal.take() {
            signal.close();
        }
        runtime.hotkey = None;
        runtime.tray = None;
        runtime.single_instance = None;
        runtime.main_window_visible = false;
        (runtime.store.clone(), runtime.active_window.take())
    };

    if let Some(handle) = active_window {
        let _ = handle.update(cx, |_, window, _| {
            window.remove_window();
        });
    }

    store.read(cx).coordinator().shutdown();
    cx.quit();
}

/// Attempts Stage 1 shallow hide (`SW_HIDE`) when the user clicks the window close button with
/// `close_to_tray` enabled.
///
/// Returns `true` when the window was hidden in Stage 1 (caller should cancel close via
/// `on_window_should_close -> false`), or `false` when the window should proceed to close
/// normally (either exiting or falling back to immediate teardown on platforms without `SW_HIDE`).
pub(crate) fn try_hide_main_window_on_close(cx: &mut App) -> bool {
    if !cx.has_global::<AppRuntime>() {
        return false;
    }
    let can_hide = {
        let runtime = cx.global::<AppRuntime>();
        !runtime.explicit_exit
            && runtime.tray.is_some()
            && runtime.store.read(cx).settings().close_to_tray
    };
    if !can_hide {
        return false;
    }
    if !loom_pal::window::hide_main_window() {
        return false;
    }

    cx.update_global::<AppRuntime, _>(|runtime, _| {
        runtime.main_window_visible = false;
        runtime.shallow_hidden_in_tray = true;
    });
    sync_dormancy(cx);
    schedule_deep_dormancy(cx);
    tracing::info!(
        delay_secs = DEEP_DORMANCY_DELAY.as_secs(),
        "Loom hidden to tray (Stage 1 shallow dormancy; instant wakeup)"
    );
    true
}

/// Records the active [`Route`] so reopening from the system tray restores the same page.
pub(crate) fn record_active_route(route: Route, cx: &mut App) {
    if cx.has_global::<AppRuntime>() {
        cx.update_global::<AppRuntime, _>(|runtime, _| {
            runtime.active_route = route;
        });
    }
}

/// Returns the active shell [`Route`] tracked by [`AppRuntime`], if initialized.
pub(crate) fn active_route(cx: &App) -> Option<Route> {
    if cx.has_global::<AppRuntime>() {
        Some(cx.global::<AppRuntime>().active_route)
    } else {
        None
    }
}

/// Updates the main window visibility state and reconciles engine dormancy.
///
/// Returns `true` when [`AppRuntime`] handled dormancy orchestration, or `false` in standalone tests.
pub(crate) fn set_main_window_visible(visible: bool, cx: &mut App) -> bool {
    if cx.has_global::<AppRuntime>() {
        if visible {
            cancel_deep_dormancy_timer(cx);
            loom_pal::power::set_background_mode(false);
        }
        cx.update_global::<AppRuntime, _>(|runtime, _| {
            runtime.main_window_visible = visible;
            if visible {
                runtime.shallow_hidden_in_tray = false;
                runtime.deep_dormant_headless = false;
            }
        });
        sync_dormancy(cx);
        true
    } else {
        false
    }
}

/// Updates localized tray menu strings and tooltip after a live language change.
pub(crate) fn refresh_localized_shell_chrome(cx: &mut App) {
    if cx.has_global::<AppRuntime>()
        && let Some(tray) = cx.global::<AppRuntime>().tray.as_ref()
    {
        tray.update_locale();
    }
}

/// Persists the current window bounds into `AppSettings::window_geometry` when changed.
pub(crate) fn persist_window_geometry(store: &Entity<UiStore>, window: &Window, cx: &mut App) {
    let bounds = window.window_bounds();
    let maximized = matches!(bounds, WindowBounds::Maximized(_));
    let rect = bounds.get_bounds();
    let width = f32::from(rect.size.width).round().max(MIN_WINDOW_WIDTH) as u32;
    let height = f32::from(rect.size.height).round().max(MIN_WINDOW_HEIGHT) as u32;
    let geometry = WindowGeometry {
        x: f32::from(rect.origin.x).round() as i32,
        y: f32::from(rect.origin.y).round() as i32,
        width,
        height,
        maximized,
    };
    if store.read(cx).settings().window_geometry == Some(geometry) {
        return;
    }
    store.update(cx, |store, cx| {
        let _ = store.update_settings(|s| s.window_geometry = Some(geometry), cx);
    });
}

/// Applies native Always-on-Top window z-order via [`loom_pal::window`].
pub(crate) fn apply_always_on_top(enabled: bool) {
    loom_pal::window::set_main_window_always_on_top(enabled);
}

/// Applies or clears the system-wide global wakeup hotkey live via [`GlobalHotkeyController`].
pub(crate) fn apply_global_hotkey(spec: Option<&str>, cx: &mut App) -> Result<(), PalError> {
    if !cx.has_global::<AppRuntime>() {
        return Ok(());
    }
    let runtime = cx.global_mut::<AppRuntime>();
    if let Some(controller) = runtime.hotkey.as_mut() {
        controller.set_hotkey(spec)
    } else {
        runtime.initial_hotkey = spec.map(str::to_owned);
        Ok(())
    }
}
