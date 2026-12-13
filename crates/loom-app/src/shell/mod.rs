//! Desktop window shell, navigation routing, shell dialogs, diagnostic summary, and system tray controller.

pub(crate) mod brand_icon;
pub(crate) mod diagnostic_summary;
pub(crate) mod dialogs;
pub(crate) mod nav;
pub(crate) mod tray;
pub(crate) mod tray_mini_graph;
pub(crate) mod window;

pub(crate) use nav::{Route, ShellHandle};
pub(crate) use tray::{TrayAction, TrayController, TrayEventSignal};
pub(crate) use window::AppShell;
