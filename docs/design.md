# Product design and specifications

English | [中文](design.zh.md)

This specification defines Loom's native desktop product scope, interaction principles, view specifications, and explicit non-goals across all 8 views built on GPUI Kit (`gpui-kit` / `gpui-component`). Loom currently targets **Windows (Windows 10/11 x64)** while keeping UI and engine boundaries decoupled from platform specifics so other OS backends can plug in cleanly.

<a id="part-1-feature-scope-and-non-goals"></a>

## Part 1: Feature scope and explicit non-goals

### 1. Global shell, OS integration & startup experience

| Feature | Design & Implementation |
| --- | --- |
| Window titlebar & centered global search | `TitleBar` + debounced `.cleanable(true)` `Input` supporting structured queries (`OR ,`, `AND`, `!`/`-` negation, `pid:`, `user:`, `cpu:`, `mem:`, `status:`, on-demand `:PORT`) across table views. |
| Collapsible left navigation rail | `Sidebar` with expanded labels / compact icon rail and `Settings` pinned in `SidebarFooter`. |
| Standard-user `< 50 ms` launch target + on-demand UAC elevation | Launches without a startup UAC prompt; `ElevationRequired` triggers a non-blocking `Notification` with an elevated relaunch action restoring the active route. |
| Light / Dark / System theme & accent color system | Live `gpui-kit` theme engine; accent color defaults to following the Windows DWM system accent and supports custom `#RRGGBB` hex colors & presets with automatic WCAG AA contrast enforcement. |
| Bilingual UI (`zh-CN` / `en-US`) | Live `rust-i18n` localization across views, context menus, and system tray menus. |
| Resident system tray & two-stage dormancy | Closing to tray enters shallow dormancy first (`SW_HIDE` + paused sampling for instant `< 5 ms` wake within 20 s), then transitions to deep dormancy (window/swap-chain/atlas teardown + dormant engine memory trim + Windows EcoQoS & working-set trim for `0% GPU` / `0 ms` CPU); supports `--start-in-tray` (`--minimized`) headless zero-GPU boot (`WindowingRequest::Headless`). |
| `Run new task` dialog | `Dialog` + `Input` (with history) + `Browse...` + Admin `Checkbox`; invokes `ShellExecuteExW("runas")` when elevated is checked and de-elevates via the desktop shell token when running elevated without Admin checked. |
| Global wakeup hotkey | Configurable single shortcut to summon and focus Loom from anywhere. |
| In-app software updates & About | Post-first-frame automatic startup checks against GitHub Releases `update-manifest.json` (skipped in `--start-in-tray`), manual checks from Settings **About**, scrollable CHANGELOG `Dialog` with `Skip this version` / `Remind me later` / `Download update`, in-dialog streaming download progress with SHA-256 verification, and in-place NSIS silent upgrade or portable atomic binary swap. |

### 2. Processes, Details, Performance & management views

