# Versioning and releases

English | [中文](release.zh.md)

<a id="version-policy"></a>

## Version policy

The latest release is `0.1.0`. All workspace crates (`loom-types`, `loom-config`, `loom-pal-api`, `loom-pal-windows`, `loom-pal-macos`, `loom-pal-linux`, `loom-pal`, `loom-engine`, `loom-ui-kit`, and `loom-app`) share a single version in the root `[workspace.package]` and pin internal workspace dependencies to that exact version.

Compatibility covers `loom-config` (`CONFIG_CONTRACT_VERSION = "1.0"`, `CURRENT_SCHEMA_VERSION = 1`), `loom-pal-api` (`PAL_API_CONTRACT_VERSION = 1`), and documented Windows installer and CLI behavior:

- Before `1.0.0`, use a **patch** bump (`0.y.z -> 0.y.(z+1)`) for backward-compatible bug fixes, sensor/hardware compatibility updates, security/dependency patch updates, and UX refinements; use a **minor** bump (`0.y.z -> 0.(y+1).0`) for major new features, new platform backends, or breaking configuration/PAL contract changes (resetting patch to zero). If a release combines multiple change types, apply the highest applicable bump.
- From `1.0.0` onward, follow [SemVer 2.0.0](https://semver.org/): increment **major** for incompatible configuration schema or public PAL contract changes, **minor** for backward-compatible features and deprecations, and **patch** for backward-compatible bug and security fixes.
- Document every breaking change and its migration steps in [CHANGELOG.md](../CHANGELOG.md), including before `1.0.0`.

<a id="changelog"></a>

## Changelog and release notes

Record user-visible changes under `## Unreleased` in [CHANGELOG.md](../CHANGELOG.md) as PRs merge—new features, observable fixes, performance or anti-hang improvements, platform/toolchain requirement updates, packaging changes, and migrations. Exclude pure documentation, CI-only, or internal-only refactors without user-visible impact. Group entries by clear user-facing areas, summarize impact concisely, and credit contributors.

When preparing a release:

1. Reconcile `Unreleased` against the full commit range since the previous release tag.
2. Move the entries under `## X.Y.Z - YYYY-MM-DD`, keeping an empty `## Unreleased` heading at the top.
3. For releases after `0.1.0`, begin with `Changes since [vPREV](https://github.com/wangdiandao/Loom/releases/tag/vPREV).` and end with `### Contributors` and `**Full Changelog** [\`vPREV...vX.Y.Z\`](https://github.com/wangdiandao/Loom/compare/vPREV...vX.Y.Z)`.
4. The exact `## X.Y.Z - YYYY-MM-DD` section in `CHANGELOG.md` is extracted verbatim as the GitHub Release body (validated by `.github/scripts/release.py`).

<a id="windows-packaging"></a>

## Windows distribution and packaging

Each release publishes three verified Windows x64 assets to GitHub Releases:

- **`loom-<Version>-windows-x64-setup.exe`** — Per-machine Unicode NSIS installer (`packaging/windows/nsis/installer.nsi`):
  - Installs into `C:\Program Files\Loom` with `RequestExecutionLevel admin` so Windows ACL verification (`loom-pal-windows::install_guard`) permits opt-in IFEO Task Manager replacement and Task Scheduler persistent administrator startup.
  - Supports English and Simplified Chinese UI, Start Menu and optional Desktop shortcuts, silent install/uninstall (`/S`), Add/Remove Programs registration with computed `EstimatedSize`, and in-place upgrades preserving previous install directories and user settings.
  - Runs `--loom-taskmgr-uninstall` and `--loom-admin-uninstall` before deleting `loom-app.exe` on full uninstall so no residual system hooks remain.
- **`loom-<Version>-windows-x64-portable.zip`** — Portable archive containing `loom-app.exe`, `LICENSE`, `README.md`, and `CHANGELOG.md`. The binary statically links the MSVC VC++ runtime (`libcmt.lib` + `libvcruntime.lib`, keeping OS-provided `ucrt.lib` dynamic), sets `/DEPENDENTLOADFLAG:0x800`, and embeds both `assets/loom.ico` and `VS_VERSION_INFO` metadata.
- **`SHA256SUMS.txt`** — Lowercase SHA-256 checksums for all emitted artifacts.

Local packaging via `packaging/windows/package-release.ps1`:

```powershell
cargo build --locked --release -p loom-app
./packaging/windows/package-release.ps1 -Version 0.1.0 -Arch x64
```

Pass `-SkipInstaller` if `makensis.exe` is not installed and only the portable ZIP is needed. Conditional Authenticode signing runs automatically when `WINDOWS_SIGN_PFX_BASE64` + `WINDOWS_SIGN_PFX_PASSWORD` (mapped to `LOOM_SIGN_PFX_BASE64` / `LOOM_SIGN_PFX_PASSWORD`, or locally via `LOOM_SIGN_CERT_PATH`) are configured; when unset, signing is skipped cleanly and any temporary `.pfx` file is zeroed and deleted in a `finally` block.

<a id="prepare-and-publish"></a>

## Prepare and publish

1. **Release PR**: Update `[workspace.package].version` and internal crate version pins in `Cargo.toml`, refresh `Cargo.lock`, finalize `CHANGELOG.md`, and update the latest version reference in `docs/release.md` / `docs/release.zh.md`.
2. **CI & desktop smoke check**: Ensure `CI required` is green on `main`, and verify on Windows 11 x64 (`loom-app.exe`): cold startup, Processes/Performance/Settings rendering, tray dormancy, and PE version metadata.
3. **Dry run**: Trigger the manual [Release workflow](../.github/workflows/release.yml) on `main` with `version = X.Y.Z` and `publish: false`. It validates manifests and `CHANGELOG.md` via `.github/scripts/release.py`, builds `loom-app.exe` in release mode, verifies PE `VS_VERSION_INFO`, builds the NSIS installer and portable ZIP, runs an end-to-end silent NSIS install/uninstall smoke test on `windows-latest`, and uploads the release artifacts for inspection.
4. **Publish**: Run the [Release workflow](../.github/workflows/release.yml) on `main` with `version = X.Y.Z` and `publish: true`. It enforces green `CI required` on the `main` commit, builds and smoke-tests the Windows packages, verifies `SHA256SUMS.txt` integrity, creates the annotated `vX.Y.Z` git tag on `main`, and publishes the GitHub Release (`vX.Y.Z`) with the extracted release notes and verified assets.
