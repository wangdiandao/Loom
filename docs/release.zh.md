# 版本与发布

[English](release.md) | 中文

<a id="version-policy"></a>

## 版本策略

当前最新版本为 `0.1.2`。Workspace 内全部内部 Crate（`loom-types`、`loom-config`、`loom-pal-api`、`loom-pal-windows`、`loom-pal-macos`、`loom-pal-linux`、`loom-pal`、`loom-engine`、`loom-ui-kit` 与 `loom-app`）统一共享根清单 `[workspace.package]` 的语义化版本号，并将内部 Workspace 依赖精确锁定到同一版本。

兼容性承诺覆盖 `loom-config`（`CONFIG_CONTRACT_VERSION = "1.0"`、`CURRENT_SCHEMA_VERSION = 1`）、`loom-pal-api`（`PAL_API_CONTRACT_VERSION = 1`）以及已文档化的 Windows 安装程序与命令行行为：

- `1.0.0` 之前：向后兼容的缺陷修复、硬件传感器兼容修正、安全/依赖小版本更新与交互打磨递增 **patch**（`0.y.z -> 0.y.(z+1)`）；主要新特性、新增平台后端或配置/PAL 契约的破坏性变更递增 **minor**（`0.y.z -> 0.(y+1).0`，同时将 patch 归零）。若同一版本混合多种变更，按最高适用级别递增。
- `1.0.0` 及之后：遵循 [SemVer 2.0.0](https://semver.org/lang/zh-CN/)——配置 Schema 或公开 PAL 契约的不兼容变更递增 **major**，向后兼容的新功能与弃用递增 **minor**，向后兼容的缺陷修复与安全补丁递增 **patch**。
- 所有破坏性变更（包括 `1.0.0` 之前）均须在 [CHANGELOG.md](../CHANGELOG.md) 中明确记录迁移步骤。

<a id="changelog"></a>

## 变更日志与版本更新说明

面向用户的变更在 PR 合并时记入 [CHANGELOG.md](../CHANGELOG.md) 顶部的 `## Unreleased`，包括新功能、可感知修复、性能与防卡死改进、平台/工具链要求变化、打包调整与迁移说明。纯文档、仅 CI 调整或无用户可感知影响的内部重构不写入变更日志。条目按清晰的面向用户领域分组，简明概括影响并署明贡献者。

准备发版时：

1. 对照上一发布 tag 至今的完整提交核对 `Unreleased`。
2. 将条目移至 `## X.Y.Z - YYYY-MM-DD` 标题下，并在顶部保留空的 `## Unreleased` 节。
3. 从 `0.1.0` 之后的迭代版本起，以 `Changes since [vPREV](https://github.com/wangdiandao/Loom/releases/tag/vPREV).` 开头，并以 `### Contributors` 及 `**Full Changelog** [\`vPREV...vX.Y.Z\`](https://github.com/wangdiandao/Loom/compare/vPREV...vX.Y.Z)` 收尾。
4. `CHANGELOG.md` 中对应的 `## X.Y.Z - YYYY-MM-DD` 节正文将由 `.github/scripts/release.py` 校验并原样提取作为 GitHub Release 更新说明。

<a id="windows-packaging"></a>

## Windows 分发与打包

每次发布向 GitHub Releases 提供四项经校验的 Windows x64 发行产物：

- **`loom-<Version>-windows-x64-setup.exe`** —— 系统级 Unicode NSIS 安装程序（`packaging/windows/nsis/installer.nsi`）：
  - 以 `RequestExecutionLevel admin` 默认安装至 `C:\Program Files\Loom`，满足 `loom-pal-windows::install_guard` 的受保护目录 ACL 校验，支持启用可选的 IFEO 系统任务管理器替换与计划任务常驻管理员启动。
  - 支持英文与简体中文安装界面、开始菜单与可选桌面快捷方式、静默安装/卸载（`/S`）、静默原地升级自动重启（`/S /AUTOSTART`，先短暂轮询等待 Loom 优雅退出再按需回退 `taskkill /F`，安装完成后通过 `explorer.exe` 以交互用户标准令牌重新启动 Loom）、含 `EstimatedSize` 的系统「应用和功能」注册，以及保留原安装目录、用户配置与 IFEO/计划任务集成的原地升级。
  - 完整卸载删除 `loom-app.exe` 前自动调用 `--loom-taskmgr-uninstall` 与 `--loom-admin-uninstall`，确保不残留系统集成项。
- **`loom-<Version>-windows-x64-portable.zip`** —— 便携压缩包，包含 `loom-app.exe`、`LICENSE`、`README.md` 与 `CHANGELOG.md`。可执行文件静态链接 MSVC VC++ 运行时（`libcmt.lib` + `libvcruntime.lib`，保留系统自带动态 `ucrt.lib`）、启用 `/DEPENDENTLOADFLAG:0x800`，并内嵌 `assets/loom.ico` 与 `VS_VERSION_INFO` 版本信息资源。
- **`SHA256SUMS.txt`** —— 二进制发行产物（`setup.exe` 与 `portable.zip`）的小写 SHA-256 校验清单。
- **`update-manifest.json`** —— 由 `.github/scripts/release.py` 生成的 Schema v1 JSON 更新清单，包含版本号、发布日期、GitHub Release 链接、更新说明以及经校验的产物下载链接、字节大小与 SHA-256 摘要，供 Loom 内置更新器读取（`releases/latest/download/update-manifest.json`）。

本地打包命令（`packaging/windows/package-release.ps1`）：

```powershell
cargo build --locked --release -p loom-app
./packaging/windows/package-release.ps1 -Version 0.1.2 -Arch x64
```

若本机未安装 `makensis.exe` 且仅需便携 ZIP，可传入 `-SkipInstaller`。当配置 `WINDOWS_SIGN_PFX_BASE64` 与 `WINDOWS_SIGN_PFX_PASSWORD` Secret（映射为 `LOOM_SIGN_PFX_BASE64` / `LOOM_SIGN_PFX_PASSWORD`，本地亦可用 `LOOM_SIGN_CERT_PATH`）时自动执行 Authenticode 签名；未配置时安全跳过，且任何临时解码的 `.pfx` 文件都会在 `finally` 块中覆写归零并删除。

<a id="prepare-and-publish"></a>

## 准备与发布流程

1. **发布 PR**：在根 `Cargo.toml` 中更新 `[workspace.package].version` 与内部 Crate 依赖版本，刷新 `Cargo.lock`，整理 `CHANGELOG.md`，并同步更新 `docs/release.md` / `docs/release.zh.md` 中的当前版本号。
2. **CI 与桌面冒烟检查**：确认 `main` 上 `CI required` 全绿，并在 Windows 11 x64 本机完成桌面冒烟验证（冷启动、进程/性能/设置页渲染、托盘休眠与 PE 版本资源）。
3. **干跑验证（Dry run）**：在 `main` 上手动触发 [Release 工作流](../.github/workflows/release.yml)（`version = X.Y.Z`、`publish: false`）。工作流会通过 `.github/scripts/release.py` 校验清单与 `CHANGELOG.md`、编译 release 版 `loom-app.exe`、检查 PE `VS_VERSION_INFO`、构建 NSIS 安装包与便携 ZIP、生成并校验 `update-manifest.json`、在 `windows-latest` 上执行真实的静默安装与卸载冒烟测试，并上传全部发行产物供人工核验。
4. **正式发布（Publish）**：核验无误后在 `main` 上触发 [Release 工作流](../.github/workflows/release.yml)（`version = X.Y.Z`、`publish: true`）。工作流会强制确认 `main` 提交的 `CI required` 为绿灯，完成打包与 NSIS 静默装卸验证、校验 `SHA256SUMS.txt` 完整性、生成 `update-manifest.json`，在 `main` 上创建带附注的 `vX.Y.Z` tag，并发布附带版本更新说明与全部四项产物（`setup.exe`、`portable.zip`、`SHA256SUMS.txt` 与 `update-manifest.json`）的 GitHub Release（`vX.Y.Z`）。
