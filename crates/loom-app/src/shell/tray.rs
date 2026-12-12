//! System tray residency controller (`tray-icon`) enabling 0% GPU window destruction/reopen.

use std::cell::RefCell;
use std::collections::VecDeque;
use std::future::Future;
use std::pin::Pin;
use std::rc::{Rc, Weak};
use std::sync::Arc;
use std::task::{Context, Poll, Waker};

use loom_types::{PerformanceSlice, TrayMiniGraphMode};
use parking_lot::Mutex;
use tray_icon::menu::{Menu, MenuEvent, MenuItem, PredefinedMenuItem};
use tray_icon::{Icon, MouseButton, MouseButtonState, TrayIcon, TrayIconBuilder, TrayIconEvent};

use crate::i18n;
use crate::shell::brand_icon;
use crate::shell::tray_mini_graph::{
    TRAY_ICON_SIZE, format_tray_tooltip, render_tray_mini_graph_rgba,
};

const TRAY_MENU_SHOW_ID: &str = "loom.tray.show";
const TRAY_MENU_EXIT_ID: &str = "loom.tray.exit";

/// User interaction events emitted by the OS system tray icon or its context menu.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum TrayAction {
    /// Restore or reopen the main Loom desktop window.
    Show,
    /// Terminate the Loom application cleanly.
    Exit,
}

#[derive(Default)]
struct SignalState {
    queue: VecDeque<TrayAction>,
    waker: Option<Waker>,
    closed: bool,
}

/// Lock-light waker-backed async signal delivering [`TrayAction`]s directly onto the GPUI loop
/// with zero background threads and zero timer polling.
#[derive(Clone, Default)]
pub(crate) struct TrayEventSignal {
    inner: Arc<Mutex<SignalState>>,
}

impl TrayEventSignal {
    /// Pushes a [`TrayAction`] and wakes any awaiting GPUI foreground task immediately.
    pub(crate) fn push(&self, action: TrayAction) {
        let waker = {
            let mut state = self.inner.lock();
            if state.closed {
                return;
            }
            state.queue.push_back(action);
            state.waker.take()
        };
        if let Some(waker) = waker {
            waker.wake();
        }
    }

    /// Marks the signal closed so any awaiting loop exits cleanly.
    pub(crate) fn close(&self) {
        let waker = {
            let mut state = self.inner.lock();
            state.closed = true;
            state.waker.take()
        };
        if let Some(waker) = waker {
            waker.wake();
        }
    }

    /// Awaits the next [`TrayAction`], returning `None` once closed.
    pub(crate) fn next(&self) -> NextTrayAction {
        NextTrayAction {
            inner: Arc::clone(&self.inner),
        }
    }
}

/// Future returned by [`TrayEventSignal::next`].
pub(crate) struct NextTrayAction {
    inner: Arc<Mutex<SignalState>>,
}

impl Future for NextTrayAction {
    type Output = Option<TrayAction>;

    fn poll(self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<Self::Output> {
        let mut state = self.inner.lock();
        if let Some(action) = state.queue.pop_front() {
            return Poll::Ready(Some(action));
        }
        if state.closed {
            return Poll::Ready(None);
        }
        state.waker = Some(cx.waker().clone());
        Poll::Pending
    }
}

struct ActiveTrayState {
    tray_icon: TrayIcon,
    last_mode: TrayMiniGraphMode,
    last_perf_rev: u64,
}

thread_local! {
    static ACTIVE_TRAY: RefCell<Option<Weak<RefCell<ActiveTrayState>>>> = const { RefCell::new(None) };
}

/// Owns the native OS system tray icon and its localized context menu items.
pub(crate) struct TrayController {
    state: Rc<RefCell<ActiveTrayState>>,
    show_item: MenuItem,
    exit_item: MenuItem,
    signal: TrayEventSignal,
}

impl TrayController {
    /// Creates and registers the OS system tray icon on the main GUI thread.
    pub(crate) fn new() -> Result<(Self, TrayEventSignal), tray_icon::Error> {
        let show_item = MenuItem::with_id(TRAY_MENU_SHOW_ID, i18n::tr("tray.show"), true, None);
        let exit_item = MenuItem::with_id(TRAY_MENU_EXIT_ID, i18n::tr("tray.exit"), true, None);

        let menu = Menu::new();
        let _ = menu.append(&show_item);
        let _ = menu.append(&PredefinedMenuItem::separator());
        let _ = menu.append(&exit_item);

        let icon = build_embedded_loom_icon();
        let tray_icon = TrayIconBuilder::new()
            .with_tooltip(i18n::tr("tray.tooltip"))
            .with_icon(icon)
            .with_menu(Box::new(menu))
            .with_menu_on_left_click(false)
            .build()?;

        let signal = TrayEventSignal::default();

        let click_signal = signal.clone();
        TrayIconEvent::set_event_handler(Some(move |event| match event {
            TrayIconEvent::Click {
                button: MouseButton::Left,
                button_state: MouseButtonState::Up,
                ..
            }
            | TrayIconEvent::DoubleClick {
                button: MouseButton::Left,
                ..
            } => {
                click_signal.push(TrayAction::Show);
            }
            _ => {}
        }));

        let menu_signal = signal.clone();
        MenuEvent::set_event_handler(Some(Arc::new(move |event: MenuEvent| {
            match event.id().0.as_str() {
                TRAY_MENU_SHOW_ID => menu_signal.push(TrayAction::Show),
                TRAY_MENU_EXIT_ID => menu_signal.push(TrayAction::Exit),
                _ => {}
            }
        })));

        let state = Rc::new(RefCell::new(ActiveTrayState {
            tray_icon,
            last_mode: TrayMiniGraphMode::Off,
            last_perf_rev: 0,
        }));
        ACTIVE_TRAY.with(|slot| {
            *slot.borrow_mut() = Some(Rc::downgrade(&state));
        });

        Ok((
            Self {
                state,
                show_item,
                exit_item,
                signal: signal.clone(),
            },
            signal,
        ))
    }

