//! Main desktop window shell (`AppShell`) with TitleBar search, structured query syntax help,
//! global keyboard shortcuts, Hold-`Ctrl` row-order freeze, shell tools menu, collapsible Sidebar,
//! route outlet, on-demand elevation notifications, and window visibility/close hooks.

mod chrome;
mod shortcuts;
#[cfg(test)]
mod tests;

use std::rc::Rc;
use std::sync::Arc;
use std::time::Duration;

use gpui_kit::component::button::{Button, ButtonVariants as _};
use gpui_kit::component::input::{InputEvent, InputState};
use gpui_kit::component::notification::Notification;
use gpui_kit::component::{ActiveTheme as _, WindowExt as _, h_flex, v_flex};
use gpui_kit::{
    AppContext as _, ClipboardItem, Context, Entity, FocusHandle, Focusable as _,
    InteractiveElement as _, IntoElement, KeyDownEvent, Modifiers, ModifiersChangedEvent,
    ParentElement as _, Render, RenderImage, Styled as _, Subscription, Task, Window,
    WindowVisibility, div,
};
use loom_types::{CapabilityFlags, LanguagePreference, ProcessKey, ThemePreference};
use loom_ui_kit::CachedSemanticColors;

use crate::bootstrap;
use crate::bridge::{
    UiCommandResultEvent, UiCommands, UiStore, UiStoreEvent, UpdateController,
    UpdateControllerEvent, apply_theme, system_accent_rgb,
};
use crate::features::{
    AppHistoryView, DetailsView, PerformanceView, ProcessesView, ServicesView, SettingsView,
    StartupView, UsersView,
};
use crate::i18n;
use crate::shell::brand_icon;
use crate::shell::diagnostic_summary::build_diagnostic_summary;
use crate::shell::dialogs::open_update_dialog;
use crate::shell::nav::{NavigationIntent, Route, ShellHandle};

/// Debounce interval for typing in the global TitleBar search box.
const SEARCH_DEBOUNCE_DURATION: Duration = Duration::from_millis(150);

/// Unique notification type tag for deduplicating on-demand elevation prompts.
struct ElevationNotice;

/// Optional shell hook invoked when [`NavigationIntent::OpenProcessInspector`] is dispatched.
///
/// Allows Stage 3B's `features::inspector` slice (or integration tests) to mount the Process
/// Inspector dialog/sheet without coupling `shell::window` to `features::inspector` prematurely.
pub(crate) type InspectorOpener =
    Rc<dyn Fn(ProcessKey, Entity<UiStore>, ShellHandle, &mut Window, &mut gpui_kit::App)>;

/// Mounted page entity owned by [`AppShell`].
///
/// Dropping on-demand views ([`ActivePage::Performance`], [`ActivePage::AppHistory`],
/// [`ActivePage::Startup`], [`ActivePage::Users`], [`ActivePage::Details`], or
/// [`ActivePage::Services`]) when switching away immediately releases their RAII
/// [`crate::bridge::ScopedMonitorLease`]s.
enum ActivePage {
    Processes(Entity<ProcessesView>),
    Performance(Entity<PerformanceView>),
    AppHistory(Entity<AppHistoryView>),
    Startup(Entity<StartupView>),
    Users(Entity<UsersView>),
    Details(Entity<DetailsView>),
    Services(Entity<ServicesView>),
    Settings(Entity<SettingsView>),
}

/// Top-level application view wrapped by `gpui-kit`'s `Root` layer.
pub(crate) struct AppShell {
    store: Entity<UiStore>,
    updater: Entity<UpdateController>,
    focus_handle: FocusHandle,
    route: Route,
    active_page: ActivePage,
    search_input: Entity<InputState>,
    search_debounce_task: Option<Task<()>>,
    syntax_help_open: bool,
    last_modifiers: Modifiers,
    last_locale: LanguagePreference,
    last_elevated: bool,
    last_system_accent: Option<(u8, u8, u8)>,
    semantic_colors: CachedSemanticColors,
    brand_icon: Option<Arc<RenderImage>>,
    pending_jump_process: Option<ProcessKey>,
    inspected_process: Option<ProcessKey>,
    inspector_opener: Option<InspectorOpener>,
    #[cfg(test)]
    search_input_bounds: std::rc::Rc<std::cell::Cell<gpui_kit::Bounds<gpui_kit::Pixels>>>,
    #[cfg(test)]
    titlebar_right_slot_bounds: std::rc::Rc<std::cell::Cell<gpui_kit::Bounds<gpui_kit::Pixels>>>,
    _subscriptions: Vec<Subscription>,
}

