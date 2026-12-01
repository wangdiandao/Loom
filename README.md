<p align="left">
  <img src="assets/loom-logo.svg" alt="Loom" width="56" height="56" />
</p>

# Loom

English | [中文](README.zh.md)

Loom is a native desktop Task Manager built with **Rust** and **GPUI Kit (`gpui-kit` / `gpui-component`)**. It currently targets **Windows (Windows 10/11 x64)**—covering the core monitoring, control, and diagnostic workflows of Windows 11 Task Manager while focusing on fast cold starts, low steady-state overhead, and resilience against hung windows or stalled storage devices—while keeping its engine and static Platform Abstraction Layer (PAL) decoupled so additional OS backends can be added in the future.

## Key highlights

- **Fast startup and anti-hang isolation.** Elevates process priority (`HIGH_PRIORITY_CLASS`) on entry to stay responsive under 100% CPU load, targets `< 50 ms` time to an interactive process table, and isolates slow disk, shell, and driver probes behind a bounded bulkhead with `300 ms` circuit breakers—without WMI, PDH, or cross-process blocking `GetWindowTextW` calls.
- **Low system footprint.** Runs without a multi-thread Tokio runtime, reuses sampling scratch buffers to avoid steady-state per-tick heap allocations (target `< 0.15%` CPU at a 1s cadence), caches DPI-matched application icons, redraws on demand at the refresh cadence, and releases GPU resources (`0%` GPU) via two-stage tray dormancy or headless `--start-in-tray` startup.
- **Full 8-view native desktop UI.** Composes `Processes`, `Performance`, `App History`, `Startup Apps`, `Users`, `Details`, `Services`, and `Settings` from standard `gpui-kit` (`gpui-component`) virtualized tables, `AreaChart`/`LineChart`/`Plot` views, trees, context menus, and dialogs, with live `en-US` / `zh-CN` switching and system-following or custom accent themes.
- **Standard-user launch with on-demand elevation.** Launches under standard user privileges without a startup UAC prompt, elevating only when acting on protected system processes, services, or opt-in Windows integrations (Task Scheduler persistent administrator startup and IFEO Task Manager replacement).
- **Cross-platform-ready architecture.** Enforces a unidirectional Cargo Workspace DAG with a headless core engine (`loom-engine`), frozen `loom-pal-api` v1 static traits (`PAL_API_CONTRACT_VERSION = 1`), and separate per-OS backend crates (`loom-pal-windows`, plus reserved compile-time stubs `loom-pal-linux` and `loom-pal-macos`).

## Installation (Windows x64)

Download the latest release from [GitHub Releases](https://github.com/wangdiandao/Loom/releases):

- **Installer (`loom-<version>-windows-x64-setup.exe`)**: Recommended. Installs per-machine into `C:\Program Files\Loom` via NSIS with Start Menu / optional Desktop shortcuts, Add/Remove Programs registration, and automatic uninstall cleanup of opt-in Task Manager replacement and scheduled admin startup entries. Per-machine `Program Files` installation is required to enable those privileged Windows integrations.
- **Portable (`loom-<version>-windows-x64-portable.zip`)**: Self-contained archive containing `loom-app.exe` (statically linked VC++ runtime; requires only Windows' built-in Universal CRT).
- **Checksums (`SHA256SUMS.txt`)**: Verify downloaded files before running:

```powershell
Get-FileHash .\loom-0.1.0-windows-x64-setup.exe -Algorithm SHA256
```

## Building from source

Requires Rust `1.100.0` or newer (matching `rust-toolchain.toml`) and Visual Studio Build Tools with the **Desktop development with C++** workload (MSVC + Windows 11 SDK):

```powershell
cargo build --locked --release -p loom-app
```

To package the NSIS installer, portable ZIP, and `SHA256SUMS.txt` locally (requires [NSIS](https://nsis.sourceforge.io/) `makensis.exe` in `PATH` or `Program Files`, or pass `-SkipInstaller` for portable ZIP only):

```powershell
./packaging/windows/package-release.ps1 -Version 0.1.0 -Arch x64
```

## Project documentation

- [Documentation index](docs/index.md)
- [Product design and specifications](docs/design.md)
- [System architecture](docs/architecture.md)
- [Development guide](docs/development.md)
- [Versioning and releases](docs/release.md)
- [Contributing](CONTRIBUTING.md)
- [Changelog](CHANGELOG.md)

## License

Loom is licensed under the **Apache License 2.0** (`Apache-2.0`). See [LICENSE](LICENSE).
