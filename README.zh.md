<p align="left">
  <img src="assets/loom-logo.svg" alt="Loom" width="56" height="56" />
</p>

# Loom

[English](README.md) | 中文

Loom 是一款基于 **Rust** 与 **GPUI Kit (`gpui-kit` / `gpui-component`)** 构建的原生桌面任务管理器。当前以 **Windows（Windows 10/11 x64）** 为支持目标，覆盖 Windows 11 任务管理器的核心监控、管控与诊断能力，重点解决冷启动慢、高负载卡顿以及未响应窗口或异常存储设备引发的启动阻塞问题；同时通过无头核心引擎与静态平台抽象层（PAL）保留跨平台扩展能力。

## 核心特性

- **快速冷启动与防阻塞隔离**：启动入口立即提升进程优先级（`HIGH_PRIORITY_CLASS`），在 100% CPU 负载下仍保持响应；首屏可交互目标为 `< 50 ms`。采用快慢双通道舱壁隔离与 `300 ms` 设备级超时熔断，不依赖 WMI 与 PDH，不跨进程调用同步窗口消息（如 `GetWindowTextW`），在存在未响应窗口、休眠机械盘、异常外置盘或断连网络盘时保持界面流畅。
- **低系统资源占用**：不引入多线程 Tokio 运行时，热路径复用采样缓冲区避免稳态逐周期堆分配（1s 刷新周期下目标 `< 0.15%` CPU），缓存按显示 DPI 匹配的应用图标，按刷新周期按需重绘，并通过托盘两级休眠与 `--start-in-tray` 无头静默启动在后台归零 GPU 占用（`0%` GPU）。
- **8 个完整原生桌面视图**：覆盖进程、性能、应用历史记录、启动应用、用户、详细信息、服务与设置，完全基于 `gpui-kit`（`gpui-component`）虚拟化表格、`AreaChart`/`LineChart`/`Plot`、树控件、右键菜单与对话框组合构建，支持 `zh-CN` / `en-US` 实时切换与跟随系统/自定义主题色。
- **普通权限启动与按需提权**：默认以普通用户权限启动，冷启动不弹出 UAC 确认框；仅在操作受保护进程、系统服务或启用可选 Windows 集成（任务计划常驻管理员启动、IFEO 替换系统任务管理器）时按需提权。
- **保留跨平台架构边界**：通过单向依赖 Cargo Workspace DAG 隔离无头核心引擎（`loom-engine`）、冻结的 `loom-pal-api` v1 静态契约（`PAL_API_CONTRACT_VERSION = 1`）与独立平台后端 Crate（`loom-pal-windows`，以及保留编译期契约校验的 `loom-pal-linux` 与 `loom-pal-macos` 占位桩）。

## 安装方式（Windows x64）

前往 [GitHub Releases](https://github.com/wangdiandao/Loom/releases) 下载最新版本：

- **安装版（`loom-<version>-windows-x64-setup.exe`）**：推荐。基于 NSIS 安装至系统级 `C:\Program Files\Loom` 目录，自动创建开始菜单快捷方式（可选桌面快捷方式）、注册系统「应用和功能」卸载项，并在完整卸载时自动清理可选的 IFEO 任务管理器替换与计划任务管理员启动项。启用上述高权限 Windows 系统集成要求安装于受管理员保护的目录（如 `Program Files`）。
- **便携版（`loom-<version>-windows-x64-portable.zip`）**：开箱即用的便携压缩包，内含静态链接 VC++ 运行时的 `loom-app.exe`（仅依赖系统内置 Universal CRT）。
- **校验清单（`SHA256SUMS.txt`）**：下载后可校验文件完整性：

```powershell
Get-FileHash .\loom-0.1.0-windows-x64-setup.exe -Algorithm SHA256
```

## 从源码构建

需要 Rust `1.100.0` 及以上版本（与 `rust-toolchain.toml` 一致）及 Visual Studio Build Tools（「使用 C++ 的桌面开发」工作负载，含 MSVC 与 Windows 11 SDK）：

```powershell
cargo build --locked --release -p loom-app
```

在本地打包 NSIS 安装程序、便携 ZIP 与 `SHA256SUMS.txt`（需在 `PATH` 或 `Program Files` 中安装 [NSIS](https://nsis.sourceforge.io/) `makensis.exe`，或传入 `-SkipInstaller` 仅生成便携 ZIP）：

```powershell
./packaging/windows/package-release.ps1 -Version 0.1.0 -Arch x64
```

## 项目文档

- [文档索引](docs/index.zh.md)
- [产品设计与功能规格](docs/design.zh.md)
- [系统架构](docs/architecture.zh.md)
- [开发指南](docs/development.zh.md)
- [版本与发布](docs/release.zh.md)
- [贡献指南](CONTRIBUTING.zh.md)
- [变更日志](CHANGELOG.md)

## 许可协议

Loom 采用 **Apache-2.0** 开源许可协议，详见 [LICENSE](LICENSE)。