| View | Core Capabilities |
| --- | --- |
| **Processes** | Three-tier grouping (`Apps` / `Background processes` / `Windows processes`, matching Windows multi-process app identity grouping with window titles on expanded rows) + one-click parent-child `Process Tree` toggle; status badges (`Efficiency mode`, `Suspended`, `Not responding`); heatmap resource columns (`CPU`, `Memory`, `Disk` / `Disk (I/O)`, `Network`, `GPU`) with `Values` / `Percents` switching; customizable columns persisted in `settings.toml`; `End task`, `Efficiency mode (EcoQoS)`, `Suspend` / `Resume`, `Restart Explorer`, `Find file locks`, WebView2 host attribution, leak warnings, CSV export, and cross-view navigation. |
| **Performance** | Resizable split layout with 60s device sparklines and five hardware views without WMI/PDH: **CPU** (Overall & adaptive Logical Processors grid with `P`/`E`/`LP-E` core coloring and per-core kernel-time overlays), **Memory** (usage chart, 4-segment bar, raw `SMBIOS` specs), **Disk 0..N** (drive letters, NVMe/SATA/HDD detection, active time & transfer charts with `300 ms` circuit breakers), **Ethernet / Wi-Fi** (stepped throughput & IPv4/IPv6), and **GPU 0..N** (`DXGI` + `D3DKMT` configurable `1`–`8` engine graphs, dedicated/shared VRAM, `D3` sleep gating, optional driverless `nvml.dll` telemetry). |
| **Details** | Full-column virtualized table + `Process Tree` toggle (`PID`, `Status`, `User`, `CPU`, `CPU time`, `Memory (private working set)`, `Working set`, `Working set delta`, `Commit size`, `Priority`, `Handles`, `Threads`, `Platform` including `ARM64EC`, `UAC virtualization`, `Elevated`, `Dedicated GPU memory`, `Publisher`, `Description`, `Image path name`, `Command line`); bottom-up `End process tree`, `Set priority`, multi-group `Set affinity`, `Analyze wait chain (WCT)`, `Create memory dump file`, `UAC virtualization`, `Attach debugger`, and `Go to service(s)`. |
| **Services** | Lease-gated Windows SCM table (`Name`, `PID`, `Description`, `Status`, `Group`), `Start` / `Stop` / `Restart`, `Open Services`, and bidirectional `Go to details` navigation. |
| **Startup Apps** | `Last BIOS time`, icon + localized `Name`/`Publisher`/`Status`/`Startup impact` aggregated from Registry `Run`/`StartupApproved`, Startup folders, and UWP/MSIX `StartupTask`, with `Enable`/`Disable`, `Properties`, and `Open file location`. |
| **Users** | Lease-gated WTS session totals (CPU/Memory/Disk/Network), expandable per-session process trees, `Disconnect`, and `Manage user accounts`. |
| **App History** | Lease-gated cumulative `CPU time`, `Network`, and `Metered network` heatmap table with collection start date and `Delete usage history`. |
| **Settings** | Inline sections for **General**, **Performance** (update speed, tray background performance sampling, `Classic` / `Smooth` chart mode), **Processes & Diagnostics**, **Window Management** (`When closing window` dropdown, `Always on top`, global hotkey), **Appearance & Language**, **Privileges & Storage** (Windows-only persistent admin startup, silent launch at startup, and IFEO Task Manager replacement guarded by protected-directory checks), and **About** (project identity, GitHub link, version & install-kind badge, manual update check, and automatic update check toggle). |

<a id="explicit-non-goals"></a>

### 3. Explicit non-goals

The following items from Windows Task Manager are intentionally excluded to preserve startup speed (`< 50 ms` target), simplicity, and focus:

- **Microsoft `Provide feedback` menu items & header button**: OS-coupled Feedback Hub launcher.
- **Legacy Win8/Win10 `Fewer details` chromeless mini-mode**: Hides navigation and increases accidental actions; replaced by the collapsible `Sidebar` and responsive columns.
- **Startup splash screen / skeleton spinner**: Loom targets rendering the first interactive process table directly in `< 50 ms`.
- **Live kernel memory dump multi-option configuration**: Niche multi-GB kernel debugging workflow outside daily task management.

<a id="part-2-native-product-and-ui-design"></a>

## Part 2: Native desktop product and UI design

### 1. Interaction principles

- **Component composition without custom drawing**: Tables, sparklines, multi-series charts, wait-chain trees, context menus, and dialogs compose standard `gpui-kit` (`gpui-component`) widgets.
- **Stable selection anchoring**: Under dynamic CPU/network sorting, row order changes every tick. Loom binds row selection, `Delete` shortcuts, and open context menus to **`ProcessKey (PID, CreateTime)`**, avoiding accidental actions against the wrong process when rows reorder.
- **Inline controls first, scoped modals when needed**: Preferences apply inline immediately; modal `Dialog`s are reserved for `Run new task`, `Set affinity`, `Analyze wait chain`, `Find file locks`, `Update available`, and destructive confirmations. Elevation prompts appear as non-blocking bottom-right `Notification`s.
- **Live data and lease-gated polling**: Views do not display static placeholder data; `Services`, `Startup Apps`, `Users`, `App History`, per-core CPU grids, and elevated process network ETW poll only while holding an active `MonitorLease`.

