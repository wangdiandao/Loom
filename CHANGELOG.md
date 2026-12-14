# Changelog

See [versioning and releases](docs/release.md) for the versioning policy and release workflow.

## Unreleased

## 0.2.0 - 2026-12-14

Changes since [v0.1.6](https://github.com/wangdiandao/Loom/releases/tag/v0.1.6).

### Changed

- Upgraded the UI framework from `gpui-kit 0.12.0` (`gpui-fast 0.1.20`) to `gpui-kit 1.0.0` (`gpui-fast 0.1.23`), disabling the redundant default `gpui-pre` backend so Loom builds exclusively on `gpui-fast` (`component`, `assets`, `x11`), and adapted `loom-app` window startup and tray reopen flows to `gpui-kit 1.0`'s asynchronous `open_window` API.

### Contributors

- [@wangdiandao](https://github.com/wangdiandao)

**Full Changelog** [`v0.1.6...v0.2.0`](https://github.com/wangdiandao/Loom/compare/v0.1.6...v0.2.0)

## 0.1.6 - 2026-12-13

Changes since [v0.1.5](https://github.com/wangdiandao/Loom/releases/tag/v0.1.5).

### Added

- **Process security & protection visibility**: Added `ProcessProtectionInformation` (class `61`) detection to display Protected Process Light (`PPL`) badges and suppress futile UAC elevation prompts on kernel-protected processes, plus local offline Authenticode signature verification (`WinVerifyTrust` / `CryptCATAdmin*` with mandatory `WTD_CACHE_ONLY_URL_RETRIEVAL`, cached in the slow-lane executable asset cache) to distinguish verified signers from unverified PE `CompanyName`.
- **Interactive Find Window picker & process lifecycle highlights**: Added a **Find Window** crosshair picker (`WindowFromPoint` + `GetWindowThreadProcessId`) to locate and focus any visible desktop window's owning process, and an optional **Highlight new and terminated processes** toggle (brief green highlight for newly spawned processes and brief red ghost retention for exited processes).
- **Expanded process controls & persistent policy rules**: Added graceful asynchronous **Close window** (`PostMessageW(WM_CLOSE)`), **Restart process**, **I/O priority** (`ProcessIoPriority`) and **Page priority** (`ProcessPagePriority`) controls, local Windows CNG **Copy SHA-256** executable hashing with user-triggered external browser lookup links (VirusTotal / web search, zero background uploads), and persistent per-executable **Process Rules** (remembering CPU/I/O/Page priority, CPU affinity, EcoQoS, and user notes in `settings.toml` and auto-applying on launch).
- **On-demand 4-tab Process Inspector**: Added a lightweight, RAII `MonitorLease`-gated **Process Inspector** covering **General & Security**, **Threads** (with per-thread suspend/resume), **Network** (full-state TCP/UDP connection listing and single-connection TCP disconnect via `SetTcpEntry`), and **Modules & Open Files** (loaded DLLs and open file handles).
- **File lock Force Unlock Handle**: Added high-risk confirmation-gated **Force Unlock Handle** (`DuplicateHandle(..., DUPLICATE_CLOSE_SOURCE)`) to **Find file locks** and the Process Inspector, alongside an expanded blocking named-pipe `GrantedAccess` filter list for safer elevated handle scanning.
- **CPU Interrupts/DPC telemetry, manual Memory List Purge & optional Tray Mini-Graph**: Added live CPU **Interrupts & DPC** time metrics to **Performance -> CPU**, strictly manual confirmation-gated **Memory List Purge** (Standby List / Modified Page List / Empty Working Sets via `NtSetSystemInformation(SystemMemoryListInformation)`) to **Performance -> Memory**, and an optional CPU-only `16×16`/`32×32` `HICON` **Tray Mini-Graph** dynamic icon (default `Off`, zero GPU overhead when tray background performance sampling is enabled).

### Improved

- Added handle-free image path fallback via `NtQuerySystemInformation(SystemProcessIdInformation)` (class `88`) with cached NT volume-to-DOS drive mapping so protected and elevated processes retain accurate paths and icons without `OpenProcess`, and upgraded elevated fast-lane sweeps to `SystemFullProcessInformation` (class `148`) with automatic fallback to `SystemProcessInformation` (class `5`).

### Fixed

- Changed Hold-`Ctrl` from pausing all background sampling to freezing table row order across live tables (`Processes`, `Details`, `Users`, and `App History`) so real-time metrics and Performance charts continue refreshing normally while row ordering stays locked.

### Contributors

- [@wangdiandao](https://github.com/wangdiandao)

**Full Changelog** [`v0.1.5...v0.1.6`](https://github.com/wangdiandao/Loom/compare/v0.1.5...v0.1.6)

## 0.1.5 - 2026-12-08

Changes since [v0.1.4](https://github.com/wangdiandao/Loom/releases/tag/v0.1.4).

### Improved

- Dramatically accelerated startup process icon loading across the engine, Windows PAL, and UI:
  - Split slow-lane executable asset probes (`ProbeExeAsset`) onto a dedicated higher-priority channel ahead of queued background `ProbeProcess` jobs, eliminating startup head-of-line blocking for visible foreground applications.
  - Added a direct DPI-matched `PrivateExtractIconsW` fast path for local PE executables, replaced per-call `SHELL_ICON_LOCK` serialization with one-time Shell System Image List warmup, and skipped redundant small-icon queries on high-DPI displays in `loom-pal-windows`.
  - Added a crash-safe, zlib-compressed bounded disk LRU cache (`%LOCALAPPDATA%\Loom\cache\exe_assets_v1.bin`) validated by `(file_size, mtime)` and display icon DPI so warm restarts resolve previously seen local executable icons and version info in microseconds.
  - Raised `IconRenderCache::MAX_ICON_UPLOADS_PER_FRAME` from `6` to `16` so a full first-screen viewport lights up within 1–2 frames while preserving scroll frame-time budgeting.

### Contributors

- [@wangdiandao](https://github.com/wangdiandao)

**Full Changelog** [`v0.1.4...v0.1.5`](https://github.com/wangdiandao/Loom/compare/v0.1.4...v0.1.5)

## 0.1.4 - 2026-12-06

Changes since [v0.1.3](https://github.com/wangdiandao/Loom/releases/tag/v0.1.3).

### Improved

- Added Windows-native fallback icons (in-memory generic `.exe` icon via `SHGetFileInfoW`) and OS-locale display names (`系统空闲进程` / `内存压缩` on Simplified Chinese Windows, `系統閒置處理程序` / `記憶體壓縮` on Traditional Chinese Windows) for Windows kernel/minimal pseudo-processes (`System Idle Process`, `Memory Compression`, `System`, `Registry`) and inaccessible elevated processes inside `loom-pal-windows`.
- Bounded `WindowsServiceManager::list_services` indirect display-name string resolution to an end-to-end time and per-call cap so service enumeration stays responsive under heavy system load.

### Contributors

- [@wangdiandao](https://github.com/wangdiandao)

**Full Changelog** [`v0.1.3...v0.1.4`](https://github.com/wangdiandao/Loom/compare/v0.1.3...v0.1.4)

## 0.1.3 - 2026-12-06

Changes since [v0.1.2](https://github.com/wangdiandao/Loom/releases/tag/v0.1.2).

### Changed

- Moved the **Launch at startup** toggle into **Settings -> Privileges & Storage** (alongside **Run as administrator** and **Replace Windows Task Manager**) and removed its default subtitle line for a cleaner row layout matching sibling controls.

### Fixed

- Fixed missing process icons, publishers, and file descriptions under high process counts (> 256 live processes) or transient drive circuit-breaker trips by automatically backfilling cached processes with missing Level-2 executable assets on subsequent ticks, preventing `PalError::CircuitOpen` rejections from extending engine circuit-breaker cooldowns, and excluding `SHELL_ICON_LOCK` mutex wait time from Windows slow-lane per-probe timeout budgets.

### Contributors

- [@wangdiandao](https://github.com/wangdiandao)

**Full Changelog** [`v0.1.2...v0.1.3`](https://github.com/wangdiandao/Loom/compare/v0.1.2...v0.1.3)

## 0.1.2 - 2026-12-02

Changes since [v0.1.1](https://github.com/wangdiandao/Loom/releases/tag/v0.1.1).

### Added

- **Launch at startup (silent background tray)**: Added a **Launch at startup** toggle under **Settings -> General** that registers a per-user Windows `HKCU\...\Run` entry (`--start-in-tray`) without requiring UAC so Loom starts silently in the system tray at Windows sign-in. Respects Windows `StartupApproved` disabled state, detects stale executable paths for one-click repair, preserves `--start-in-tray` across persistent administrator startup handoffs and duplicate single-instance launches, and cleans up the entry on NSIS uninstall.

### Contributors

- [@wangdiandao](https://github.com/wangdiandao)

**Full Changelog** [`v0.1.1...v0.1.2`](https://github.com/wangdiandao/Loom/compare/v0.1.1...v0.1.2)

## 0.1.1 - 2026-12-01

Changes since [v0.1.0](https://github.com/wangdiandao/Loom/releases/tag/v0.1.0).

### Added

- **Settings About section**: Added an **About** section at the bottom of **Settings** displaying the Loom icon, application name, current version and installation-mode badge (`Installed` / `Portable` / `DevBuild`), manual **Check for updates** action, **Automatically check for updates** toggle, and an outline **GitHub** icon button linking to the repository, along with Settings keyboard scrolling and a TitleBar tools menu shortcut.
- **In-app software updates**: Added a zero-`tokio` Windows native updater powered by WinHTTP (with automatic OS proxy support and strict GitHub HTTPS host allowlisting) and Windows CNG SHA-256 verification against `update-manifest.json` published with each GitHub Release. Automatic checks run after first-frame paint (skipped in `--start-in-tray`), open a scrollable CHANGELOG update dialog with **Skip this version**, **Remind me later**, **Download update**, and an inline auto-check toggle, stream downloads with live progress/cancel inside the dialog, and apply verified updates via NSIS silent upgrade (`/S /AUTOSTART`) or atomic portable binary replacement.

### Changed

- Removed the redundant top-left **Administrator** badge from the window TitleBar when running elevated; current privilege status remains visible in **Settings -> Privileges & Storage**.

### Fixed

- Fixed elevated Windows process probing missing `LOCAL SERVICE`, `NETWORK SERVICE`, and hardened service/protected process user names and icons (`—`) by activating `SeDebugPrivilege` when elevated and falling back to a short-TTL circuit-broken `WTSEnumerateProcessesW` owner-SID cache for Protected Processes (PPL) and kernel processes.
- Fixed garbled Simplified Chinese component labels and descriptions in the Windows NSIS installer by passing `/INPUTCHARSET UTF8` to `makensis.exe` and adding a UTF-8 BOM to `packaging/windows/nsis/installer.nsi`.

### Contributors

- [@wangdiandao](https://github.com/wangdiandao)

**Full Changelog** [`v0.1.0...v0.1.1`](https://github.com/wangdiandao/Loom/compare/v0.1.0...v0.1.1)

## 0.1.0 - 2026-12-01

Initial public Windows release of **Loom Task Manager**, built with Rust and [GPUI Kit](https://github.com/longbridge/gpui-kit) (`gpui-kit 0.12.0`).

### Process and task management

- **Processes & Details views**: Switch between Windows-aligned categorized grouping (`Apps` / `Background processes` / `Windows processes`, including MSIX/UWP and executable identity grouping with window titles on expanded rows) and an anti-PID-reuse parent-child **Process Tree** view keyed by `(pid, create_time_100ns)`.
- **Responsive live tables**: 2D-virtualized tables with heatmap resource columns (`CPU`, `Memory`, `Disk`, `Network`, `GPU`), `Values` / `Percents` switching, customizable column order/width/visibility, Hold-`Ctrl` temporary freeze, sort deadband hysteresis, direct type-to-search with CJK IME support, and structured search queries (`OR ,`, `AND`, `!`/`-` negation, `pid:`, `user:`, `cpu:`, `mem:`, `status:`, and on-demand `:PORT`).
- **Process controls & export**: `Run new task` (with Browse picker and Admin checkbox), `End task`, bottom-up `End process tree`, `Efficiency mode (EcoQoS)`, `Suspend` / `Resume`, priority levels, multi-group CPU affinity (`> 64` logical processors), `Restart Explorer`, WebView2 host attribution, advisory resource-leak warnings, smart row/cell copy, and formula-safe UTF-8 BOM CSV export.

### Hardware performance monitoring

- **WMI/PDH-free real-time telemetry**: Dedicated **Performance** views for **CPU** (Overall and adaptive Logical Processors grid with `P`/`E`/`LP-E` core coloring and per-core kernel-time overlays), **Memory** (composition bar and raw SMBIOS specs), **Disk** (NVMe/SATA/HDD detection, drive letter mapping, active time, and transfer rates), **Network** (Ethernet/Wi-Fi stepped throughput and IPv4/IPv6 metadata), and **GPU** (`DXGI` + `D3DKMT` configurable `1`–`8` engine graphs, per-process VRAM/utilization, `D3` hybrid dGPU sleep gating without waking sleeping GPUs, and optional driverless `nvml.dll` board telemetry).
- **Classic and Smooth chart modes**: Choose between discrete `Classic` linear charts and Argus-inspired `Smooth` monotone cubic Hermite continuous-flow charts, with gap-aware history discontinuity handling and right-click `Copy summary`.
- **Elevated ETW disk & network telemetry**: Optional elevated single-thread real-time ETW sessions for physical Disk I/O (`Microsoft-Windows-Kernel-Disk`) and per-process Network (`Microsoft-Windows-Kernel-Network`), with clear non-elevated `Disk (I/O)` fallback labeling.

### System management and diagnostics

- **Services, Startup Apps, Users, and App History**: Manage Windows SCM services (start/stop/restart with bidirectional `Details` navigation), inspect and toggle Registry/Folder/UWP startup entries with `Last BIOS time`, expand WTS user-session process trees, and review cumulative App History—all gated by RAII `MonitorLease` so inactive views incur zero background polling.
- **Kernel diagnostics**: Analyze thread blocking graphs with **Wait Chain Traversal (`WCT`)**, capture cancellable atomic **MiniDumps** (`.DMP`), toggle **UAC virtualization**, attach the configured JIT debugger, inspect open file/directory locks via Restart Manager + elevated kernel handle scanning, and copy privacy-safe diagnostic summaries.

### Desktop experience and Windows integration

- **Fast startup and anti-hang isolation**: Launches as a native Windows GUI binary with `HIGH_PRIORITY_CLASS` priority boost, slow-I/O bulkhead isolation with `300 ms` per-device circuit breakers, zero-allocation native crash diagnostics, and `< 50 ms` cold-start architecture.
- **Two-stage tray dormancy & silent boot**: Shallow tray dormancy (`SW_HIDE`, `< 5 ms` instant wake within `20 s`) automatically transitions to deep dormancy (releasing window/GPU surfaces, trimming caches/working set, and applying `EcoQoS` for `0%` GPU / `0 ms` CPU); supports `--start-in-tray` (`--minimized`) headless silent startup and configurable background performance sampling while in tray.
- **Theming, localization & privileged integrations**: Live `en-US` and `zh-CN` switching, Light/Dark/System themes with Windows DWM system-following or custom `#RRGGBB` accent colors (WCAG AA contrast enforced), global wakeup hotkey, and opt-in **Run as administrator** (Task Scheduler) and **Replace Windows Task Manager** (IFEO with WAL recovery journal and native fallback) guarded by installation-path ACL verification.

### Packaging and platform requirements

- **Requirements**: Windows 10/11 x64 (built with `gpui-kit 0.12.0` and Rust `1.100.0`).
- **Distribution**:
  - `loom-0.1.0-windows-x64-setup.exe` — Per-machine Unicode NSIS installer (English & Simplified Chinese, `C:\Program Files\Loom`, silent `/S` support, automatic uninstall cleanup of Task Manager replacement and admin startup hooks).
  - `loom-0.1.0-windows-x64-portable.zip` — Self-contained portable archive with statically linked VC++ runtime, `/DEPENDENTLOADFLAG:0x800` DLL hardening, embedded application icon, and PE `VS_VERSION_INFO` metadata.
  - `SHA256SUMS.txt` — SHA-256 verification manifest.
- **Frozen contracts**: Establishes `loom-config` v1 (`CONFIG_CONTRACT_VERSION = "1.0"`) and `loom-pal-api` v1 (`PAL_API_CONTRACT_VERSION = 1`), preserving cross-platform PAL boundaries for future OS backends.

### Contributors

- [@wangdiandao](https://github.com/wangdiandao)