impl AppShell {
    /// Constructs a new [`AppShell`] positioned on `initial_route`.
    #[cfg(test)]
    pub(crate) fn new(
        store: Entity<UiStore>,
        initial_route: Route,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> Self {
        let updater = cx.new(|_| UpdateController::new_for_test(store.clone()));
        Self::new_with_accent(store, updater, initial_route, None, window, cx)
    }

    /// Constructs a new [`AppShell`] positioned on `initial_route`, reusing an already-queried
    /// Windows system accent color when available to avoid redundant startup DWM/registry reads.
    pub(crate) fn new_with_accent(
        store: Entity<UiStore>,
        updater: Entity<UpdateController>,
        initial_route: Route,
        initial_system_accent: Option<(u8, u8, u8)>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> Self {
        let initial_settings = store.read(cx).settings().clone();
        let initial_elevated = store.read(cx).snapshot().is_elevated;

        window.set_window_title(&i18n::tr("app.window_title"));

        let focus_handle = cx.focus_handle();
        let search_input = cx
            .new(|cx| InputState::new(window, cx).placeholder(i18n::tr("app.search_placeholder")));

        let mut subscriptions = Vec::with_capacity(6);

        // Subscribe to software update lifecycle events for CHANGELOG dialogs, toasts, and sidebar dot.
        subscriptions.push(cx.subscribe_in(
            &updater,
            window,
            |this, _updater, event: &UpdateControllerEvent, window, cx| match event {
                UpdateControllerEvent::StateChanged => {
                    cx.notify();
                }
                UpdateControllerEvent::ShowUpdateDialog(info) => {
                    tracing::info!(
                        version = %info.latest_version,
                        "opening update available dialog"
                    );
                    open_update_dialog(this.store.clone(), this.updater.clone(), window, cx);
                    cx.notify();
                }
                UpdateControllerEvent::NotifyUpToDate { latest_version } => {
                    let msg =
                        rust_i18n::t!("update.toast_up_to_date", version = latest_version.as_str())
                            .into_owned();
                    window.push_notification(Notification::success(msg), cx);
                }
                UpdateControllerEvent::NotifyCheckFailed { message } => {
                    let msg = rust_i18n::t!("update.toast_check_failed", error = message.as_str())
                        .into_owned();
                    window.push_notification(Notification::error(msg), cx);
                }
            },
        ));

        // Subscribe to TitleBar search input changes with ~150 ms debounce (instant clear).
        subscriptions.push(cx.subscribe_in(
            &search_input,
            window,
            |this, state, event: &InputEvent, window, cx| {
                if !matches!(event, InputEvent::Change | InputEvent::PressEnter { .. }) {
                    return;
                }
                let query = state.read(cx).value().to_string();
                if query.is_empty() || matches!(event, InputEvent::PressEnter { .. }) {
                    this.search_debounce_task = None;
                    UiCommands::set_search_query(&this.store, query, cx);
                    return;
                }
                let store = this.store.clone();
                this.search_debounce_task = Some(cx.spawn_in(window, async move |_this, cx| {
                    cx.background_executor()
                        .timer(SEARCH_DEBOUNCE_DURATION)
                        .await;
                    let _ = cx.update(|_window, cx| {
                        UiCommands::set_search_query(&store, query, cx);
                    });
                }));
            },
        ));

        // Subscribe to UiStore domain events (elevation notices, locale/settings changes).
        subscriptions.push(cx.subscribe_in(
            &store,
            window,
            |this, store, event: &UiStoreEvent, window, cx| match event {
                UiStoreEvent::ElevationRequired { command } => {
                    tracing::info!(?command, "surfacing on-demand elevation notification");
                    this.push_elevation_notification(window, cx);
                }
                UiStoreEvent::SettingsChanged => {
                    let next_locale = store.read(cx).settings().language;
                    if this.last_locale != next_locale {
                        this.last_locale = next_locale;
                        let placeholder = i18n::tr("app.search_placeholder");
                        this.search_input.update(cx, |state, cx| {
                            state.set_placeholder(placeholder, window, cx);
                        });
                        window.set_window_title(&i18n::tr("app.window_title"));
                    }
                    cx.notify();
                }
                UiStoreEvent::SnapshotUpdated(_) => {
                    let elevated = store.read(cx).snapshot().is_elevated;
                    if this.last_elevated != elevated {
                        this.last_elevated = elevated;
                        cx.notify();
                    }
                }
                UiStoreEvent::CommandFailed { command, message } => {
                    tracing::warn!(?command, %message, "surfacing command error notification");
                    window.push_notification(Notification::error(message.clone()), cx);
                }
                UiStoreEvent::SearchQueryChanged => {}
            },
        ));

        // Subscribe to structured command completion results (SHA-256 copy + window picker jump).
        subscriptions.push(cx.subscribe_in(
            &store,
            window,
            |this, _store, event: &UiCommandResultEvent, window, cx| match event {
                UiCommandResultEvent::FileSha256Computed { path, sha256, .. } => {
                    cx.write_to_clipboard(ClipboardItem::new_string(sha256.clone()));
                    let file_name = path
                        .file_name()
                        .and_then(|n| n.to_str())
                        .map(str::to_owned)
                        .unwrap_or_else(|| path.display().to_string());
                    let prefix: String = sha256.chars().take(12).collect();
                    let msg = rust_i18n::t!(
                        "processes.sha256_copied",
                        name = file_name.as_str(),
                        prefix = prefix.as_str()
                    )
                    .into_owned();
                    window.push_notification(Notification::success(msg), cx);
                }
                UiCommandResultEvent::WindowPicked(picked) => {
                    this.handle_window_picked(picked.as_ref(), window, cx);
                }
            },
        ));

        // Follow OS light/dark and accent changes automatically when System preference is active.
        let store_for_appearance = store.clone();
        subscriptions.push(window.observe_window_appearance(move |window, cx| {
            let (theme_pref, accent_pref) = {
                let s = store_for_appearance.read(cx).settings();
                (s.theme, s.accent_color)
            };
            if theme_pref == ThemePreference::System || accent_pref.is_system() {
                apply_theme(theme_pref, accent_pref, Some(window), cx);
            }
        }));

        // Release Hold-Ctrl row-order freeze on focus loss and sync OS accent color on re-focus.
        subscriptions.push(cx.observe_window_activation(window, |this, window, cx| {
            if !window.is_window_active() {
                this.last_modifiers = Modifiers::default();
                if this.store.read(cx).is_order_frozen() {
                    UiCommands::set_order_freeze(&this.store, false, cx);
                    cx.notify();
                }
            } else {
                let (theme_pref, accent_pref) = {
                    let s = this.store.read(cx).settings();
                    (s.theme, s.accent_color)
                };
                if accent_pref.is_system() {
                    let current_sys = system_accent_rgb();
                    if this.last_system_accent != Some(current_sys) {
                        this.last_system_accent = Some(current_sys);
                        apply_theme(theme_pref, accent_pref, Some(window), cx);
                    }
                }
            }
        }));

        // Pause fast-lane ticks while hidden/minimized (or trigger background perf-only ticks
        // when configured) and resume immediately upon restore.
        let store_for_visibility = store.clone();
        subscriptions.push(
            window.observe_window_visibility(move |visibility, _window, cx| match visibility {
                WindowVisibility::Hidden => {
                    if !bootstrap::set_main_window_visible(false, cx) {
                        store_for_visibility.update(cx, |store, cx| {
                            store.set_window_dormant(true, cx);
                        });
                    }
                }
                WindowVisibility::Visible => {
                    if !bootstrap::set_main_window_visible(true, cx) {
                        store_for_visibility.update(cx, |store, cx| {
                            store.set_window_dormant(false, cx);
                        });
                    }
                }
            }),
        );

        // Persist window geometry right before closing. When `close_to_tray` is active and the
        // platform supports hiding (`SW_HIDE`), enter Stage 1 shallow dormancy (`return false`)
        // for instant wakeup; after the idle window elapses, Stage 2 tears down the window and
        // detaches GPU/VSync cleanly.
        let store_for_close = store.clone();
        window.on_window_should_close(cx, move |window, cx| {
            bootstrap::persist_window_geometry(&store_for_close, window, cx);
            !bootstrap::try_hide_main_window_on_close(cx)
        });

        // Apply initial Always-on-Top state once the native window is mapped.
        let initial_topmost = initial_settings.always_on_top
            && store
                .read(cx)
                .snapshot()
                .capabilities
                .contains(CapabilityFlags::ALWAYS_ON_TOP);
        if initial_topmost {
            window.defer(cx, move |_window, _cx| {
                bootstrap::apply_always_on_top(true);
            });
        }

        let shell_handle = Self::make_shell_handle(cx);
        let active_page = Self::mount_route(
            &store,
            &updater,
            NavigationIntent::Navigate(initial_route),
            shell_handle,
            window,
            cx,
        );
        bootstrap::record_active_route(initial_route, cx);
        focus_handle.focus(window, cx);

        Self {
            store,
            updater,
            focus_handle,
            route: initial_route,
            active_page,
            search_input,
            search_debounce_task: None,
            syntax_help_open: false,
            last_modifiers: Modifiers::default(),
            last_locale: initial_settings.language,
            last_elevated: initial_elevated,
            last_system_accent: initial_system_accent,
            semantic_colors: CachedSemanticColors::new(),
            brand_icon: brand_icon::brand_titlebar_render_image(),
            pending_jump_process: None,
            inspected_process: None,
            inspector_opener: None,
            #[cfg(test)]
            search_input_bounds: std::rc::Rc::new(
                std::cell::Cell::new(gpui_kit::Bounds::default()),
            ),
            #[cfg(test)]
            titlebar_right_slot_bounds: std::rc::Rc::new(std::cell::Cell::new(
                gpui_kit::Bounds::default(),
            )),
            _subscriptions: subscriptions,
        }
    }

    #[cfg(test)]
    pub(crate) const fn current_route(&self) -> Route {
        self.route
    }

    /// Registers a shell-level callback for opening the Process Inspector UI when
    /// [`NavigationIntent::OpenProcessInspector`] is received.
    #[allow(dead_code)]
    pub(crate) fn set_inspector_opener(&mut self, opener: Option<InspectorOpener>) {
        self.inspector_opener = opener;
    }

    /// Returns the most recently targeted [`ProcessKey`] for [`NavigationIntent::JumpToProcess`].
    #[allow(dead_code)]
    pub(crate) const fn pending_jump_process(&self) -> Option<ProcessKey> {
        self.pending_jump_process
    }

    /// Consumes and clears any pending [`NavigationIntent::JumpToProcess`] target.
    #[allow(dead_code)]
    pub(crate) fn take_pending_jump_process(&mut self) -> Option<ProcessKey> {
        self.pending_jump_process.take()
    }

    /// Returns the currently inspected [`ProcessKey`] tracked by [`AppShell`], if any.
    #[allow(dead_code)]
    pub(crate) const fn inspected_process(&self) -> Option<ProcessKey> {
        self.inspected_process
    }

    /// Navigates to Settings and scrolls directly to the bottom About & Updates card.
    #[cfg(debug_assertions)]
    pub(crate) fn open_about(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        self.handle_intent(NavigationIntent::OpenAbout, window, cx);
    }

    fn make_shell_handle(cx: &Context<Self>) -> ShellHandle {
        let weak = cx.entity().downgrade();
        ShellHandle::new(move |intent, window, cx| {
            let _ = weak.update(cx, |shell, cx| {
                shell.handle_intent(intent, window, cx);
            });
        })
    }

    fn mount_route(
        store: &Entity<UiStore>,
        updater: &Entity<UpdateController>,
        intent: NavigationIntent,
        shell_handle: ShellHandle,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> ActivePage {
        let (route, highlight_details, filter_services_pid) = match intent {
            NavigationIntent::Navigate(route) => (route, None, None),
            NavigationIntent::JumpToProcess(_) => (Route::Processes, None, None),
            NavigationIntent::JumpToDetails(key) => (Route::Details, Some(key), None),
            NavigationIntent::JumpToServices(pid) => (Route::Services, None, Some(pid)),
            NavigationIntent::OpenProcessInspector(_) => (Route::Processes, None, None),
            NavigationIntent::OpenAbout => (Route::Settings, None, None),
        };
        match route {
            Route::Processes => {
                let store = store.clone();
                ActivePage::Processes(
                    cx.new(|cx| ProcessesView::new(store, shell_handle, window, cx)),
                )
            }
            Route::Performance => {
                let store = store.clone();
                ActivePage::Performance(cx.new(|cx| PerformanceView::new(store, window, cx)))
            }
            Route::AppHistory => {
                let store = store.clone();
                ActivePage::AppHistory(cx.new(|cx| AppHistoryView::new(store, window, cx)))
            }
            Route::Startup => {
                let store = store.clone();
                ActivePage::Startup(cx.new(|cx| StartupView::new(store, window, cx)))
            }
            Route::Users => {
                let store = store.clone();
                ActivePage::Users(cx.new(|cx| UsersView::new(store, shell_handle, window, cx)))
            }
            Route::Details => {
                let store = store.clone();
                ActivePage::Details(
                    cx.new(|cx| {
                        DetailsView::new(store, highlight_details, shell_handle, window, cx)
                    }),
                )
            }
            Route::Services => {
                let store = store.clone();
                ActivePage::Services(cx.new(|cx| {
                    ServicesView::new(store, filter_services_pid, shell_handle, window, cx)
                }))
            }
            Route::Settings => {
                let store = store.clone();
                let updater = updater.clone();
                ActivePage::Settings(cx.new(|cx| SettingsView::new(store, updater, window, cx)))
            }
        }
    }

    fn navigate_to(
        &mut self,
        route: Route,
        highlight_details: Option<ProcessKey>,
        filter_services_pid: Option<u32>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        if self.route == route {
            if let (Route::Details, ActivePage::Details(details)) = (route, &self.active_page)
                && highlight_details.is_some()
            {
                details.update(cx, |view, cx| {
                    view.set_highlighted_key(highlight_details, cx);
                });
            }
            if let (Route::Services, ActivePage::Services(services)) = (route, &self.active_page)
                && filter_services_pid.is_some()
            {
                services.update(cx, |view, cx| {
                    view.set_filter_pid(filter_services_pid, cx);
                });
            }
            return;
        }

        let intent = match (route, highlight_details, filter_services_pid) {
            (Route::Details, Some(key), _) => NavigationIntent::JumpToDetails(key),
            (Route::Services, _, Some(pid)) => NavigationIntent::JumpToServices(pid),
            _ => NavigationIntent::Navigate(route),
        };
        let shell_handle = Self::make_shell_handle(cx);
        self.route = route;
        self.active_page =
            Self::mount_route(&self.store, &self.updater, intent, shell_handle, window, cx);
        bootstrap::record_active_route(route, cx);
        self.sync_order_freeze_for_current_state(window, cx);
        cx.notify();
    }

    fn handle_intent(
        &mut self,
        intent: NavigationIntent,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        match intent {
            NavigationIntent::Navigate(route) => {
                self.navigate_to(route, None, None, window, cx);
            }
            NavigationIntent::JumpToProcess(key) => {
                self.pending_jump_process = Some(key);
                self.navigate_to(Route::Processes, None, None, window, cx);
                if let ActivePage::Processes(processes) = &self.active_page {
                    processes.update(cx, |view, cx| {
                        view.set_highlighted_key(Some(key), cx);
                    });
                }
                // Filter the Processes view to the picked PID so the target process is
                // immediately visible and selectable even across large process trees.
                let query = format!("pid:{}", key.pid);
                self.search_debounce_task = None;
                self.search_input.update(cx, |state, cx| {
                    state.set_value(query.clone(), window, cx);
                });
                UiCommands::set_search_query(&self.store, query, cx);
                cx.notify();
            }
            NavigationIntent::JumpToDetails(key) => {
                self.navigate_to(Route::Details, Some(key), None, window, cx);
            }
            NavigationIntent::JumpToServices(pid) => {
                self.navigate_to(Route::Services, None, Some(pid), window, cx);
            }
            NavigationIntent::OpenProcessInspector(key) => {
                self.inspected_process = Some(key);
                UiCommands::set_inspected_process(&self.store, Some(key), cx);
                let shell_handle = Self::make_shell_handle(cx);
                if let Some(opener) = self.inspector_opener.clone() {
                    opener(key, self.store.clone(), shell_handle, window, cx);
                } else {
                    crate::features::open_process_inspector_dialog(
                        key,
                        self.store.clone(),
                        shell_handle,
                        window,
                        cx,
                    );
                }
                cx.notify();
            }
            NavigationIntent::OpenAbout => {
                self.navigate_to(Route::Settings, None, None, window, cx);
                if let ActivePage::Settings(settings) = &self.active_page {
                    settings.update(cx, |view, cx| {
                        view.scroll_to_bottom(window, cx);
                    });
                }
            }
        }
    }

    fn handle_window_picked(
        &mut self,
        picked: Option<&loom_engine::PickedWindow>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let Some(picked) = picked else {
            window.push_notification(
                Notification::info(i18n::tr("processes.find_window_none")),
                cx,
            );
            return;
        };
        let title = if picked.window.title.trim().is_empty() {
            picked.window.class_name.as_ref()
        } else {
            picked.window.title.as_ref()
        };
        if let Some(key) = picked.process_key {
            self.handle_intent(NavigationIntent::JumpToProcess(key), window, cx);
            let msg = rust_i18n::t!(
                "processes.find_window_found",
                title = title,
                pid = picked.window.pid
            )
            .into_owned();
            window.push_notification(Notification::success(msg), cx);
        } else {
            let msg = rust_i18n::t!(
                "processes.find_window_not_live",
                title = title,
                pid = picked.window.pid
            )
            .into_owned();
            window.push_notification(Notification::warning(msg), cx);
        }
    }

    fn focus_search_input(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        self.search_input.focus_handle(cx).focus(window, cx);
        if self.store.read(cx).is_order_frozen() {
            UiCommands::set_order_freeze(&self.store, false, cx);
            cx.notify();
        }
    }

    fn apply_search_example(&mut self, example: &str, window: &mut Window, cx: &mut Context<Self>) {
        self.syntax_help_open = false;
        self.search_debounce_task = None;
        let query = example.to_owned();
        self.search_input.update(cx, |state, cx| {
            state.set_value(query.clone(), window, cx);
        });
        UiCommands::set_search_query(&self.store, query, cx);
        self.focus_search_input(window, cx);
        cx.notify();
    }

    fn clear_search_query(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        self.search_debounce_task = None;
        self.search_input.update(cx, |state, cx| {
            state.set_value(String::new(), window, cx);
        });
        UiCommands::set_search_query(&self.store, String::new(), cx);
        cx.notify();
    }

    fn copy_diagnostic_summary(&self, window: &mut Window, cx: &mut Context<Self>) {
        let store_ref = self.store.read(cx);
        let summary = build_diagnostic_summary(store_ref.snapshot(), store_ref.settings());
        cx.write_to_clipboard(ClipboardItem::new_string(summary));
        window.push_notification(
            Notification::success(i18n::tr("diag_summary.copied_title")),
            cx,
        );
    }

    fn push_elevation_notification(&self, window: &mut Window, cx: &mut Context<Self>) {
        let store = self.store.clone();
        let supports_relaunch = store
            .read(cx)
            .snapshot()
            .capabilities
            .contains(CapabilityFlags::ELEVATION_RELAUNCH);
        let current_route = self.route.as_str();
        let action_label = i18n::tr("uac.action");

        let mut notice = Notification::warning(i18n::tr("uac.message"))
            .id::<ElevationNotice>()
            .title(i18n::tr("uac.title"))
            .autohide(false);

        if supports_relaunch {
            notice = notice.action(move |_, _, cx| {
                let store = store.clone();
                Button::new("elevation-restart-as-admin")
                    .primary()
                    .label(action_label.clone())
                    .on_click(cx.listener(move |this, _, window, cx| {
                        UiCommands::relaunch_elevated(&store, current_route, cx);
                        this.dismiss(window, cx);
                    }))
            });
        }

        window.push_notification(notice, cx);
    }

    fn render_outlet(&self) -> gpui_kit::AnyElement {
        match &self.active_page {
            ActivePage::Processes(view) => view.clone().into_any_element(),
            ActivePage::Performance(view) => view.clone().into_any_element(),
            ActivePage::AppHistory(view) => view.clone().into_any_element(),
            ActivePage::Startup(view) => view.clone().into_any_element(),
            ActivePage::Users(view) => view.clone().into_any_element(),
            ActivePage::Details(view) => view.clone().into_any_element(),
            ActivePage::Services(view) => view.clone().into_any_element(),
            ActivePage::Settings(view) => view.clone().into_any_element(),
        }
    }
}

impl Render for AppShell {
    fn render(&mut self, window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let (bg, fg) = {
            let theme = cx.theme();
            (theme.background, theme.foreground)
        };
        let title_bar = self.render_title_bar(cx);
        let sidebar = self.render_sidebar(window, cx);
        let outlet = self.render_outlet();

        v_flex()
            .id("loom-app-shell-root")
            .track_focus(&self.focus_handle)
            .size_full()
            .bg(bg)
            .text_color(fg)
            .on_key_down(cx.listener(|this, event: &KeyDownEvent, window, cx| {
                this.handle_key_down(event, window, cx);
            }))
            .on_modifiers_changed(
                cx.listener(|this, event: &ModifiersChangedEvent, window, cx| {
                    this.handle_modifiers_changed(event, window, cx);
                }),
            )
            .child(title_bar)
            .child(
                h_flex()
                    .items_stretch()
                    .flex_1()
                    .min_h_0()
                    .w_full()
                    .child(sidebar)
                    .child(
                        div()
                            .flex_1()
                            .min_w_0()
                            .h_full()
                            .overflow_hidden()
                            .child(outlet),
                    ),
            )
    }
}