### 2. Information architecture (8-view layout)

```mermaid
flowchart LR
    Shell["Loom Window (TitleBar Global Search + Collapsible Sidebar + Contextual Toolbar)"]
    Shell --> V1["1. Processes (Grouped / Process Tree)"]
    Shell --> V2["2. Performance (CPU / Memory / Disk / Network / GPU)"]
    Shell --> V3["3. App History"]
    Shell --> V4["4. Startup Apps"]
    Shell --> V5["5. Users"]
    Shell --> V6["6. Details (Full Table / Process Tree)"]
    Shell --> V7["7. Services"]
    Shell --> V8["8. Settings (Pinned to Sidebar Footer)"]
```

### 3. Key view specifications

1. **Processes**:
   - Header bar includes a compact icon-only `Grouped` ↔ `Process Tree` view switcher with hover tooltips on the left and `Run new task`, `End task`, formula-safe UTF-8 BOM CSV export, `Restart Explorer`, and `Find file locks` actions on the right (`Efficiency mode` and `Suspend` / `Resume` are toggled via the row context menu).
   - Supports structured global search (`OR ,`, `AND` space, `!`/`-` negation, `pid:`, `user:`, `cpu:`, `mem:`, `status:`, plus on-demand slow-lane `:PORT` lookup), Hold-`Ctrl` row-order freeze (locks table row ordering across live tables while metrics keep updating in real time, with a stable top-right TitleBar indicator that never shifts the centered search box), WebView2 host attribution (`msedgewebview2.exe` grouped under its host app), optional hiding of core Windows system processes, and zero-syscall advisory leak warning indicators (Handles / Children / Orphans).
   - Table headers support drag-to-resize column borders, horizontal drag-to-reorder columns, and a right-click context menu (`Hide column`, `Select columns...`, `Resource values >`, `Reset default columns`) to toggle Processes-specific columns persisted in `settings.toml`. The Name column renders cached DPI-matched icons, display names, and tree expanders; the Status column renders compact icon-only badges with hover tooltips; resource columns display subtle heatmap shading (including pure `D3DKMT` per-process GPU and optional elevated-only ETW physical Disk & Network).
2. **Details**:
   - Table headers support column resizing, drag-to-reorder, formula-safe CSV export, and a right-click context menu (`Hide column`, `Select columns...`, `Reset default columns`) managing Details-specific diagnostic columns persisted in `settings.toml`.
   - Row context menus include `Suspend` / `Resume`, `Set priority`, `Set affinity`, `Analyze wait chain`, `Create memory dump file`, `UAC virtualization`, `Attach debugger`, and `Go to service(s)`.
3. **Performance**:
   - Resizable split layout (`h_resizable`): left rail lists hardware devices with gap-aware 60s sparklines and open-time stable Disk/Network ordering (`merge_stable_order`); right pane displays device header and hardware model string. CPU graph mode (`Overall` / `Logical processors`) and `Show kernel times` toggles live in the right-click context menu (rendering kernel-time overlays in both Overall and per-core Logical Processors views); GPU provides a top dropdown selecting `1`–`8` engine graph panes.
   - Interactive plots support both `Classic` discrete linear stepping (`AreaChart`) and an Argus-inspired `Smooth` monotone cubic Hermite continuous-flow mode (`gpui-kit::component::plot::Plot`) with smooth stepped ceilings (`stepped_throughput_ceiling` / `stepped_network_ceiling`), gap-aware discontinuity curves, adaptive logical-core grid (`compute_core_grid_layout` with `8%` resize hysteresis, `Full`/`Short`/`Hidden` headers, and distinct `P`/`E`/`LP-E` hybrid core colors), smart active GPU engine selection (`select_active_gpu_engines` respecting user `Select` overrides), honest `Sleeping (D3)` / `—` readouts for D3-asleep discrete GPUs, right-click `Copy summary` clipboard action with confirmation `Notification`, and a two-column metric grid below.