    /// Re-applies localized strings to the tray tooltip and menu items after a live locale switch.
    pub(crate) fn update_locale(&self) {
        self.show_item.set_text(i18n::tr("tray.show"));
        self.exit_item.set_text(i18n::tr("tray.exit"));
        let state = self.state.borrow();
        let _ = state
            .tray_icon
            .set_tooltip(Some(format_tray_tooltip(state.last_mode, None)));
    }
}

impl Drop for TrayController {
    fn drop(&mut self) {
        ACTIVE_TRAY.with(|slot| {
            let mut guard = slot.borrow_mut();
            if guard
                .as_ref()
                .and_then(Weak::upgrade)
                .is_some_and(|rc| Rc::ptr_eq(&rc, &self.state))
            {
                *guard = None;
            }
        });
        self.signal.close();
        TrayIconEvent::set_event_handler(None::<fn(TrayIconEvent)>);
        MenuEvent::set_event_handler(None);
    }
}

/// Updates the active system tray icon on the main GUI thread using pure CPU rendering.
///
/// When `mode == TrayMiniGraphMode::Off`, restores Loom's embedded brand icon and default
/// tooltip; when non-`Off`, renders a crisp 32×32 RGBA8 sparkline icon directly on the CPU
/// without touching GPU/D3D11 resources.
pub(crate) fn update_active_tray_mini_graph(
    mode: TrayMiniGraphMode,
    perf: Option<&PerformanceSlice>,
    perf_rev: u64,
) {
    ACTIVE_TRAY.with(|slot| {
        let Some(rc) = slot.borrow().as_ref().and_then(Weak::upgrade) else {
            return;
        };
        let mut state = rc.borrow_mut();
        if mode == TrayMiniGraphMode::Off {
            if state.last_mode != TrayMiniGraphMode::Off {
                let _ = state.tray_icon.set_icon(Some(build_embedded_loom_icon()));
                let _ = state.tray_icon.set_tooltip(Some(i18n::tr("tray.tooltip")));
                state.last_mode = TrayMiniGraphMode::Off;
                state.last_perf_rev = perf_rev;
            }
            return;
        }

        if state.last_mode == mode && state.last_perf_rev == perf_rev && perf_rev > 0 {
            return;
        }

        let default_perf;
        let slice = match perf {
            Some(s) => s,
            None => {
                default_perf = PerformanceSlice::default();
                &default_perf
            }
        };
        let rgba = render_tray_mini_graph_rgba(mode, slice);
        let size = TRAY_ICON_SIZE as u32;
        if let Ok(icon) = Icon::from_rgba(rgba, size, size) {
            let _ = state.tray_icon.set_icon(Some(icon));
        }
        let _ = state
            .tray_icon
            .set_tooltip(Some(format_tray_tooltip(mode, Some(slice))));
        state.last_mode = mode;
        state.last_perf_rev = perf_rev;
    });
}

/// Generates a crisp 16x16 RGBA8 programmatic Loom tray emblem (zero external file assets).
fn build_embedded_loom_icon() -> Icon {
    const SIZE: u32 = 32;
    let rgba = brand_icon::render_loom_rgba(SIZE as usize);
    Icon::from_rgba(rgba, SIZE, SIZE).expect("embedded 32x32 RGBA icon dimensions are valid")
}

#[cfg(test)]
mod tests {
    use crate::shell::brand_icon::render_loom_rgba;

    #[test]
    fn embedded_tray_icon_has_exact_32x32_rgba_dimensions_and_visible_pixels() {
        let rgba = render_loom_rgba(32);
        assert_eq!(rgba.len(), 32 * 32 * 4);

        // Top-left corner is transparent (rounded), center pixels are opaque.
        assert_eq!(rgba[3], 0);
        let center_idx = (16 * 32 + 16) * 4;
        assert_eq!(rgba[center_idx + 3], 255);
    }
}