4. **Settings, About & Software Updates, and System Tray**:
   - Inline Settings organizes preferences into clear sections: **General** (Default start page), **Performance** (Real-time update speed, Background performance sampling cadence in tray — `Off` / `Low (4 s)` / `Medium (2 s)` / `Standard (1 s)`, strictly performance-only with zero process enumeration in tray, clearing performance charts on reopen when `Off` — and Performance chart mode `Classic` / `Smooth`), **Processes & Diagnostics** (`Group WebView2 helpers under host app`, `Show resource leak warnings`, `Hide Windows system processes by default`), **Window Management** (`Always on top`, `When closing window` dropdown — `Exit application` / `Hide to system tray` — and Global wakeup hotkey), **Appearance & Language** (Light/Dark/System theme, accent color system with `Follow system accent color`, preset swatches, and `ColorSelect` supporting palette/HSLA/`#RRGGBB`, and `zh-CN`/`en-US` language switching), **Privileges & Storage** (Windows-only `Run as administrator` persistent elevation switch, `Launch at startup` silent background tray switch registering a per-user `HKCU\...\Run` entry with `--start-in-tray` and zero UAC while respecting `StartupApproved` disabled state and stale-path repair, and `Replace Windows Task Manager` switch with `Open Windows Task Manager` fallback; enabling either privileged toggle verifies protected installation directory at click time and opens an informative `Dialog` warning while keeping the switch off if unprotected), and **About** pinned at the bottom (project icon, `Loom Task Manager` name, clickable GitHub repository link, current version & install-kind badge — `Installed` / `Portable` / `DevBuild` — `Check for updates` button with live status feedback, and `Automatically check for updates` toggle).
   - Automatic startup update checks are scheduled strictly after first-frame paint (preserving the `< 50 ms` cold-start budget), skipped during `--start-in-tray` headless silent boot, and respect both `auto_check_updates` and `skipped_update_version`. Manual checks from Settings **About** always run (even for a previously skipped version) and surface up-to-date or error feedback cleanly. When a newer SemVer release is found, Loom opens an **Update available** `Dialog` displaying a scrollable CHANGELOG (`notes_zh` / `notes_en` / `notes` fallback), an inline `[✓] Automatically check for updates` checkbox, and `[Skip this version]` / `[Remind me later]` / `[Download update]` actions. Choosing `Download update` transitions the dialog to an in-place streaming progress view (progress bar, transferred/total bytes, speed, and cancel button), performs mandatory SHA-256 verification before applying, and then hands off cleanly to either silent NSIS in-place upgrade (`/S /AUTOSTART`) for installed builds or atomic running-binary replacement for portable builds (`DevBuild` directs users to the GitHub Release page instead of overwriting `target/`).
   - Keyboard navigation supports `Ctrl+F` (focus search), `Ctrl+1..8` (switch pages), `F5` (force refresh), `Space` (toggle pause), and Hold-`Ctrl` row-order freeze (freezes displayed sort order in live tables while data continues refreshing); the resident system tray uses two-stage dormancy (instant shallow wakeup within `20 s`, then deep dormancy releasing window/swap-chain surfaces, trimming dormant caches, and enabling EcoQoS + working-set trim for `0% GPU` / `0 ms` CPU) and supports `--start-in-tray` (`--minimized`) pure headless silent boot.
5. **Cross-view navigation**:
   - `Go to details` from `Processes` or `Services` activates `Details` and scrolls the target `ProcessKey` into view; `Go to service(s)` from `Details` activates `Services` filtered/highlighted to all services sharing that host `PID`.
6. **Run new task & diagnostic dialogs**:
   - `Run new task` supports Enter-to-run, recent command history, native `Browse...` file picker, de-elevated shell-token launch when Loom runs elevated without admin checked, and administrative elevation checkbox.
   - `Analyze wait chain` renders thread/process blocking chains inside a `Tree` with direct termination support for blocking targets; `Find file locks` queries Restart Manager (`rstrtmgr.dll`) supplemented when elevated by kernel handle scanning to display processes locking a target file or directory.
